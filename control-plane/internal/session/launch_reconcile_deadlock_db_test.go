package session

// #553, #1871: a launch of a discovered game against the scan report that prunes that game.
// Both want the host row and the game's entitlement, and both take the host first, so one
// waits for the other to commit (TestLaunchAndPruningReportDoNotDeadlock). The launch still
// retries a deadlock it loses to anything else; the two tests after it build one by hand.

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/library"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"
)

// Postgres checks for a deadlock once per lock wait, deadlock_timeout after the
// wait begins, and aborts the backend that finds one. So the last backend to
// block is the victim, whatever the machine's load, when it alone checks soon.
const (
	deadlockSoon  = "50ms"
	deadlockNever = "10min"
)

const (
	// How candidateQuery starts: the launch's last statement before its GPU lock.
	candidateHead = "SELECT g.id::text, g.host_id::text, g.index"
	// In the report's entitlement delete, after the CTE that locks the rows in order.
	staleEntitlementDelete = "DELETE FROM entitlements e"
	// The report's first statement on a row.
	reportHostLock = "SELECT 1 FROM hosts WHERE id::text = $1 FOR KEY SHARE"
	// The hand-written host writer's second lock.
	writerAppLock = "SELECT 1 FROM apps WHERE id=$1::uuid FOR UPDATE"
)

// pruneRace is a user whose discovered game the next scan report prunes while
// it finds a new one.
type pruneRace struct {
	pool         *pgxpool.Pool
	s            seedIDs
	parent, tile string // the provider app and the pruned game's tile
	scan         string // the claimed scan the report answers
	gone, found  library.ReportEntry
	report       []library.ReportEntry
}

func newPruneRace(t *testing.T, pool *pgxpool.Pool) pruneRace {
	t.Helper()
	ctx := context.Background()
	r := pruneRace{
		pool:  pool,
		s:     seed(t, pool, 8),
		gone:  library.ReportEntry{ExternalID: "517710", Name: "Redout"},
		found: library.ReportEntry{ExternalID: "3179810", Name: "Tiny Dangerous Dungeons Remake"},
	}
	kept := library.ReportEntry{ExternalID: "620", Name: "Portal 2"}
	r.report = []library.ReportEntry{kept, r.found}
	r.parent = seedSteamApp(t, pool, `{"gpu":true}`)
	provisionHome(t, pool, r.s.userID, r.parent, r.s.hostID)
	claimedScan := func() string {
		var id string
		must(t, pool.QueryRow(ctx, `INSERT INTO library_scans (user_id, app_id, host_id, state, claimed_at)
			VALUES ($1::uuid, $2::uuid, $3::uuid, 'claimed', now()) RETURNING id::text`,
			r.s.userID, r.parent, r.s.hostID).Scan(&id))
		return id
	}

	// One scan sees the game and the next misses it; the miss is aged past the
	// interval, so the report under test prunes it.
	lib := library.NewStore(pool)
	_, err := lib.Reconcile(ctx, claimedScan(), r.s.hostID, []library.ReportEntry{r.gone, kept}, nil, time.Hour)
	must(t, err)
	_, err = lib.Reconcile(ctx, claimedScan(), r.s.hostID, []library.ReportEntry{kept}, nil, time.Hour)
	must(t, err)
	_, err = pool.Exec(ctx, `UPDATE library_observations SET missing_since = missing_since - interval '2 hours'
		WHERE external_id = $1`, r.gone.ExternalID)
	must(t, err)
	must(t, pool.QueryRow(ctx, `SELECT id::text FROM apps WHERE parent_app_id = $1::uuid AND external_id = $2`,
		r.parent, r.gone.ExternalID).Scan(&r.tile))
	r.scan = claimedScan()
	return r
}

// parkLaunch starts the launch of the pruned game and returns once it sits at its gate.
func (r pruneRace) parkLaunch(t *testing.T, ctx context.Context, launchPool *pgxpool.Pool, launchGate *stmtGate) chan error {
	t.Helper()
	launched := make(chan error, 1)
	p := launchParams(r.s)
	p.AppID, p.HomeAppID, p.ManagedHome = r.tile, r.parent, true
	launchGate.armed.Store(true)
	go func() {
		_, err := NewStore(launchPool).ScheduleAndCreate(ctx, p)
		launched <- err
	}()
	launchGate.awaitReached(t)
	return launched
}

// reconcile starts the scan report that prunes the game.
func (r pruneRace) reconcile(ctx context.Context, pool *pgxpool.Pool) chan error {
	reported := make(chan error, 1)
	go func() {
		_, err := library.NewStore(pool).Reconcile(ctx, r.scan, r.s.hostID, r.report, nil, time.Hour)
		reported <- err
	}()
	return reported
}

// hostWriter opens a transaction that holds the race's host row FOR UPDATE. The returned
// revoke makes it lock the game's tile, delete the game's entitlements and commit, and returns
// once it waits on the tile, whose key share the parked launch holds. No control-plane
// transaction takes a host row and then an apps row FOR UPDATE (lock order: crud deleteHost);
// it is written out here so that schedulePlacement's 40P01 retry stays under test. It never
// checks for a deadlock.
func (r pruneRace) hostWriter(t *testing.T, ctx context.Context) (revoke func() <-chan error) {
	t.Helper()
	pool, _ := gatedPool(t, "", deadlockNever) // its gate is never armed
	tx, err := pool.Begin(ctx)
	must(t, err)
	t.Cleanup(func() { _ = tx.Rollback(context.Background()) })
	_, err = tx.Exec(ctx, `SELECT 1 FROM hosts WHERE id=$1::uuid FOR UPDATE`, r.s.hostID)
	must(t, err)
	return func() <-chan error {
		done := make(chan error, 1)
		go func() {
			_, err := tx.Exec(ctx, writerAppLock, r.tile)
			if err == nil {
				_, err = tx.Exec(ctx, `DELETE FROM entitlements WHERE app_id=$1::uuid`, r.tile)
			}
			if err == nil {
				err = tx.Commit(ctx)
			}
			done <- err
		}()
		if rel := tupleWaitedOn(t, r.pool, writerAppLock); rel != "apps" {
			t.Fatalf("the host writer waits on a %s row, want the tile the launch holds", rel)
		}
		return done
	}
}

// pruneOutcome is what a race left behind.
type pruneOutcome struct {
	scan                              string
	goneSeen, goneEntitled            bool
	foundSeen, foundTile, foundGrants bool
	sessions                          int // the launching user's
}

func (r pruneRace) outcome(t *testing.T) pruneOutcome {
	t.Helper()
	var o pruneOutcome
	must(t, r.pool.QueryRow(context.Background(), `
		SELECT (SELECT state FROM library_scans WHERE id = $1::uuid),
		       EXISTS (SELECT 1 FROM library_observations WHERE parent_app_id = $2::uuid AND external_id = $3),
		       EXISTS (SELECT 1 FROM entitlements WHERE app_id = $5::uuid),
		       EXISTS (SELECT 1 FROM library_observations WHERE parent_app_id = $2::uuid AND external_id = $4),
		       EXISTS (SELECT 1 FROM apps WHERE parent_app_id = $2::uuid AND external_id = $4),
		       EXISTS (SELECT 1 FROM entitlements e JOIN apps a ON a.id = e.app_id
		                WHERE a.parent_app_id = $2::uuid AND a.external_id = $4),
		       (SELECT count(*) FROM sessions WHERE user_id = $6::uuid)`,
		r.scan, r.parent, r.gone.ExternalID, r.found.ExternalID, r.tile, r.s.userID).
		Scan(&o.scan, &o.goneSeen, &o.goneEntitled, &o.foundSeen, &o.foundTile, &o.foundGrants, &o.sessions))
	return o
}

// requireRefused: the launch lost a deadlock to the host writer, retried, and found
// the game revoked, leaving no session.
func (r pruneRace) requireRefused(t *testing.T, launchErr error) {
	t.Helper()
	if !errors.Is(launchErr, ErrNotEntitled) {
		t.Fatalf("launch of a game revoked under it: %v, want ErrNotEntitled", launchErr)
	}
	if got := r.outcome(t); got.goneEntitled || got.sessions != 0 {
		t.Fatalf("game revoked: left %+v, want no entitlement and no session", got)
	}
}

// TestLaunchAndPruningReportDoNotDeadlock parks each side in turn holding the host row while
// the other asks for it. A launch that locks the entitlement before the host closes a cycle
// with the report that got the host first: 40P01, seen here as a second launch attempt or a
// failed report.
func TestLaunchAndPruningReportDoNotDeadlock(t *testing.T) {
	for _, first := range []string{"launch", "report"} {
		t.Run(first+" holds the host first", func(t *testing.T) {
			pool := testDB(t)
			ctx, cancel := context.WithTimeout(context.Background(), 4*lockOrderWait)
			defer cancel()
			r := newPruneRace(t, pool)
			attempts := 0
			attemptObserver = func(int) { attempts++ }
			t.Cleanup(func() { attemptObserver = nil })

			want := pruneOutcome{scan: "reported", foundSeen: true, foundTile: true, foundGrants: true}
			var launchErr, reportErr error
			if first == "launch" {
				// Past its entitlement lock, before its session row.
				launchPool, launchGate := gatedPool(t, "INSERT INTO sessions (")
				launched := r.parkLaunch(t, ctx, launchPool, launchGate)
				reported := r.reconcile(ctx, pool)
				if rel := tupleWaitedOn(t, pool, reportHostLock); rel != "hosts" {
					t.Fatalf("the report waits on a %s row, want the host the launch holds", rel)
				}
				launchGate.open()
				launchErr, reportErr = <-launched, <-reported
				if launchErr != nil {
					t.Fatalf("launch that held the host first: %v", launchErr)
				}
				want.sessions = 1
			} else {
				launchPool, launchGate := gatedPool(t, recheckHead)
				reportPool, reportGate := gatedPool(t, staleEntitlementDelete)
				launched := r.parkLaunch(t, ctx, launchPool, launchGate)
				reportGate.armed.Store(true)
				reported := r.reconcile(ctx, reportPool)
				reportGate.awaitReached(t)
				launchGate.open()
				if rel := tupleWaitedOn(t, pool, recheckHead); rel != "hosts" {
					t.Fatalf("the recheck waits on a %s row, want the host the report holds", rel)
				}
				reportGate.open()
				launchErr, reportErr = <-launched, <-reported
				if !errors.Is(launchErr, ErrNotEntitled) {
					t.Fatalf("launch of a game pruned under it: %v, want ErrNotEntitled", launchErr)
				}
			}
			if reportErr != nil || attempts != 1 {
				t.Fatalf("report: %v, launch attempts: %d; want no error and one attempt", reportErr, attempts)
			}
			if got := r.outcome(t); got != want {
				t.Fatalf("left %+v, want %+v", got, want)
			}
		})
	}
}

// TestReportLosingADeadlockLeavesTheScanClaimed: a report that Postgres ends with 40P01 rolls
// back whole, so the scan stays claimed and the library is as it was. The other side is written
// out by hand: it holds the stale entitlement and asks for the host the report holds.
func TestReportLosingADeadlockLeavesTheScanClaimed(t *testing.T) {
	pool := testDB(t)
	ctx, cancel := context.WithTimeout(context.Background(), 4*lockOrderWait)
	defer cancel()
	r := newPruneRace(t, pool)
	before := r.outcome(t)
	otherPool, _ := gatedPool(t, "", deadlockNever) // its gate is never armed
	other, err := otherPool.Begin(ctx)
	must(t, err)
	defer other.Rollback(context.Background()) //nolint:errcheck
	_, err = other.Exec(ctx, `SELECT 1 FROM entitlements WHERE app_id=$1::uuid FOR UPDATE`, r.tile)
	must(t, err)

	reportPool, reportGate := gatedPool(t, staleEntitlementDelete, deadlockSoon)
	reportGate.armed.Store(true)
	reported := r.reconcile(ctx, reportPool)
	reportGate.awaitReached(t)
	const hostLock = "SELECT 1 FROM hosts WHERE id=$1::uuid FOR UPDATE"
	locked := make(chan error, 1)
	go func() { _, err := other.Exec(ctx, hostLock, r.s.hostID); locked <- err }()
	if rel := tupleWaitedOn(t, pool, hostLock); rel != "hosts" {
		t.Fatalf("the other transaction waits on a %s row, want the host the report holds", rel)
	}
	reportGate.open()
	var pgErr *pgconn.PgError
	if err := <-reported; !errors.As(err, &pgErr) || pgErr.Code != "40P01" {
		t.Fatalf("report that closes the cycle: %v, want 40P01", err)
	}
	must(t, <-locked)
	must(t, other.Rollback(ctx))
	if got := r.outcome(t); got != before || got.scan != "claimed" {
		t.Fatalf("left %+v, want %+v with the scan claimed", got, before)
	}
}

// TestLaunchLosingADeadlockAtItsRecheckIsRetried makes the launch the victim of a
// two-way cycle: the host writer blocks first and never checks, the launch
// blocks last, on the host row, and checks at once.
func TestLaunchLosingADeadlockAtItsRecheckIsRetried(t *testing.T) {
	pool := testDB(t)
	ctx, cancel := context.WithTimeout(context.Background(), 4*lockOrderWait)
	defer cancel()
	r := newPruneRace(t, pool)
	launchPool, launchGate := gatedPool(t, recheckHead, deadlockSoon)
	launched := r.parkLaunch(t, ctx, launchPool, launchGate)

	revoked := r.hostWriter(t, ctx)()
	launchGate.open()
	if err := <-revoked; err != nil {
		t.Fatalf("host writer: %v", err)
	}
	r.requireRefused(t, <-launched)
}

// TestLaunchLosingADeadlockAtItsGPULockIsRetried is the three-way cycle, which
// catches the launch before its recheck: it waits for the GPU lock, a second
// user's launch holds that lock and waits for the host row, and the host writer
// holds the host row and waits for the tile the first launch holds. The first
// launch blocks last and is the only one that checks.
func TestLaunchLosingADeadlockAtItsGPULockIsRetried(t *testing.T) {
	pool := testDB(t)
	ctx, cancel := context.WithTimeout(context.Background(), 4*lockOrderWait)
	defer cancel()
	r := newPruneRace(t, pool)
	other := seedUser(t, pool, "other553@test.local", "other553")
	launchPool, launchGate := gatedPool(t, candidateHead, deadlockSoon)
	otherPool, _ := gatedPool(t, "", deadlockNever) // its gate is never armed
	launched := r.parkLaunch(t, ctx, launchPool, launchGate)
	revoke := r.hostWriter(t, ctx)

	otherLaunched := make(chan error, 1)
	go func() {
		_, err := NewStore(otherPool).ScheduleAndCreate(ctx, launchParams(seedIDs{userID: other, appID: r.s.appID}))
		otherLaunched <- err
	}()
	if rel := tupleWaitedOn(t, pool, recheckHead); rel != "hosts" {
		t.Fatalf("the second launch's recheck waits on a %s row, want the host the writer holds", rel)
	}
	revoked := revoke()
	launchGate.open()
	launchErr, otherErr, revokeErr := <-launched, <-otherLaunched, <-revoked
	if revokeErr != nil {
		t.Fatalf("host writer: %v", revokeErr)
	}
	if otherErr != nil {
		t.Fatalf("the second user's launch: %v", otherErr)
	}
	r.requireRefused(t, launchErr)
}

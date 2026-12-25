package session

import (
	"context"
	"errors"
	"slices"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/devices"
	"github.com/accreleus/quasar/control-plane/internal/storage"
)

// The rest of the lock order written at crud deleteHost (#1871): the user lock in front of a
// user delete, a device revoke and a cleanup proof, and sessions in id order.

const (
	lowSession  = "00000000-0000-4000-8000-000000001871"
	highSession = "ffffffff-0000-4000-8000-000000001871"
)

// insertHighThenLow writes two sessions of the seed host whose storage order is the reverse of
// their id order, so an unordered multi-row statement reaches the high id first.
func insertHighThenLow(t *testing.T, f *warmFixture, highState, lowState string) {
	t.Helper()
	for _, row := range [][2]string{{highSession, highState}, {lowSession, lowState}} {
		must(t, exec(t, f.pool, `INSERT INTO sessions
			(id, user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, started_at, device_id)
			VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, $5::uuid, $6, 1280, 720, 60, 6000, now(), $7::uuid)`,
			row[0], f.userID, f.appID, f.hostID, f.gpuID, row[1], f.deviceID))
	}
}

// A launch holds the user's entitlement when it takes the users row for its session; a user
// delete holds the users row when its cascade takes the entitlement. The delete takes the user
// lock first, so it waits for the launch holding nothing.
func TestUserDeleteAndLaunchDoNotDeadlock(t *testing.T) {
	pool := testDB(t)
	s := seed(t, pool, 4)
	ctx, cancel := context.WithTimeout(context.Background(), 4*lockOrderWait)
	defer cancel()
	must(t, exec(t, pool, `DELETE FROM entitlements WHERE app_id = $1::uuid`, s.appID))
	must(t, exec(t, pool, `INSERT INTO entitlements (subject_type, subject_id, app_id, granted_by)
		VALUES ('user', $1::uuid, $2::uuid, 'admin')`, s.userID, s.appID))
	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	must(t, err)
	attempts := 0
	attemptObserver = func(int) { attempts++ }
	t.Cleanup(func() { attemptObserver = nil })

	launchPool, launchGate := gatedPool(t, "INSERT INTO sessions (")
	launchGate.armed.Store(true)
	launched := make(chan error, 1)
	go func() {
		_, err := NewStore(launchPool).ScheduleAndCreate(ctx, launchParams(s))
		launched <- err
	}()
	launchGate.awaitReached(t)
	deleted := make(chan error, 1)
	go func() { deleted <- authSvc.DeleteUser(ctx, "", s.userID) }()
	untilBlockedOnALock(t, ctx, pool, "the user delete")
	launchGate.open()
	if err := <-launched; err != nil || attempts != 1 {
		t.Fatalf("launch beside a delete of its user: err %v after %d attempts, want one clean attempt", err, attempts)
	}
	if err := <-deleted; !errors.Is(err, auth.ErrUserHasActiveSessions) {
		t.Fatalf("user delete beside a launch = %v, want ErrUserHasActiveSessions", err)
	}
}

// A held stop holds its session row when the park it inserts takes the device row; a device
// revoke holds the device row when its delete clears the session's device_id.
func TestDeviceRevokeAndHeldStopDoNotDeadlock(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx, cancel := context.WithTimeout(context.Background(), 4*lockOrderWait)
	defer cancel()
	play := f.runningTile(t)

	stopPool, stopGate := gatedPool(t, "INSERT INTO sessions (")
	// With a home provider, or the park fails at once and there is nothing left to collect.
	coord := newTestCoordinator(t, NewStore(stopPool), f.disp, testLogger(), WithHomeProvider(storage.NewLocal(f.pool, testHomeRoot)))
	stopGate.armed.Store(true)
	stopped := make(chan struct{})
	go func() {
		coord.AgentState(ctx, f.hostID, heldStop(play))
		close(stopped)
	}()
	stopGate.awaitReached(t)
	type result struct {
		ids []string
		err error
	}
	revoked := make(chan result, 1)
	go func() {
		ids, err := devices.NewStore(f.pool).Revoke(ctx, f.userID, f.deviceID)
		revoked <- result{ids, err}
	}()
	untilBlockedOnALock(t, ctx, f.pool, "the device revoke")
	stopGate.open()
	<-stopped
	got := <-revoked
	parked := f.parkedID(t)
	// A held stop that loses a deadlock silently drops the park.
	if parked == "" || got.err != nil || !slices.Equal(got.ids, []string{parked}) {
		t.Fatalf("parked session %q, revoke collected %v (err %v); want the park made and collected", parked, got.ids, got.err)
	}
}

// A cleanup proof waits for a launch that is adopting the runtime it ends, and passes the hold
// to that launch's session. Reading the adopters before that launch commits, it would release
// the hold of a home the new session is about to mount.
func TestCleanupProofSeesAnAdopterCommittedWhileItWaited(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx, cancel := context.WithTimeout(context.Background(), 4*lockOrderWait)
	defer cancel()
	k := f.park(t)
	if got := f.holder(t); got != k {
		t.Fatalf("hold = %q before the claim, want the parked session %s", got, k)
	}
	launchPool, launchGate := gatedPool(t, "UPDATE sessions t SET adopt_session_id")
	launchGate.armed.Store(true)
	parked := readStream(t, f.pool, k)
	p := managedLaunchParams(f.seedIDs, f.steam)
	p.Width, p.Height, p.FPS, p.BitrateKbps = parked.Width, parked.Height, parked.FPS, parked.BitrateKbps
	p.Codec, p.H264Profile = parked.Codec, parked.H264Profile
	p.NeedEncodeSlots = 2
	p.claim = &parkedClaim{id: k, hostParks: true, restream: true}
	type result struct {
		sess Session
		err  error
	}
	launched := make(chan result, 1)
	go func() {
		sess, err := NewStore(launchPool).ScheduleAndCreate(ctx, p)
		launched <- result{sess, err}
	}()
	launchGate.awaitReached(t)
	type proof struct {
		cleared int
		err     error
	}
	proved := make(chan proof, 1)
	go func() {
		n, err := f.store.clearQualifiedHomeHolds(ctx, f.hostID, k, nil)
		proved <- proof{n, err}
	}()
	untilBlockedOnALock(t, ctx, f.pool, "the cleanup proof")
	launchGate.open()
	l, c := <-launched, <-proved
	if l.err != nil || c.err != nil {
		t.Fatalf("claim: %v; cleanup proof: %v", l.err, c.err)
	}
	if got := f.holder(t); c.cleared != 0 || got != l.sess.ID {
		t.Fatalf("proof released %d holds and left %q holding, want the hold passed to %s", c.cleared, got, l.sess.ID)
	}
}

// A host, user or app delete locks an ended session and its adopter in id order; the proof
// must not hold the ended one while it waits on a lower-id adopter.
func TestCleanupProofLocksSessionsInIDOrder(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	insertHighThenLow(t, f, "stopped", "running")
	must(t, exec(t, f.pool, `UPDATE sessions SET adopt_session_id = $2::uuid WHERE id = $1::uuid`, lowSession, highSession))

	del, err := f.pool.Begin(ctx)
	must(t, err)
	defer del.Rollback(context.Background()) //nolint:errcheck
	_, err = del.Exec(ctx, `SELECT 1 FROM sessions WHERE id = $1::uuid FOR UPDATE`, lowSession)
	must(t, err)
	proved := make(chan error, 1)
	go func() {
		_, err := f.store.clearQualifiedHomeHolds(ctx, f.hostID, highSession, nil)
		proved <- err
	}()
	untilBlockedOnALock(t, ctx, f.pool, "the cleanup proof")
	if rowLocked(t, f.pool, "sessions", highSession) {
		t.Error("the cleanup proof holds the ended session while it waits on a lower id")
	}
	must(t, del.Rollback(ctx))
	must(t, <-proved)
}

// Each of these writes several sessions in id order, as the deletes do: while it waits on the
// lowest id it holds no other.
func TestMultiSessionWritesLockInIDOrder(t *testing.T) {
	for name, write := range map[string]func(context.Context, *warmFixture) error{
		"reap": func(ctx context.Context, f *warmFixture) error {
			_, err := f.store.ReapHost(ctx, f.hostID, "gone")
			return err
		},
		"host revisions": func(ctx context.Context, f *warmFixture) error {
			_, err := f.store.bumpHostRevisions(ctx, f.hostID)
			return err
		},
		"all revisions": func(ctx context.Context, f *warmFixture) error { return f.coord.BumpRevisions(ctx) },
		"device revoke": func(ctx context.Context, f *warmFixture) error {
			_, err := devices.NewStore(f.pool).Revoke(ctx, f.userID, f.deviceID)
			return err
		},
	} {
		t.Run(name, func(t *testing.T) {
			f := newWarmFixture(t, 4)
			ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
			defer cancel()
			low := "running"
			if name == "device revoke" { // its cascade takes the ended sessions too
				low = "stopped"
			}
			insertHighThenLow(t, f, "running", low)
			held, err := f.pool.Begin(ctx)
			must(t, err)
			defer held.Rollback(context.Background()) //nolint:errcheck
			_, err = held.Exec(ctx, `SELECT 1 FROM sessions WHERE id = $1::uuid FOR UPDATE`, lowSession)
			must(t, err)
			wrote := make(chan error, 1)
			go func() { wrote <- write(ctx, f) }()
			untilBlockedOnALock(t, ctx, f.pool, name)
			if rowLocked(t, f.pool, "sessions", highSession) {
				t.Error("holds the higher id while it waits on the lower one")
			}
			must(t, held.Rollback(ctx))
			must(t, <-wrote)
		})
	}
}

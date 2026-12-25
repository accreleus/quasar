package session

import (
	"context"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

// Lock order against crud's deleteHost (host row, then the host's sessions): each transaction
// below takes the host row before a session row, so it waits on a delete holding nothing the
// delete needs. The delete side replays deleteHost's statements in its order; crud's
// TestDeleteHostWaitsForRunningTransitionBeforeTombstone pins that the real one locks the host first.

// hostDeleteHeld opens deleteHost's transaction at its first statement, the host row lock.
func hostDeleteHeld(t *testing.T, ctx context.Context, pool *pgxpool.Pool, hostID string) pgx.Tx {
	t.Helper()
	del, err := pool.Begin(ctx)
	must(t, err)
	t.Cleanup(func() { _ = del.Rollback(context.Background()) })
	_, err = del.Exec(ctx, `SELECT node_name FROM hosts WHERE id::text = $1 FOR UPDATE`, hostID)
	must(t, err)
	return del
}

// untilBlockedOnALock returns once some backend of this database waits on a lock.
func untilBlockedOnALock(t *testing.T, ctx context.Context, pool *pgxpool.Pool, what string) {
	t.Helper()
	for waiting := false; !waiting; time.Sleep(10 * time.Millisecond) {
		if err := pool.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM pg_stat_activity
			WHERE datname = current_database() AND wait_event_type = 'Lock')`).Scan(&waiting); err != nil {
			t.Fatalf("waiting for %s to wait on the delete's host row lock: %v", what, err)
		}
	}
}

// refuseForLiveSessions is deleteHost's second statement and its outcome on a host with a
// live session: it locks every session of the host, then gives up (ErrHostHasActiveSessions).
func refuseForLiveSessions(t *testing.T, ctx context.Context, del pgx.Tx, hostID, during string) {
	t.Helper()
	_, err := del.Exec(ctx, `SELECT COUNT(*) FILTER (WHERE s.state NOT IN ('stopped','failed')) FROM (
		SELECT state FROM sessions WHERE host_id::text=$1 ORDER BY id FOR UPDATE) s`, hostID)
	if err != nil {
		t.Fatalf("host delete locking its sessions during %s: %v", during, err)
	}
	must(t, del.Rollback(ctx))
}

func TestHeldStopWaitsOnAHostDelete(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	play := f.runningTile(t)

	del := hostDeleteHeld(t, ctx, f.pool, f.hostID)
	stopped := make(chan struct{})
	go func() {
		f.coord.AgentState(ctx, f.hostID, heldStop(play))
		close(stopped)
	}()
	untilBlockedOnALock(t, ctx, f.pool, "the held stop")
	refuseForLiveSessions(t, ctx, del, f.hostID, "a held stop")
	<-stopped
	// A held stop that loses a deadlock keeps the stop and silently drops the park.
	if got := readRow(t, f.pool, play); got.State != "stopped" || f.parkedID(t) == "" {
		t.Fatalf("play row %+v, parked session %q: want stopped and parked", got, f.parkedID(t))
	}
}

func TestParkedClaimWaitsOnAHostDelete(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	tile := seedTile(t, f.pool, f.steam, "Hades", "1145360")
	f.park(t)
	// schedulePlacement retries an attempt that lost a deadlock, so count the attempts.
	attempts := 0
	attemptObserver = func(int) { attempts++ }
	t.Cleanup(func() { attemptObserver = nil })

	del := hostDeleteHeld(t, ctx, f.pool, f.hostID)
	launched := make(chan error, 1)
	go func() {
		_, err := f.coord.LaunchByProfile(ctx, f.userID, LaunchParams{AppID: tile, DeviceID: f.deviceID})
		launched <- err
	}()
	untilBlockedOnALock(t, ctx, f.pool, "the claim")
	refuseForLiveSessions(t, ctx, del, f.hostID, "a parked claim")
	if err := <-launched; err != nil || attempts != 1 {
		t.Fatalf("claim launch beside a host delete: err %v after %d attempts, want one clean attempt", err, attempts)
	}
}

func TestSwapHomeGuardWaitsOnAHostDelete(t *testing.T) {
	pool := testDB(t)
	s := seed(t, pool, 4)
	store := NewStore(pool)
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	sess := runningSession(t, store, s)
	// A target with no claim yet: the guard's claim insert is what references the host.
	target := seedManagedApp(t, pool, `{"image":"target:1"}`)
	seedHome(t, pool, s.userID, target, s.hostID)
	app, err := store.GetLaunchApp(ctx, target)
	must(t, err)

	del := hostDeleteHeld(t, ctx, pool, s.hostID)
	guarded := make(chan error, 1)
	go func() {
		guard, err := store.GuardHomeForSwapWithHold(ctx, sess.ID, s.userID, app, s.hostID, true, "")
		if err == nil && guard.hold != nil {
			t.Cleanup(func() { _ = store.ClearNewHomeHold(context.Background(), guard.hold) })
		}
		guarded <- err
	}()
	untilBlockedOnALock(t, ctx, pool, "the swap guard")
	refuseForLiveSessions(t, ctx, del, s.hostID, "a swap guard")
	if err := <-guarded; err != nil {
		t.Fatalf("swap guard beside a host delete: %v", err)
	}
}

// An adopting row's first running report updates its claim twice: the hold moves to it, then the
// claim is materialized. The second update checks the claim's host key again, so the report
// takes the host row before its session row; taking it after, it held the session while the
// delete held the host and asked for that session: 40P01.
func TestAdoptingRunningReportWaitsOnAHostDelete(t *testing.T) {
	pool := testDB(t)
	s := seed(t, pool, 2)
	appID := seedManagedApp(t, pool, `{}`)
	seedHome(t, pool, s.userID, appID, s.hostID)
	store := NewStore(pool)
	clearHoldsAtEnd(t, pool)
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	p := managedLaunchParams(s, appID)
	p.PinHostID = s.hostID
	sess, err := store.ScheduleAndCreate(ctx, p)
	must(t, err)
	var ref string
	must(t, pool.QueryRow(ctx, `SELECT ref FROM user_homes WHERE user_id=$1::uuid AND app_id=$2::uuid AND host_id=$3::uuid`,
		s.userID, appID, s.hostID).Scan(&ref))
	must(t, store.BindManagedHomeDispatch(ctx, sess.ID, []byte(`{"mounts":["`+ref+`:/home/quasar:rw"]}`)))
	// The runtime it adopts: an ended row that still holds the reserved claim.
	var adopted string
	must(t, pool.QueryRow(ctx, `INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, ended_at)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'stopped', 1280, 720, 60, 6000, now()) RETURNING id::text`,
		s.userID, appID, s.hostID, s.gpuID).Scan(&adopted))
	must(t, exec(t, pool, `UPDATE sessions SET adopt_session_id = $2::uuid WHERE id = $1::uuid`, sess.ID, adopted))
	must(t, exec(t, pool, `UPDATE managed_home_claims SET pending_home_session_id = $3::uuid,
		pending_home_token = gen_random_uuid(), pending_home_started_at = now()
		WHERE user_id = $1::uuid AND canonical_app_id = $2::uuid`, s.userID, appID, adopted))
	assertClaimState(t, pool, s.userID, appID, "reserved")

	del := hostDeleteHeld(t, ctx, pool, s.hostID)
	reported := make(chan error, 1)
	go func() {
		_, err := store.TransitionFromHost(ctx, sess.ID, s.hostID, StateRunning, nil, nil, nil)
		reported <- err
	}()
	untilBlockedOnALock(t, ctx, pool, "the adopter's running report")
	refuseForLiveSessions(t, ctx, del, s.hostID, "an adopter's running report")
	if err := <-reported; err != nil {
		t.Fatalf("adopter's running report beside a host delete: %v", err)
	}
	var holder string
	must(t, pool.QueryRow(ctx, `SELECT pending_home_session_id::text FROM managed_home_claims
		WHERE user_id = $1::uuid AND canonical_app_id = $2::uuid`, s.userID, appID).Scan(&holder))
	if holder != sess.ID {
		t.Fatalf("hold = %s after the adopter's running report, want it moved to %s", holder, sess.ID)
	}
	assertClaimState(t, pool, s.userID, appID, "materialized")
	if got := readRow(t, pool, sess.ID); got.State != "running" {
		t.Fatalf("adopter row %+v, want running", got)
	}
}

// An unstarted swap refreshed on a connection without cleanup updates its claim twice: the hold
// is released, then the claim is marked. The second update checks the claim's host key again, so
// the refresh takes the host row before its session row.
func TestSwapEpochRefreshWaitsOnAHostDelete(t *testing.T) {
	pool := testDB(t)
	s := seed(t, pool, 4)
	store := NewStore(pool)
	clearHoldsAtEnd(t, pool)
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	sess := runningSession(t, store, s)
	target := seedManagedApp(t, pool, `{"image":"target:1"}`)
	seedHome(t, pool, s.userID, target, s.hostID)
	app, err := store.GetLaunchApp(ctx, target)
	must(t, err)
	guard, err := store.GuardHomeForSwapWithHold(ctx, sess.ID, s.userID, app, s.hostID, true, "")
	must(t, err)

	del := hostDeleteHeld(t, ctx, pool, s.hostID)
	refreshed := make(chan error, 1)
	go func() {
		decision, err := store.RefreshSwapHomeHold(ctx, sess.ID, s.userID, target, s.hostID, guard.hold, false, nil)
		if err == nil && decision != nil {
			t.Errorf("a connection without cleanup kept the hold: %+v", decision)
		}
		refreshed <- err
	}()
	untilBlockedOnALock(t, ctx, pool, "the swap epoch refresh")
	refuseForLiveSessions(t, ctx, del, s.hostID, "a swap epoch refresh")
	if err := <-refreshed; err != nil {
		t.Fatalf("swap epoch refresh beside a host delete: %v", err)
	}
}

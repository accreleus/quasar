package session

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/storage"
)

// The target app is absent from sessions.app_id until a swap completes. The
// durable swapping detail must protect its home even after the coordinator's
// in-memory pending target is lost on restart.
func TestPendingManagedSwapProtectsTargetHomeAcrossRestart(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	s := seed(t, pool, 4)
	store := NewStore(pool)
	sess := runningSession(t, store, s)
	target := seedManagedApp(t, pool, `{"image":"target:1"}`)
	seedHome(t, pool, s.userID, target, s.hostID)
	var homeID string
	must(t, pool.QueryRow(context.Background(), `SELECT id::text FROM user_homes WHERE user_id=$1::uuid AND app_id=$2::uuid AND host_id=$3::uuid`, s.userID, target, s.hostID).Scan(&homeID))
	app, err := store.GetLaunchApp(context.Background(), target)
	must(t, err)
	must(t, store.GuardHomeForSwap(context.Background(), sess.ID, s.userID, app, s.hostID))
	mgr := storage.NewLocal(pool, testHomeRoot)
	if _, err := mgr.TombstoneHome(context.Background(), "", homeID); !errors.Is(err, storage.ErrHomeInUse) {
		t.Fatalf("pending target tombstone = %v, want home in use", err)
	}
	_, err = pool.Exec(context.Background(), `UPDATE user_homes SET gc_after=now()-interval '25 hours' WHERE id=$1::uuid`, homeID)
	must(t, err)
	pending, err := mgr.GCPending(context.Background(), s.hostID)
	must(t, err)
	if len(pending) != 0 {
		t.Fatalf("pending swap exposed GC work: %+v", pending)
	}
	deleted, err := mgr.GCConfirm(context.Background(), s.hostID, []string{homeID})
	must(t, err)
	if deleted != 0 {
		t.Fatalf("pending swap GC confirmed %d homes", deleted)
	}
	// A new coordinator has no pendingSwaps map. An ordinary running callback
	// still cannot clear the durable protection.
	restarted := newTestCoordinator(t, store, newFakeDispatcher(true), testLogger())
	restarted.AgentState(context.Background(), s.hostID, agentws.SessionStateMsg{
		SessionID: sess.ID, State: "running", Detail: "app presented"})
	got, err := store.Get(context.Background(), sess.ID)
	must(t, err)
	if got.StateDetail == nil || *got.StateDetail != swapDetailInProgress {
		t.Fatalf("restart callback erased swap guard: %+v", got.StateDetail)
	}
	deleted, err = mgr.GCConfirm(context.Background(), s.hostID, []string{homeID})
	must(t, err)
	if deleted != 0 {
		t.Fatalf("restart callback exposed GC: deleted=%d", deleted)
	}
	_, err = store.Transition(context.Background(), sess.ID, StateStopped, nil, nil)
	must(t, err)
	deleted, err = mgr.GCConfirm(context.Background(), s.hostID, []string{homeID})
	must(t, err)
	if deleted != 1 {
		t.Fatalf("terminal session did not release GC hold: deleted=%d", deleted)
	}
}

func TestCapableSwapTargetHoldOutlivesSyntheticTerminal(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	s := seed(t, pool, 4)
	store := NewStore(pool)
	sess := runningSession(t, store, s)
	target := seedManagedApp(t, pool, `{"image":"target:1"}`)
	seedHome(t, pool, s.userID, target, s.hostID)
	ctx := context.Background()
	app, err := store.GetLaunchApp(ctx, target)
	must(t, err)
	guard, err := store.GuardHomeForSwapWithHold(ctx, sess.ID, s.userID, app, s.hostID, true, "")
	must(t, err)
	hold := guard.hold
	if hold == nil || !hold.Created {
		t.Fatalf("capable target hold = %+v", hold)
	}
	t.Cleanup(func() { _ = store.ClearNewHomeHold(context.Background(), hold) })
	var homeID string
	must(t, pool.QueryRow(ctx, `SELECT id::text FROM user_homes WHERE user_id=$1::uuid AND app_id=$2::uuid`,
		s.userID, target).Scan(&homeID))
	_, err = store.Transition(ctx, sess.ID, StateFailed, nil, nil)
	must(t, err)
	mgr := storage.NewLocal(pool, testHomeRoot)
	if _, err := mgr.TombstoneHome(ctx, "", homeID); !errors.Is(err, storage.ErrHomeInUse) {
		t.Fatalf("synthetic terminal exposed target: %v", err)
	}
	_, err = store.ScheduleAndCreate(ctx, managedLaunchParams(s, target))
	if !errors.Is(err, ErrHomeConflict) {
		t.Fatalf("new launch reused held target: %v", err)
	}
}

func TestUnqueuedSwapEpochRefreshUsesNewCapability(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	s := seed(t, pool, 4)
	store := NewStore(pool)
	sess := runningSession(t, store, s)
	target := seedManagedApp(t, pool, `{"image":"target:1"}`)
	seedHome(t, pool, s.userID, target, s.hostID)
	ctx := context.Background()
	app, err := store.GetLaunchApp(ctx, target)
	must(t, err)
	guard, err := store.GuardHomeForSwapWithHold(ctx, sess.ID, s.userID, app, s.hostID, true, "")
	must(t, err)
	hold := guard.hold
	if hold == nil || !hold.Created {
		t.Fatalf("first epoch hold = %+v", hold)
	}
	decision, err := store.RefreshSwapHomeHold(ctx, sess.ID, s.userID, target, s.hostID, hold, false, nil)
	must(t, err)
	if decision != nil {
		t.Fatalf("unsupported replacement epoch kept new hold: %+v", decision)
	}
	var pending, warning bool
	must(t, pool.QueryRow(ctx, `SELECT pending_home_token IS NOT NULL,legacy_unprotected_dispatch
		FROM managed_home_claims WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid`, s.userID, target).
		Scan(&pending, &warning))
	if pending || !warning {
		t.Fatalf("epoch refresh: pending=%t warning=%t", pending, warning)
	}
	decision, err = store.RefreshSwapHomeHold(ctx, sess.ID, s.userID, target, s.hostID, nil, true, nil)
	must(t, err)
	if decision == nil || !decision.Created {
		t.Fatalf("later capable epoch hold = %+v", decision)
	}
	must(t, store.ClearNewHomeHold(ctx, decision))
}

// #1253: a sharing swap guarded on a capable epoch whose epoch then loses
// cleanup before handoff is refused, not dispatched with the Steam mount and no
// hold; the swapper's unstarted-swap release frees what the guard took, and the
// retry re-enters the guard, which runs it without the library.
func TestSwapEpochDowngradeOfASharingSwapIsRefused(t *testing.T) {
	t.Parallel()
	f := newWarmFixture(t, 8)
	desktop := seedDesktop(t, f, true)
	sess := f.startedLaunch(t, seedDesktop(t, f, false))
	ctx := context.Background()
	app, err := f.store.GetLaunchApp(ctx, desktop)
	must(t, err)
	guard, err := f.store.GuardHomeForSwapWithHold(ctx, sess, f.userID, app, f.hostID, true, f.steam)
	must(t, err)

	if _, err := f.store.RefreshSwapHomeHold(ctx, sess, f.userID, desktop, f.hostID,
		guard.hold, false, guard.sharedHold); !errors.Is(err, errSwapSharedHoldLost) {
		t.Fatalf("downgrade of a sharing swap = %v, want it refused", err)
	}
	var warning bool
	must(t, f.pool.QueryRow(ctx, `SELECT legacy_unprotected_dispatch FROM managed_home_claims
		WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid`, f.userID, f.steam).Scan(&warning))
	if warning {
		t.Error("the refused downgrade recorded an unprotected Steam dispatch")
	}
}

// A capable refresh that would carry the Steam mount without this swap's hold
// is refused, so the retry re-enters the swap guard afresh. A swap guarded on
// an unsupported epoch shares nothing, so its upgrade takes only its own hold.
func TestSwapEpochUpgradeWithoutTheSharedHoldIsRejected(t *testing.T) {
	t.Parallel()
	t.Run("hold gone", func(t *testing.T) {
		f := newWarmFixture(t, 8)
		desktop := seedDesktop(t, f, true)
		sess := f.startedLaunch(t, seedDesktop(t, f, false))
		ctx := context.Background()
		app, err := f.store.GetLaunchApp(ctx, desktop)
		must(t, err)
		guard, err := f.store.GuardHomeForSwapWithHold(ctx, sess, f.userID, app, f.hostID, true, f.steam)
		must(t, err)
		must(t, exec(t, f.pool, `UPDATE managed_home_claims SET pending_home_session_id=NULL,
			pending_home_token=NULL, pending_home_started_at=NULL WHERE canonical_app_id=$1::uuid`, f.steam))
		if _, err := f.store.RefreshSwapHomeHold(ctx, sess, f.userID, desktop, f.hostID,
			guard.hold, true, guard.sharedHold); !errors.Is(err, errSwapSharedHoldLost) {
			t.Fatalf("capable refresh without the Steam hold = %v, want the swap rejected", err)
		}
	})
	t.Run("unsupported epoch then capable", func(t *testing.T) {
		f := newWarmFixture(t, 8)
		desktop := seedDesktop(t, f, true)
		sess := f.startedLaunch(t, seedDesktop(t, f, false))
		ctx := context.Background()
		must(t, exec(t, f.pool, `UPDATE managed_home_claims SET pending_home_session_id=NULL,
			pending_home_token=NULL, pending_home_started_at=NULL`))
		app, err := f.store.GetLaunchApp(ctx, desktop)
		must(t, err)
		guard, err := f.store.GuardHomeForSwapWithHold(ctx, sess, f.userID, app, f.hostID, false, f.steam)
		must(t, err)
		decision, err := f.store.RefreshSwapHomeHold(ctx, sess, f.userID, desktop, f.hostID,
			guard.hold, true, guard.sharedHold)
		if err != nil || decision == nil {
			t.Fatalf("upgrade of a swap that shares nothing = %+v, %v; want its own hold", decision, err)
		}
		if h, _ := f.claimHolder(t, f.steam); h != "" {
			t.Errorf("Steam hold = %q, want none for a swap that does not share", h)
		}
	})
}

// A stop request can race the pending swap's agent callback. The target may
// still be mounted until teardown reaches a terminal state, even though the
// session's app_id still names the old app.
func TestStopDuringPendingManagedSwapKeepsTargetHomeProtected(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	s := seed(t, pool, 4)
	store := NewStore(pool)
	sess := runningSession(t, store, s)
	target := seedManagedApp(t, pool, `{"image":"target:1"}`)
	seedHome(t, pool, s.userID, target, s.hostID)
	var homeID string
	ctx := context.Background()
	must(t, pool.QueryRow(ctx, `SELECT id::text FROM user_homes
		WHERE user_id=$1::uuid AND app_id=$2::uuid AND host_id=$3::uuid`, s.userID, target, s.hostID).Scan(&homeID))
	app, err := store.GetLaunchApp(ctx, target)
	must(t, err)
	must(t, store.GuardHomeForSwap(ctx, sess.ID, s.userID, app, s.hostID))
	coord := newTestCoordinator(t, store, newFakeDispatcher(true), testLogger())
	stopping, err := coord.Stop(ctx, sess.ID, "user_requested")
	must(t, err)
	if stopping.State != StateStopping || stopping.StateDetail == nil || *stopping.StateDetail != swapDetailInProgress {
		t.Fatalf("stop erased durable target guard: state=%s detail=%v", stopping.State, stopping.StateDetail)
	}
	mgr := storage.NewLocal(pool, testHomeRoot)
	if _, err := mgr.TombstoneHome(ctx, "", homeID); !errors.Is(err, storage.ErrHomeInUse) {
		t.Fatalf("stopping swap target tombstone = %v, want home in use", err)
	}
	_, err = pool.Exec(ctx, `UPDATE user_homes SET gc_after=now()-interval '25 hours' WHERE id=$1::uuid`, homeID)
	must(t, err)
	pending, err := mgr.GCPending(ctx, s.hostID)
	must(t, err)
	if len(pending) != 0 {
		t.Fatalf("stopping swap target offered to GC: %+v", pending)
	}
	deleted, err := mgr.GCConfirm(ctx, s.hostID, []string{homeID})
	must(t, err)
	if deleted != 0 {
		t.Fatalf("stopping swap target GC confirmed %d homes", deleted)
	}
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: sess.ID, State: "stopped"})
	deleted, err = mgr.GCConfirm(ctx, s.hostID, []string{homeID})
	must(t, err)
	if deleted != 1 {
		t.Fatalf("terminal callback did not release GC hold: deleted=%d", deleted)
	}
}

func TestUncertainManagedSwapAckRetainsHomeHold(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	s := seed(t, pool, 4)
	store := NewStore(pool)
	sess := runningSession(t, store, s)
	target := seedManagedApp(t, pool, `{"image":"target:1"}`)
	seedHome(t, pool, s.userID, target, s.hostID)
	var homeID string
	must(t, pool.QueryRow(context.Background(), `SELECT id::text FROM user_homes WHERE user_id=$1::uuid AND app_id=$2::uuid AND host_id=$3::uuid`, s.userID, target, s.hostID).Scan(&homeID))
	app, err := store.GetLaunchApp(context.Background(), target)
	must(t, err)
	must(t, store.GuardHomeForSwap(context.Background(), sess.ID, s.userID, app, s.hostID))
	disp := newFakeDispatcher(true)
	disp.ackSendErr = errors.New("ack lost")
	swap := newSwapper(store, disp, testLogger(), nil, nil)
	swap.pendingSwaps[sess.ID] = target
	swap.dispatchSwap(s.hostID, sess.ID, []byte(`{}`), true, false, s.userID, target, nil, nil, "")
	if _, pending := swap.pendingSwaps[sess.ID]; !pending {
		t.Fatal("uncertain ack removed pending target")
	}
	mgr := storage.NewLocal(pool, testHomeRoot)
	if _, err := mgr.TombstoneHome(context.Background(), "", homeID); !errors.Is(err, storage.ErrHomeInUse) {
		t.Fatalf("uncertain ack exposed target home: %v", err)
	}
	// An authenticated rollback for this still-known target can release it.
	swap.handleSwapCallback(context.Background(), agentws.SessionStateMsg{
		SessionID: sess.ID, State: "running", Detail: "swap failed; rolled back: image pull failed"})
	if _, pending := swap.pendingSwaps[sess.ID]; pending {
		t.Fatal("authenticated rollback left pending target")
	}
	if _, err := mgr.TombstoneHome(context.Background(), "", homeID); err != nil {
		t.Fatalf("authenticated rollback did not release target home: %v", err)
	}
}

func TestManagedSwapAndTombstoneSerializeBeforeTargetDispatch(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	s := seed(t, pool, 4)
	store := NewStore(pool)
	sess := runningSession(t, store, s)
	target := seedManagedApp(t, pool, `{"image":"target:1"}`)
	seedHome(t, pool, s.userID, target, s.hostID)
	var homeID string
	must(t, pool.QueryRow(context.Background(), `SELECT id::text FROM user_homes WHERE user_id=$1::uuid AND app_id=$2::uuid AND host_id=$3::uuid`, s.userID, target, s.hostID).Scan(&homeID))
	_, err := pool.Exec(context.Background(), `INSERT INTO managed_home_claims
		(user_id,canonical_app_id,host_id,state) VALUES ($1::uuid,$2::uuid,$3::uuid,'reserved')`, s.userID, target, s.hostID)
	must(t, err)
	app, err := store.GetLaunchApp(context.Background(), target)
	must(t, err)
	blocker, err := pool.Begin(context.Background())
	must(t, err)
	defer blocker.Rollback(context.Background()) //nolint:errcheck
	var locked string
	must(t, blocker.QueryRow(context.Background(), `SELECT canonical_app_id::text FROM managed_home_claims
		WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid FOR UPDATE`, s.userID, target).Scan(&locked))
	guardResult := make(chan error, 1)
	go func() { guardResult <- store.GuardHomeForSwap(context.Background(), sess.ID, s.userID, app, s.hostID) }()
	// Wait until Guard holds the user advisory and session locks and is blocked
	// on the claim. Start the tombstone concurrently, then release the claim;
	// it must see the durable swapping detail and refuse the deletion.
	deadline := time.Now().Add(3 * time.Second)
	for {
		var waiting int
		must(t, pool.QueryRow(context.Background(), `SELECT COUNT(*) FROM pg_stat_activity
			WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE '%managed_home_claims%' AND query LIKE '%FOR UPDATE%'`).Scan(&waiting))
		if waiting > 0 {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("swap never locked its session")
		}
		time.Sleep(10 * time.Millisecond)
	}
	tombstoneResult := make(chan error, 1)
	go func() {
		_, err := storage.NewLocal(pool, testHomeRoot).TombstoneHome(context.Background(), "", homeID)
		tombstoneResult <- err
	}()
	must(t, blocker.Rollback(context.Background()))
	select {
	case err := <-guardResult:
		must(t, err)
	case <-time.After(3 * time.Second):
		t.Fatal("swap claim guard did not finish")
	}
	select {
	case err := <-tombstoneResult:
		if !errors.Is(err, storage.ErrHomeInUse) {
			t.Fatalf("concurrent tombstone = %v, want home in use", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("tombstone did not finish after swap guard")
	}
}

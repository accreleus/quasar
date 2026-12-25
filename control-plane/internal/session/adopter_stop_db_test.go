package session

import (
	"context"
	"errors"
	"sync"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/storage"
	"github.com/jackc/pgx/v5/pgxpool"
)

// adopter_stop_db_test.go: sessions.adopter_stop_pending (#1654), the durable record that a
// failed adopter's stop is in flight.

func adopterStopPending(t *testing.T, pool *pgxpool.Pool, id string) bool {
	t.Helper()
	var pending bool
	must(t, pool.QueryRow(context.Background(),
		`SELECT adopter_stop_pending FROM sessions WHERE id = $1::uuid`, id).Scan(&pending))
	return pending
}

// lostStartAck parks, claims with the start ack lost, and returns the parked runtime k and
// its failed adopter q once q's stop is on its way.
func (f *warmFixture) lostStartAck(t *testing.T) (k, q string) {
	t.Helper()
	k = f.park(t)
	rejectAdoptionDispatch(f.disp, "lost start ack")
	res, err := f.coord.LaunchByProfile(context.Background(), f.userID,
		LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
	if err != nil {
		t.Fatalf("claim: %v", err)
	}
	q = res.Session.ID
	waitState(t, f, q, "failed")
	f.disp.waitStop(t, q)
	f.disp.setReject("")
	if !adopterStopPending(t, f.pool, q) {
		t.Fatal("the failed adopter's stop is in flight and not recorded")
	}
	return k, q
}

// restart replaces the control plane: a new Store and Coordinator on the same database, and a
// new agent connection that carries none of the old one's commands.
func (f *warmFixture) restart(t *testing.T) {
	t.Helper()
	f.coord.Close()
	f.store, f.disp = NewStore(f.pool), newWarmDispatcher(true)
	f.coord = newTestCoordinator(t, f.store, f.disp, testLogger(),
		WithHomeProvider(storage.NewLocal(f.pool, testHomeRoot)))
	f.coord.AgentReconnected(context.Background(), f.hostID)
}

func (f *warmFixture) proof(id string) {
	f.coord.AgentState(context.Background(), f.hostID,
		agentws.SessionStateMsg{SessionID: id, State: "stopped", HomeCleanupQualified: true})
}

func (f *warmFixture) wantHolder(t *testing.T, when, want string) {
	t.Helper()
	if got := f.holder(t); got != want {
		t.Fatalf("hold = %q %s, want %q", got, when, want)
	}
}

func TestTheHoldSurvivesAControlPlaneRestartDuringTheFailedAdoptersStop(t *testing.T) {
	f := newWarmFixture(t, 4)
	k, q := f.lostStartAck(t)
	f.restart(t)

	f.proof(k)
	f.wantHolder(t, "after the old runtime's proof on the restarted control plane", q)
	withHomeHoldSettleWait(t, 300*time.Millisecond)
	_, err := f.launch(t, f.steam)
	var refused *ParkedClaimRefusedError
	if !errors.As(err, &refused) || refused.HolderID != q {
		t.Fatalf("relaunch while the failed session's stop is in flight = %v, want the 503 stopping answer naming %s", err, q)
	}

	f.proof(q)
	f.wantHolder(t, "after the failed adopter's own proof", "")
	if adopterStopPending(t, f.pool, q) {
		t.Error("the failed adopter's own proof left its stop recorded as in flight")
	}
}

func TestAFailedAdoptersStopSlowerThanTheSettleWindowKeepsTheHold(t *testing.T) {
	f := newWarmFixture(t, 4)
	k, q := f.lostStartAck(t)
	must(t, exec(t, f.pool, `UPDATE sessions SET created_at = now() - interval '1 hour',
		assigned_at = now() - interval '1 hour', ended_at = now() - interval '1 hour'
		WHERE id IN ($1::uuid, $2::uuid)`, k, q))

	f.proof(k)
	f.wantHolder(t, "after an old runtime's proof an hour into the stop", q)
	withHomeHoldSettleWait(t, 300*time.Millisecond)
	if _, err := f.launch(t, f.steam); !errors.Is(err, ErrHomeConflict) {
		t.Fatalf("relaunch an hour into the stop = %v, want home_conflict", err)
	}
	f.proof(q)
	f.wantHolder(t, "after the failed adopter's own proof", "")
}

// The stop is lost with the control plane and the agent never answers it. The hold must still
// end: the 30 s reconcile asks for each runtime in turn, and an agent answers a stop for an id
// it retired or never ran with a proof (agent.rs, ControlMsg::SessionStop).
func TestAFailedAdoptersLostStopIsAskedForAgainUntilItsProofArrives(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	k, q := f.lostStartAck(t)
	f.coord.HostDisconnected(ctx, f.hostID)
	f.restart(t)
	if !adopterStopPending(t, f.pool, q) {
		t.Fatal("losing the host cleared a stop nobody answered")
	}

	f.coord.ReconcilePendingHomesAtRegister(ctx, f.hostID, warmEpoch{f.disp})
	if f.disp.stopsFor(k) != 1 {
		t.Fatalf("register scan sent %d stops for the old runtime, want 1", f.disp.stopsFor(k))
	}
	f.proof(k)
	f.wantHolder(t, "after the old runtime's proof", q)

	f.coord.ReconcilePendingHomes(ctx, f.hostID, warmEpoch{f.disp})
	if f.disp.stopsFor(q) != 1 {
		t.Fatalf("reconcile sent %d stops for the failed adopter holding the home, want 1", f.disp.stopsFor(q))
	}
	f.proof(q)
	f.wantHolder(t, "after the failed adopter's proof", "")
	if adopterStopPending(t, f.pool, q) {
		t.Error("the failed adopter's proof left its stop recorded as in flight")
	}
}

// Only the adopter's own applied proof from its own host clears the record, and it does so
// before the old runtime's proof as well as after it.
func TestOnlyTheFailedAdoptersOwnProofClearsItsStop(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	k, q := f.lostStartAck(t)

	must(t, f.store.ClearQualifiedHomeHolds(ctx, "00000000-0000-4000-8000-000000000000", q))
	if !adopterStopPending(t, f.pool, q) {
		t.Fatal("another host's proof cleared the stop")
	}
	canceled, cancel := context.WithCancel(ctx)
	cancel()
	f.coord.AgentState(canceled, f.hostID, agentws.SessionStateMsg{SessionID: q, State: "stopped", HomeCleanupQualified: true})
	if !adopterStopPending(t, f.pool, q) {
		t.Fatal("a proof that was not applied cleared the stop")
	}

	f.proof(q)
	if adopterStopPending(t, f.pool, q) {
		t.Fatal("the failed adopter's own proof left its stop recorded as in flight")
	}
	f.wantHolder(t, "after the failed adopter's proof alone", k)
	f.proof(k)
	f.wantHolder(t, "after both proofs", "")
}

func TestDeletingTheHostRemovesTheFailedAdoptersStop(t *testing.T) {
	f := newWarmFixture(t, 4)
	_, q := f.lostStartAck(t)
	must(t, exec(t, f.pool, `DELETE FROM hosts WHERE id = $1::uuid`, f.hostID))
	var left int
	must(t, f.pool.QueryRow(context.Background(),
		`SELECT count(*) FROM sessions WHERE id = $1::uuid OR adopter_stop_pending`, q).Scan(&left))
	if left != 0 {
		t.Errorf("%d session rows left with a stop in flight on a deleted host, want 0", left)
	}
}

// A crash right after the send must find the record, so it commits before the stop leaves.
func TestAFailedAdoptersStopIsRecordedBeforeItIsSent(t *testing.T) {
	f := newWarmFixture(t, 4)
	var mu sync.Mutex
	recorded := map[string]bool{}
	probe := &hookedWarmDispatcher{warmDispatcher: f.disp, onSend: func(v any) {
		stop, ok := v.(agentws.SessionStopCmd)
		if !ok {
			return
		}
		var pending bool
		err := f.pool.QueryRow(context.Background(),
			`SELECT adopter_stop_pending FROM sessions WHERE id = $1::uuid`, stop.SessionID).Scan(&pending)
		mu.Lock()
		recorded[stop.SessionID] = err == nil && pending
		mu.Unlock()
	}}
	f.coord = newTestCoordinator(t, f.store, probe, testLogger(),
		WithHomeProvider(storage.NewLocal(f.pool, testHomeRoot)))
	_, q := f.lostStartAck(t)
	mu.Lock()
	defer mu.Unlock()
	if !recorded[q] {
		t.Error("the failed adopter's stop was sent before it was recorded")
	}
}

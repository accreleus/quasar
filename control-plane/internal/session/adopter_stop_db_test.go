package session

import (
	"context"
	"errors"
	"net/http/httptest"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/storage"
	"github.com/gorilla/websocket"
	"github.com/jackc/pgx/v5/pgxpool"
)

// adopter_stop_db_test.go: sessions.adopter_stop_pending (#1654), the durable record that an
// ended adopter owes its own cleanup proof.

func adopterStopPending(t *testing.T, pool *pgxpool.Pool, id string) bool {
	t.Helper()
	var pending bool
	must(t, pool.QueryRow(context.Background(),
		`SELECT adopter_stop_pending FROM sessions WHERE id = $1::uuid`, id).Scan(&pending))
	return pending
}

// claimParkedWith parks, sets how the agent answers, claims, and returns the parked runtime k
// and its adopter q.
func (f *warmFixture) claimParkedWith(t *testing.T, reject string) (k, q string) {
	t.Helper()
	k = f.park(t)
	f.disp.setReject(reject)
	res, err := f.coord.LaunchByProfile(context.Background(), f.userID,
		LaunchParams{AppID: f.steam, DeviceID: f.deviceID, Mic: true})
	if err != nil {
		t.Fatalf("claim: %v", err)
	}
	return k, res.Session.ID
}

// lostStartAck ends the claim by failStart, with q's stop on its way.
func (f *warmFixture) lostStartAck(t *testing.T) (k, q string) {
	t.Helper()
	k, q = f.claimParkedWith(t, "start-ack")
	waitState(t, f, q, "failed")
	f.disp.waitStop(t, q)
	f.disp.setReject("")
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

// The restart lands while the start is out: nothing but the reap on reconnect ends the row.
func TestAnAdopterReapedAfterARestartKeepsTheHoldUntilItsOwnProof(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	k, q := f.claimParkedWith(t, "")
	f.disp.waitFor(t, "start")
	f.restart(t)
	if got := readRow(t, f.pool, q).State; got != "failed" {
		t.Fatalf("adopter state = %s after the restart's reconnect, want failed", got)
	}

	f.proof(k)
	f.wantHolder(t, "after the old runtime's proof", q)
	f.coord.ReconcilePendingHomes(ctx, f.hostID, warmEpoch{f.disp})
	if f.disp.stopsFor(q) != 1 {
		t.Fatalf("reconcile sent %d stops for the reaped adopter holding the home, want 1", f.disp.stopsFor(q))
	}
	f.proof(q)
	f.wantHolder(t, "after the reaped adopter's own proof", "")
}

func TestAnAdopterTheStartWatchdogFailsKeepsTheHoldUntilItsOwnProof(t *testing.T) {
	f := newWarmFixture(t, 4)
	k, q := f.claimParkedWith(t, "")
	f.disp.waitFor(t, "start")
	watchdog := newTestCoordinator(t, f.store, f.disp, testLogger())
	watchdog.startToRunningTimeout = time.Millisecond
	watchdog.watchStartToRunning(q, f.hostID)
	if got := readRow(t, f.pool, q).State; got != "failed" {
		t.Fatalf("adopter state = %s after the start watchdog, want failed", got)
	}

	f.proof(k)
	f.wantHolder(t, "after the old runtime's proof", q)
	f.proof(q)
	f.wantHolder(t, "after the timed-out adopter's own proof", "")
}

// A held stop is no cleanup proof, and a stop that landed before the adopter's first report
// left the hold on the old runtime.
func TestAnAdopterStoppedBeforeItRanOwesItsProofAfterAHeldStop(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	k, q := f.claimParkedWith(t, "")
	f.disp.waitFor(t, "start")
	if _, err := f.coord.Stop(ctx, q, "user_requested"); err != nil {
		t.Fatalf("stop the adopter: %v", err)
	}
	f.coord.AgentState(ctx, f.hostID, heldStop(q))
	if got := readRow(t, f.pool, q).State; got != "stopped" {
		t.Fatalf("adopter state = %s after its held stop, want stopped", got)
	}

	f.proof(k)
	f.wantHolder(t, "after the old runtime's proof", q)
	f.proof(q)
	f.wantHolder(t, "after the stopped adopter's own proof", "")
}

// The teardown bound ends a stop the host never answered (#1880): no proof either.
func TestAnAdopterWhoseStopRanOverTheTeardownBoundOwesItsProof(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	k, q := f.claimParkedWith(t, "")
	f.disp.waitFor(t, "start")
	if _, err := f.coord.Stop(ctx, q, "user_requested"); err != nil {
		t.Fatalf("stop the adopter: %v", err)
	}
	if _, err := f.store.EndOverdueStop(ctx, q); err != nil {
		t.Fatalf("end the overdue stop: %v", err)
	}
	// An agent leaves out of its heartbeat an adopter still waiting for the old runtime
	// (agent.rs, running_ids), which ends the teardown hold before either proof.
	if ids, err := f.store.ReleaseTeardownHolds(ctx, f.hostID, []string{k}); err != nil || len(ids) != 1 || ids[0] != q {
		t.Fatalf("released teardown holds = %v, %v, want the adopter's", ids, err)
	}

	f.proof(k)
	f.wantHolder(t, "after the old runtime's proof", q)
	f.proof(q)
	f.wantHolder(t, "after the timed-out adopter's own proof", "")
}

// No session_start was sent, so nothing runs under the adopter's id: the old runtime's proof
// alone frees the home.
func TestAnAdopterFailedBeforeItsStartOwesNoProof(t *testing.T) {
	f := newWarmFixture(t, 4)
	k, q := f.claimParkedWith(t, "assign")
	waitState(t, f, q, "failed")
	if adopterStopPending(t, f.pool, q) {
		t.Fatal("an adopter that was never started is recorded as owing a proof")
	}
	f.proof(k)
	f.wantHolder(t, "after the old runtime's proof", "")
}

// The rows were created, assigned and ended an hour ago, so a limit read from one of those
// times fails here. Past homeHoldSettleWindow only the launch answer changes, to home_conflict.
func TestAnHourOldFailedAdopterStillTakesTheHoldAndARelaunchIsAHomeConflict(t *testing.T) {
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

// The deleted host takes the failed adopter's row and mark with it, so nobody can prove its
// cleanup any more. The hold that is left keeps the claim and the user, until an admin
// releases the claim and names the hold (#347).
func TestDeletingTheHostLeavesTheFailedAdoptersHoldUntilAnAdminReleasesIt(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	k, q := f.lostStartAck(t)
	f.proof(k)
	f.wantHolder(t, "after the old runtime's proof", q)

	f.forgetHost(t)

	var rows int
	must(t, f.pool.QueryRow(ctx, `SELECT count(*) FROM sessions WHERE id = $1::uuid`, q).Scan(&rows))
	if rows != 0 {
		t.Error("the failed adopter's row outlived its host")
	}
	var state, reason string
	var held bool
	must(t, f.pool.QueryRow(ctx, `SELECT state, COALESCE(conflict_reason, ''), pending_home_token IS NOT NULL
		FROM managed_home_claims WHERE user_id = $1::uuid AND canonical_app_id = $2::uuid`,
		f.userID, f.steam).Scan(&state, &reason, &held))
	if state != "conflict" || reason != "claim_owner_missing" || !held {
		t.Errorf("claim = %s/%s held=%v, want conflict/claim_owner_missing still held", state, reason, held)
	}
	if err := f.releaseClaim(f.steam, "claim_owner_missing", false); !errors.Is(err, storage.ErrClaimInUse) {
		t.Errorf("release that does not name the hold = %v, want claim in use", err)
	}
	f.wantHolder(t, "after the refused release", q)
	users, err := auth.NewService(f.pool, auth.DefaultParams(), time.Hour)
	must(t, err)
	if err := users.DeleteUser(ctx, "", f.userID); !errors.Is(err, auth.ErrHomeCleanupPending) {
		t.Errorf("delete of the user with a held home = %v, want home cleanup pending", err)
	}

	if err := f.releaseClaim(f.steam, "claim_owner_missing", true); err != nil {
		t.Fatalf("release that names the hold: %v", err)
	}
	if n := f.claimCount(t); n != 0 {
		t.Errorf("%d claims left after the release, want 0", n)
	}
	if err := users.DeleteUser(ctx, "", f.userID); err != nil {
		t.Errorf("delete of the user after the release: %v", err)
	}
}

// A re-enrollment keeps the host row, so the register scan finds the failed adopter and its
// proof on the new connection ends the hold. Over the real agent endpoint.
func TestAReEnrolledHostsProofReleasesTheFailedAdoptersHold(t *testing.T) {
	f := newWarmFixture(t, 4)
	ctx := context.Background()
	k, q := f.lostStartAck(t)
	f.proof(k)
	f.wantHolder(t, "after the old runtime's proof", q)
	// As the agent's disconnect leaves it; a live host refuses a re-enrollment.
	must(t, exec(t, f.pool, `UPDATE hosts SET status = 'offline', agent_disconnected_at = now()
		WHERE id = $1::uuid`, f.hostID))
	var node string
	must(t, f.pool.QueryRow(ctx, `SELECT node_name FROM hosts WHERE id = $1::uuid`, f.hostID).Scan(&node))
	const token = "re-enroll-1654"
	seedBoundSingleUseToken(t, f.pool, token, node)

	registry := agentws.NewRegistry(testLogger())
	h := agentws.NewHandler(f.pool, testLogger(), registry,
		newTestCoordinator(t, f.store, registry, testLogger()), nil, nil, nil)
	t.Cleanup(h.Close)
	srv := httptest.NewServer(h)
	t.Cleanup(srv.Close)
	ws, _, err := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(srv.URL, "http"), nil)
	must(t, err)
	t.Cleanup(func() { _ = ws.Close() })
	_ = ws.SetReadDeadline(time.Now().Add(15 * time.Second))
	must(t, ws.WriteJSON(map[string]any{
		"type": "register", "node_name": node, "agent_version": "test",
		"auth": map[string]string{"enrollment_token": token}, "terminal_home_cleanup_v1": true,
	}))
	if registered := readAgentCommand(t, ws); registered["host_id"] != f.hostID {
		t.Fatalf("re-enrollment as %s = %+v, want the same host %s", node, registered, f.hostID)
	}
	must(t, ws.WriteJSON(map[string]any{
		"type": "capacity", "host": map[string]any{"cpu_cores": 8, "mem_mb": 32000}, "gpus": []any{},
	}))

	ids, err := f.store.HeldTerminalSessionIDsOnHostAtRegister(ctx, f.hostID)
	must(t, err)
	if !slices.Equal(ids, []string{q}) {
		t.Fatalf("register scan lists %v, want the failed adopter %s", ids, q)
	}
	for {
		if msg := readAgentCommand(t, ws); msg["type"] == "session_stop" && msg["session_id"] == q {
			break
		}
	}
	must(t, ws.WriteJSON(map[string]any{"type": "session_state", "session_id": q, "state": "stopped"}))
	waitFor(t, func() bool { return f.holder(t) == "" })
	if adopterStopPending(t, f.pool, q) {
		t.Error("the failed adopter's proof released the home and left its mark")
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

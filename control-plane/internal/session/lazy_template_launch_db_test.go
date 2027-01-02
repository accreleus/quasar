package session

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/audit"
	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/jackc/pgx/v5/pgxpool"
)

type heldTemplatePreparation struct {
	called  chan struct{}
	release chan struct{}
}

func (p *heldTemplatePreparation) PrepareLazyImage(ctx context.Context, hostID, imageRef string) error {
	select {
	case p.called <- struct{}{}:
	default:
	}
	select {
	case <-p.release:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

type lazyTemplateLaunch struct {
	prep      *heldTemplatePreparation
	disp      *fakeDispatcher
	coord     *Coordinator
	store     *Store
	pool      *pgxpool.Pool
	hostID    string
	sessionID string
}

// startLazyTemplateLaunch performs an operator launch whose preparation is
// held, and returns once the coordinator is waiting on it. Given epochs, the
// agent connection reports them (ledger or not).
func startLazyTemplateLaunch(t *testing.T, epochs ...*scriptedHomeEpoch) lazyTemplateLaunch {
	t.Helper()
	pool := testDB(t)
	s := seed(t, pool, 2)
	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := authSvc.Register(context.Background(), "lazy-template@test.local", "lazy-template", "unrelated-pw-09"); err != nil {
		t.Fatal(err)
	}
	token := loginTok(t, authSvc, "lazy-template@test.local", "unrelated-pw-09")
	var appID string
	must(t, pool.QueryRow(context.Background(), `INSERT INTO apps(name, runtime_spec, default_encode_slots)
		VALUES('lazy-template', '{"image":"quasar-local/xfce-desktop:2026.08.08"}', 1) RETURNING id::text`).Scan(&appID))
	entitleAll(t, pool, appID)
	prep := &heldTemplatePreparation{called: make(chan struct{}, 1), release: make(chan struct{})}
	disp := newFakeDispatcher(true)
	store := NewStore(pool)
	var d Dispatcher = disp
	if len(epochs) > 0 {
		d = &homeEpochDispatcher{fakeDispatcher: disp, epochs: epochs}
	}
	coord := newTestCoordinator(t, store, d, testLogger(), WithLazyImagePreparer(prep), WithAuditor(audit.NewStore(pool)))
	mux := http.NewServeMux()
	ah := auth.NewHandler(authSvc)
	NewHandler(coord, store).Register(mux, ah.RequireAuth, ah.RequireAdmin)
	srv := httptest.NewServer(mux)
	t.Cleanup(srv.Close)
	resp := doJSON(t, http.MethodPost, srv.URL+"/v1/sessions", token, map[string]any{"app_id": appID})
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("POST /v1/sessions = %d, want 201", resp.StatusCode)
	}
	var body struct {
		Session struct{ ID, State string } `json:"session"`
	}
	if err := json.NewDecoder(resp.Body).Decode(&body); err != nil {
		t.Fatal(err)
	}
	if body.Session.State != "assigned" {
		t.Fatalf("state = %q, want assigned", body.Session.State)
	}
	select {
	case <-prep.called:
	case <-time.After(5 * time.Second):
		t.Fatal("preparation not requested")
	}
	if got := disp.types(); len(got) != 0 {
		t.Fatalf("assigned before image ready: %v", got)
	}
	return lazyTemplateLaunch{prep: prep, disp: disp, coord: coord, store: store, pool: pool, hostID: s.hostID, sessionID: body.Session.ID}
}

// assertNeverAssigned releases the held preparation and proves the ended
// session is not assigned to the agent afterwards.
func (l lazyTemplateLaunch) assertNeverAssigned(t *testing.T) {
	t.Helper()
	close(l.prep.release)
	// sawAssign fires for every acked command, stop included, so inspect the
	// recorded command types once the waiter has had time to act.
	time.Sleep(1500 * time.Millisecond)
	for _, typ := range l.disp.types() {
		if typ == "assign" || typ == "start" {
			t.Fatalf("ended session dispatched %q: %v", typ, l.disp.types())
		}
	}
}

// An operator receives the existing 201/assigned response while the selected
// template builds. Assignment cannot outrun verified image preparation.
func TestOperatorLazyTemplateLaunchWaitsBeforeAssign(t *testing.T) {
	t.Parallel()
	l := startLazyTemplateLaunch(t)
	close(l.prep.release)
	select {
	case <-l.disp.sawAssign:
	case <-time.After(5 * time.Second):
		t.Fatal("no assignment after preparation")
	}
	if got := l.disp.types(); len(got) == 0 || got[0] != "assign" {
		t.Fatalf("dispatches = %v", got)
	}
}

// A control-plane restart or agent reconnect during the build reaps the
// undispatched assigned row. The waiter must not resurrect it.
func TestLazyTemplateWaitEndsOnAgentReconnect(t *testing.T) {
	t.Parallel()
	l := startLazyTemplateLaunch(t)
	l.coord.AgentReconnected(context.Background(), l.hostID)
	sess, err := l.store.Get(context.Background(), l.sessionID)
	must(t, err)
	if sess.State != StateFailed {
		t.Fatalf("state after reconnect = %s, want failed", sess.State)
	}
	l.assertNeverAssigned(t)
}

// A stop during the build cancels the wait and sends no assignment.
func TestLazyTemplateWaitEndsOnStop(t *testing.T) {
	t.Parallel()
	l := startLazyTemplateLaunch(t)
	if _, err := l.coord.Stop(context.Background(), l.sessionID, "user"); err != nil {
		t.Fatal(err)
	}
	l.assertNeverAssigned(t)
	sess, err := l.store.Get(context.Background(), l.sessionID)
	must(t, err)
	if sess.State == StateFailed {
		t.Fatalf("user stop during preparation was recorded as failed: %+v", sess.ErrorMessage)
	}
}

// On an agent without the home-cleanup ledger nothing answers the stop of a
// launch still in its image wait, so the control plane ends it (#940). The row
// must end before the preparation is released: only the cancelled wait's
// error path may end it.
func TestLazyTemplateWaitEndsOnStopWithoutTheLedger(t *testing.T) {
	t.Parallel()
	l := startLazyTemplateLaunch(t, &scriptedHomeEpoch{capable: false, queued: true, result: agentws.AckResult{OK: true}})
	if _, err := l.coord.Stop(context.Background(), l.sessionID, "user"); err != nil {
		t.Fatal(err)
	}
	var sess Session
	for deadline := time.Now().Add(5 * time.Second); ; time.Sleep(100 * time.Millisecond) {
		var err error
		sess, err = l.store.Get(context.Background(), l.sessionID)
		must(t, err)
		if sess.State != StateStopping || time.Now().After(deadline) {
			break
		}
	}
	if sess.State != StateStopped || deref(sess.StopReason) != "user" {
		t.Fatalf("after the stop: state %s, stop_reason %q, want stopped / user", sess.State, deref(sess.StopReason))
	}
	for _, row := range sessionAuditRows(t, l.pool) {
		if row.Action == "session.failed" && row.Target == l.sessionID {
			t.Errorf("session.failed audited for a stop")
		}
	}
	l.assertNeverAssigned(t)
}

// budgets.assign_timeout_s is null while the image is prepared and the sum of the
// coordinator's waits once the assign begins (control-api.md §Session lifecycle fields).
func TestAssignTimeoutServedOnceTheAssignBegins(t *testing.T) {
	t.Parallel()
	l := startLazyTemplateLaunch(t)
	ctx := context.Background()
	read := func() (Session, *int) {
		t.Helper()
		sess, resp, err := NewHandler(l.coord, l.store).lockedSessionResp(ctx, l.sessionID)
		must(t, err)
		return sess, resp.Budgets.AssignTimeoutS
	}
	preparing, got := read()
	if preparing.State != StateAssigned || got != nil {
		t.Fatalf("during image preparation: state %s, assign_timeout_s %v, want assigned and null", preparing.State, intOrNil(got))
	}
	close(l.prep.release)
	select {
	case <-l.disp.sawAssign:
	case <-time.After(5 * time.Second):
		t.Fatal("no assignment after preparation")
	}
	want := int((assignAckTimeout + startAckTimeout + l.coord.startToRunningTimeout) / time.Second)
	assigned, got := read()
	if assigned.State != StateAssigned || got == nil || *got != want {
		t.Fatalf("after the assign began: state %s, assign_timeout_s %v, want assigned and %d", assigned.State, intOrNil(got), want)
	}
	// This fixture's app has no managed home, so the dispatch bind writes nothing
	// and the clock's bump is the only write between the two reads.
	if assigned.Revision != preparing.Revision+1 {
		t.Fatalf("revision %d after %d, want exactly one bump for null -> %d", assigned.Revision, preparing.Revision, want)
	}
	l.coord.AgentState(ctx, l.hostID, agentws.SessionStateMsg{SessionID: l.sessionID, State: "starting"})
	if starting, got := read(); starting.State != StateStarting || got != nil {
		t.Fatalf("past assigned: state %s, assign_timeout_s %v, want starting and null", starting.State, intOrNil(got))
	}
}

// The assign retries call startAssignClock again: only the first call may bump
// the revision, and a session's end drops its entry.
func TestStartAssignClockBumpsOnceAndIsForgotten(t *testing.T) {
	t.Parallel()
	l := startLazyTemplateLaunch(t) // preparation held: nothing else writes the row
	ctx := context.Background()
	revision := func() int64 {
		t.Helper()
		sess, err := l.store.Get(ctx, l.sessionID)
		must(t, err)
		return sess.Revision
	}
	began := func() bool { return assignClockBegan(l.coord, l.sessionID) }
	before := revision()
	l.coord.startAssignClock(l.sessionID)
	l.coord.startAssignClock(l.sessionID)
	if got := revision(); got != before+1 || !began() {
		t.Fatalf("two calls: revision %d after %d, entry %v; want one bump and an entry", got, before, began())
	}
	l.coord.forgetAppLaunchState(l.sessionID)
	if began() {
		t.Fatal("entry kept after the session's terminal cleanup")
	}
}

func assignClockBegan(c *Coordinator, sessionID string) bool {
	c.life.stateMu.RLock()
	defer c.life.stateMu.RUnlock()
	return c.life.assigning[sessionID]
}

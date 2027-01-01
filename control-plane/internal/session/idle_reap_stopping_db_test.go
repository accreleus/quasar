package session

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/audit"
	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/storage"
)

// #1862: a host that was echoed idle_reap_stopping_v1 reports `stopping` before the
// never-connected reap's `failed`. semantics: control-api.md §Session lifecycle fields,
// "With idle_reap_stopping_v1"

const (
	reapText = "idle: transport never established"
	reapCode = "client_never_connected"
)

type reapServer struct {
	srv    *httptest.Server
	pool   *pgxpool.Pool
	store  *Store
	coord  *Coordinator
	h      *Handler
	s      seedIDs
	token  string
	userID string
}

func newReapServer(t *testing.T, email, username string) reapServer {
	t.Helper()
	pool := testDB(t)
	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	if err != nil {
		t.Fatalf("auth service: %v", err)
	}
	store := NewStore(pool)
	coord := newTestCoordinator(t, store, newFakeDispatcher(true), testLogger(),
		WithHomeProvider(storage.NewLocal(pool, testHomeRoot)), WithAuditor(audit.NewStore(pool)))
	mux := http.NewServeMux()
	authHandler := auth.NewHandler(authSvc)
	authHandler.Register(mux)
	h := NewHandler(coord, store)
	h.Register(mux, authHandler.RequireAuth, authHandler.RequireAdmin)
	srv := httptest.NewServer(mux)
	t.Cleanup(srv.Close)

	s := seed(t, pool, 8)
	token, userID := registerUser(t, context.Background(), authSvc, email, username)
	return reapServer{srv: srv, pool: pool, store: store, coord: coord, h: h, s: s, token: token, userID: userID}
}

// running is a session of the registered user that reached `running` with nobody connected.
func (r reapServer) running(t *testing.T, appID string, managedHome bool) Session {
	t.Helper()
	ctx := context.Background()
	p := launchParams(r.s)
	p.UserID, p.AppID, p.ManagedHome, p.PinHostID = r.userID, appID, managedHome, r.s.hostID
	sess, err := r.store.ScheduleAndCreate(ctx, p)
	must(t, err)
	sess, err = r.store.Transition(ctx, sess.ID, StateRunning, nil, nil)
	must(t, err)
	return sess
}

func (r reapServer) reapStopping(id string) {
	r.coord.AgentState(context.Background(), r.s.hostID, agentws.SessionStateMsg{SessionID: id,
		State: "stopping", Detail: "tearing down", EndReason: strptr(EndReasonIdleTimeout)})
}

func (r reapServer) reapFailed(id string) {
	text, code := reapText, reapCode
	r.coord.AgentState(context.Background(), r.s.hostID, agentws.SessionStateMsg{SessionID: id,
		State: "failed", Error: &text, ReasonCode: &code, EndReason: strptr(EndReasonIdleTimeout)})
}

func (r reapServer) delete(t *testing.T, id string) (int, string) {
	t.Helper()
	resp := doJSON(t, http.MethodDelete, r.srv.URL+"/v1/sessions/"+id, r.token, nil)
	return resp.StatusCode, decodeSessionResp(t, resp).State
}

// want is the stored outcome: state, end_reason, failure_code and the count of
// session.failed audit rows.
func (r reapServer) want(t *testing.T, when, id string, state State, endReason, code string, failedAudits int) {
	t.Helper()
	got, err := r.store.Get(context.Background(), id)
	must(t, err)
	if got.State != state || deref(got.FailureCode) != code {
		t.Errorf("%s: row = %s, failure_code %q; want %s, %q", when, got.State, deref(got.FailureCode), state, code)
	}
	wantText := ""
	if code != "" {
		wantText = reapText
	}
	if deref(got.ErrorMessage) != wantText {
		t.Errorf("%s: error_message = %q, want %q", when, deref(got.ErrorMessage), wantText)
	}
	if er := served(t, r.h, id).EndReason; deref(er) != endReason {
		t.Errorf("%s: end_reason = %q, want %q", when, deref(er), endReason)
	}
	n := 0
	for _, row := range sessionAuditRows(t, r.pool) {
		if row.Action == "session.failed" && row.Target == id {
			n++
		}
	}
	if n != failedAudits {
		t.Errorf("%s: %d session.failed audit rows, want %d", when, n, failedAudits)
	}
}

func TestNeverConnectedReapReadsStoppingThenFailed(t *testing.T) {
	t.Parallel()
	r := newReapServer(t, "reap@test.local", "reapuser")
	app := seedManagedApp(t, r.pool, `{"image":"reap:1"}`)
	provisionHome(t, r.pool, r.userID, app, r.s.hostID)
	holder := r.running(t, app, true)

	// Before the report the holder is a live session: nothing says a retry will work.
	resp, body := launchHTTP(t, r.srv.URL, r.token, app)
	if resp.StatusCode != http.StatusConflict || body.Error.Code != "home_in_use" {
		t.Fatalf("launch beside a running holder: %d %q, want 409 home_in_use", resp.StatusCode, body.Error.Code)
	}
	if strings.Contains(body.Error.Message, "shutting down") || resp.Header.Get("Retry-After") != "" {
		t.Errorf("a running holder was answered as one shutting down: %q, Retry-After %q",
			body.Error.Message, resp.Header.Get("Retry-After"))
	}

	r.reapStopping(holder.ID)
	r.want(t, "after stopping", holder.ID, StateStopping, EndReasonIdleTimeout, "", 0)

	resp, body = launchHTTP(t, r.srv.URL, r.token, app)
	if resp.StatusCode != http.StatusConflict || body.Error.Code != "home_in_use" {
		t.Fatalf("launch during the teardown: %d %q, want 409 home_in_use", resp.StatusCode, body.Error.Code)
	}
	if !strings.Contains(body.Error.Message, "shutting down") || body.Error.SessionID != holder.ID {
		t.Errorf("message %q, session_id %q; want the shutting-down wording naming %s",
			body.Error.Message, body.Error.SessionID, holder.ID)
	}
	if _, has := body.Raw["reason"]; has {
		t.Errorf("a stopping holder carries no reason, got %v", body.Raw["reason"])
	}
	if got := resp.Header.Get("Retry-After"); got != homeStoppingRetryAfterSeconds {
		t.Errorf("Retry-After = %q, want %q", got, homeStoppingRetryAfterSeconds)
	}

	// A swap into the same home is refused the same way, without the header.
	other := r.running(t, r.s.appID, false)
	swap := doJSON(t, http.MethodPost, r.srv.URL+"/v1/sessions/"+other.ID+"/swap", r.token, map[string]string{"app_id": app})
	defer swap.Body.Close()
	var refused derived409Body
	must(t, json.NewDecoder(swap.Body).Decode(&refused))
	if swap.StatusCode != http.StatusConflict || refused.Error.Code != "home_in_use" || refused.Error.SessionID != holder.ID {
		t.Fatalf("swap during the teardown: %d %q naming %q, want 409 home_in_use naming %s",
			swap.StatusCode, refused.Error.Code, refused.Error.SessionID, holder.ID)
	}
	if got := swap.Header.Values("Retry-After"); len(got) != 0 {
		t.Errorf("a swap carries Retry-After %q, want none", got)
	}

	r.reapFailed(holder.ID)
	r.want(t, "after failed", holder.ID, StateFailed, EndReasonIdleTimeout, reapCode, 1)

	resp, body = launchHTTP(t, r.srv.URL, r.token, app)
	if resp.StatusCode != http.StatusCreated {
		t.Errorf("relaunch after failed: %d %q %q, want 201", resp.StatusCode, body.Error.Code, body.Error.Message)
	}
}

// A stop first keeps the stop's outcome; a stop after the agent's `stopping` changes nothing.
func TestDeleteAroundTheNeverConnectedReap(t *testing.T) {
	t.Parallel()
	r := newReapServer(t, "reapdelete@test.local", "reapdelete")

	before := r.running(t, r.s.appID, false)
	if status, state := r.delete(t, before.ID); status != http.StatusAccepted || state != string(StateStopping) {
		t.Fatalf("DELETE before the report: %d %s, want 202 stopping", status, state)
	}
	r.reapStopping(before.ID)
	r.reapFailed(before.ID)
	r.want(t, "DELETE before the report", before.ID, StateStopped, EndReasonUserStopped, "", 0)

	between := r.running(t, r.s.appID, false)
	r.reapStopping(between.ID)
	if status, state := r.delete(t, between.ID); status != http.StatusAccepted || state != string(StateStopping) {
		t.Fatalf("DELETE during the teardown: %d %s, want 202 stopping", status, state)
	}
	r.want(t, "DELETE during the teardown, before failed", between.ID, StateStopping, EndReasonIdleTimeout, "", 0)
	r.reapFailed(between.ID)
	r.want(t, "DELETE during the teardown", between.ID, StateFailed, EndReasonIdleTimeout, reapCode, 1)
	got, err := r.store.Get(context.Background(), between.ID)
	must(t, err)
	if got.StopReason != nil {
		t.Errorf("DELETE during the teardown: stop_reason = %q, want null", *got.StopReason)
	}

	after := r.running(t, r.s.appID, false)
	r.reapStopping(after.ID)
	r.reapFailed(after.ID)
	if status, state := r.delete(t, after.ID); status != http.StatusOK || state != string(StateFailed) {
		t.Fatalf("DELETE after failed: %d %s, want 200 failed", status, state)
	}
	r.want(t, "DELETE after failed", after.ID, StateFailed, EndReasonIdleTimeout, reapCode, 1)
}

// Only the never-connected code keeps a failure on a stopping row; the stop that was
// not the idle reap is the first arm of TestDeleteAroundTheNeverConnectedReap.
func TestOnlyTheNeverConnectedCodeKeepsAFailureOnAStoppingRow(t *testing.T) {
	t.Parallel()
	r := newReapServer(t, "reapnarrow@test.local", "reapnarrow")
	ctx := context.Background()
	other := "app_crashed"

	uncoded := r.running(t, r.s.appID, false)
	r.reapStopping(uncoded.ID)
	lost := "idle: transport lost"
	r.coord.AgentState(ctx, r.s.hostID, agentws.SessionStateMsg{SessionID: uncoded.ID, State: "failed", Error: &lost})
	r.want(t, "no code", uncoded.ID, StateStopped, EndReasonIdleTimeout, "", 0)

	otherCode := r.running(t, r.s.appID, false)
	r.reapStopping(otherCode.ID)
	r.coord.AgentState(ctx, r.s.hostID, agentws.SessionStateMsg{SessionID: otherCode.ID, State: "failed",
		Error: &lost, ReasonCode: &other})
	r.want(t, "another code", otherCode.ID, StateStopped, EndReasonIdleTimeout, "", 0)
}

// A `stopping` row does not outlive its agent's connection (amendment 99): the case ends
// `stopped`, and the agent's later `failed` is dropped. Deliberate, see control-api.md
// §Session lifecycle fields, "The agent's connection ends during the teardown".
func TestNeverConnectedReapInterruptedByAReconnectEndsStopped(t *testing.T) {
	t.Parallel()
	for name, interrupt := range map[string]func(*Coordinator, context.Context, string){
		"agent connection lost": (*Coordinator).HostDisconnected,
		"agent registers again": (*Coordinator).AgentReconnected,
	} {
		t.Run(name, func(t *testing.T) {
			r := newReapServer(t, "reapblip@test.local", "reapblip")
			sess := r.running(t, r.s.appID, false)
			r.reapStopping(sess.ID)
			interrupt(r.coord, context.Background(), r.s.hostID)
			r.want(t, name, sess.ID, StateStopped, EndReasonIdleTimeout, "", 0)
			r.reapFailed(sess.ID)
			r.want(t, name+", then the late failed", sess.ID, StateStopped, EndReasonIdleTimeout, "", 0)
		})
	}
}

// A DELETE that read a live row and finds it ended under the row lock answers 200 with
// the ended session, not 500.
func TestDeleteRacingTheFailedReportAnswersTheEndedSession(t *testing.T) {
	t.Parallel()
	r := newReapServer(t, "reaprace@test.local", "reaprace")
	ctx := context.Background()
	sess := r.running(t, r.s.appID, false)
	r.reapStopping(sess.ID)

	// Holding the `failed` uncommitted lets the DELETE's reads pass and parks it on the row lock.
	tx, err := r.pool.Begin(ctx)
	must(t, err)
	defer tx.Rollback(ctx) //nolint:errcheck
	_, err = tx.Exec(ctx, `UPDATE sessions SET state='failed', failure_code=$2, error_message=$3, ended_at=now()
		WHERE id=$1::uuid`, sess.ID, reapCode, reapText)
	must(t, err)

	req, err := http.NewRequestWithContext(ctx, http.MethodDelete, r.srv.URL+"/v1/sessions/"+sess.ID, nil)
	must(t, err)
	req.Header.Set("Authorization", "Bearer "+r.token)
	type answer struct {
		resp *http.Response
		err  error
	}
	done := make(chan answer, 1)
	go func() {
		resp, err := http.DefaultClient.Do(req)
		done <- answer{resp, err}
	}()
	waitFor(t, func() bool {
		var blocked bool
		err := r.pool.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM pg_stat_activity
			WHERE datname = current_database() AND $1::integer = ANY(pg_blocking_pids(pid)))`,
			int(tx.Conn().PgConn().PID())).Scan(&blocked)
		return err == nil && blocked
	})
	must(t, tx.Commit(ctx))

	a := <-done
	must(t, a.err)
	if a.resp.StatusCode != http.StatusOK {
		a.resp.Body.Close()
		t.Fatalf("DELETE racing the failed report: %d, want 200", a.resp.StatusCode)
	}
	if got := decodeSessionResp(t, a.resp); got.State != string(StateFailed) || deref(got.FailureCode) != reapCode {
		t.Errorf("answered %s with failure_code %q, want failed with %q", got.State, deref(got.FailureCode), reapCode)
	}
}

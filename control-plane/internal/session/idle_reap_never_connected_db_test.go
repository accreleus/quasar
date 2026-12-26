package session

import (
	"context"
	"testing"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/audit"
)

// #1795: pins what the agent's two idle-reap report orders (node-agent/src/session/runner.rs)
// are stored as. semantics: control-api.md §Session lifecycle fields
func TestIdleReapReportsAreStoredFailedWithTheCodeOrStopped(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	store := NewStore(pool)
	s := seed(t, pool, 4)
	coord := newTestCoordinator(t, store, newFakeDispatcher(true), testLogger(), WithAuditor(audit.NewStore(pool)))
	h := &Handler{store: store, coord: coord}
	ctx := context.Background()
	failedAudits := func(id string) []map[string]any {
		var out []map[string]any
		for _, row := range sessionAuditRows(t, pool) {
			if row.Action == "session.failed" && row.Target == id {
				out = append(out, row.Details)
			}
		}
		return out
	}

	// Nobody ever connected: one `failed`, no `stopping` before it.
	never := runningSession(t, store, s)
	text, code := "idle: transport never established", "client_never_connected"
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: never.ID, State: "failed",
		Error: &text, ReasonCode: &code, EndReason: strptr(EndReasonIdleTimeout)})
	got, err := store.Get(ctx, never.ID)
	must(t, err)
	if got.State != StateFailed || deref(got.ErrorMessage) != text || deref(got.FailureCode) != code {
		t.Fatalf("row = %s, error %q, failure_code %q; want failed with the text and the code",
			got.State, deref(got.ErrorMessage), deref(got.FailureCode))
	}
	if er := served(t, h, never.ID).EndReason; deref(er) != EndReasonIdleTimeout {
		t.Errorf("end_reason = %q, want idle_timeout", deref(er))
	}
	// Play history counts started sessions that did not end failed (crud/playhistory.go).
	if got.StartedAt == nil {
		t.Error("the session ran, so only its failed state keeps it out of play history")
	}
	rows := failedAudits(never.ID)
	if len(rows) != 1 || rows[0]["reason_source"] != "agent" || rows[0]["failure_code"] != code {
		t.Errorf("session.failed audit rows = %v, want one from the agent with the code", rows)
	}

	// It streamed and went idle, and every agent before 0.6.9: `stopping` first.
	idle := runningSession(t, store, s)
	lost := "idle: transport lost"
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: idle.ID, State: "stopping",
		Detail: "tearing down", EndReason: strptr(EndReasonIdleTimeout)})
	coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: idle.ID, State: "failed", Error: &lost})
	got, err = store.Get(ctx, idle.ID)
	must(t, err)
	if got.State != StateStopped || got.ErrorMessage != nil || got.FailureCode != nil {
		t.Fatalf("row = %s, error %q, failure_code %q; want stopped with neither",
			got.State, deref(got.ErrorMessage), deref(got.FailureCode))
	}
	if er := served(t, h, idle.ID).EndReason; deref(er) != EndReasonIdleTimeout {
		t.Errorf("end_reason = %q, want idle_timeout", deref(er))
	}
	if rows := failedAudits(idle.ID); len(rows) != 0 {
		t.Errorf("a streamed session's idle end was audited as a failure: %v", rows)
	}
}

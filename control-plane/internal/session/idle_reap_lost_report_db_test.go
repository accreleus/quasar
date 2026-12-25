package session

import (
	"context"
	"testing"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/audit"
)

// What the row records when a never-connected reap's reports are lost or late (#1863), in
// the order the agent sends after `registered` (node-agent/src/agent.rs): capacity, then
// reports it could not send or recovered from its cleanup ledger, then queued ones, then
// the first heartbeat.
func TestLostNeverConnectedReport(t *testing.T) {
	const (
		lostText      = "agent no longer running this session"
		restartedText = "the node agent restarted while this session was running"
	)
	type step = func(*testing.T, *reapServer, string)
	ctx := context.Background()

	reconnect := func(_ *testing.T, r *reapServer, _ string) {
		r.coord.HostDisconnected(ctx, r.s.hostID)
		r.coord.AgentReconnected(ctx, r.s.hostID)
	}
	// A new process has no memory of the session, and saw no disconnect.
	restartControlPlane := func(t *testing.T, r *reapServer, _ string) {
		r.coord = newTestCoordinator(t, r.store, newFakeDispatcher(true), testLogger(),
			WithAuditor(audit.NewStore(r.pool)))
		r.coord.AgentReconnected(ctx, r.s.hostID)
	}
	stopping := func(_ *testing.T, r *reapServer, id string) { r.reapStopping(id) }
	failed := func(_ *testing.T, r *reapServer, id string) { r.reapFailed(id) }
	recovered := func(_ *testing.T, r *reapServer, id string) {
		text := restartedText
		r.coord.AgentState(ctx, r.s.hostID, agentws.SessionStateMsg{SessionID: id, State: "failed",
			Error: &text, EndReason: strptr(EndReasonAgentRestarted), HomeCleanupQualified: true})
	}
	// The agent's answer to a repeated stop for a session it has retired: no text, no code.
	retired := func(_ *testing.T, r *reapServer, id string) {
		r.coord.AgentState(ctx, r.s.hostID, agentws.SessionStateMsg{SessionID: id, State: "failed",
			HomeCleanupQualified: true})
	}
	listed := func(_ *testing.T, r *reapServer, id string) { r.coord.AgentHeartbeat(ctx, r.s.hostID, []string{id}) }
	omitted := func(_ *testing.T, r *reapServer, _ string) { r.coord.AgentHeartbeat(ctx, r.s.hostID, []string{}) }

	type outcome struct {
		state                      State
		endReason, code, errorText string
		failedBy                   string // reason_source of the one session.failed audit row
	}
	neverConnected := outcome{StateFailed, EndReasonIdleTimeout, reapCode, reapText, "agent"}
	lost := outcome{StateFailed, EndReasonSessionLost, "", lostText, "control_plane"}
	restarted := outcome{StateFailed, EndReasonAgentRestarted, "", restartedText, "agent"}
	idleEnd := outcome{StateStopped, EndReasonIdleTimeout, "", "", ""}

	for _, tc := range []struct {
		name  string
		steps []step
		want  outcome
	}{
		{"the unsent failed is sent after a reconnect",
			[]step{reconnect, failed, omitted}, neverConnected},
		{"both reports wait out a control-plane restart",
			[]step{restartControlPlane, stopping, failed, omitted}, neverConnected},
		{"no report arrives before a reconnect",
			[]step{reconnect, omitted, retired}, lost},
		{"no report arrives before a control-plane restart",
			[]step{restartControlPlane, omitted, retired}, lost},
		{"the agent restarts with a cleanup ledger",
			[]step{reconnect, recovered, omitted}, restarted},
		{"stopping stored, then the agent restarts with a cleanup ledger",
			[]step{stopping, reconnect, recovered, omitted}, idleEnd},
		{"stopping stored, then the control plane restarts",
			[]step{stopping, restartControlPlane, failed, omitted}, idleEnd},
		{"stopping stored, failed lost on a live connection",
			[]step{stopping, listed, omitted, retired}, idleEnd},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := newReapServer(t, "reaplost@test.local", "reaplost")
			id := r.running(t, r.s.appID, false).ID
			for _, do := range tc.steps {
				do(t, &r, id)
			}

			row, err := r.store.Get(ctx, id)
			must(t, err)
			got := outcome{state: row.State, endReason: deref(served(t, r.h, id).EndReason),
				code: deref(row.FailureCode), errorText: deref(row.ErrorMessage)}
			for _, a := range sessionAuditRows(t, r.pool) {
				if a.Action == "session.failed" && a.Target == id {
					source, _ := a.Details["reason_source"].(string)
					got.failedBy += source
				}
			}
			if got != tc.want {
				t.Errorf("recorded %+v, want %+v", got, tc.want)
			}
		})
	}
}

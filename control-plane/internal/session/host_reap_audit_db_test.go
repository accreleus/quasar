// host_reap_audit_db_test.go — #1723: every reap path ends a reaped session the
// same way (session.failed row + afterTerminal), through endReaped.
package session

import (
	"context"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/audit"
)

func TestHostReapPathsEndSessionsLikeTheSweep(t *testing.T) {
	t.Parallel()
	for name, reap := range map[string]func(*Coordinator, context.Context, string){
		"disconnect": (*Coordinator).HostDisconnected,
		"reconnect":  (*Coordinator).AgentReconnected,
	} {
		t.Run(name, func(t *testing.T) {
			pool := testDB(t)
			store := NewStore(pool)
			s := seed(t, pool, 4)
			disp := newFakeDispatcher(true)
			coord := newTestCoordinator(t, store, disp, testLogger(), WithAuditor(audit.NewStore(pool)))
			ctx := context.Background()

			held, err := coord.Launch(ctx, s.userID, s.appID, StreamOverride{})
			must(t, err)
			waitFor(t, func() bool { return len(disp.types()) == 2 })
			coord.AgentState(ctx, s.hostID, agentws.SessionStateMsg{SessionID: held.Session.ID, State: "running"})
			inflight, err := coord.Launch(ctx, s.userID, s.appID, StreamOverride{})
			must(t, err)
			clearSessionActivity(t, pool)

			// Seed in-memory state for both: only the reaped one may lose it.
			for _, id := range []string{held.Session.ID, inflight.Session.ID} {
				coord.health.mu.Lock()
				coord.health.healthRuns[id] = belowFloorRun{since: time.Now()}
				coord.health.mu.Unlock()
			}

			reap(coord, ctx, s.hostID)

			rows := sessionAuditRows(t, pool)
			if len(rows) != 1 || rows[0].Action != "session.failed" || rows[0].Target != inflight.Session.ID {
				t.Fatalf("recorded %+v, want one session.failed for the in-flight session %s", rows, inflight.Session.ID)
			}
			if inHR, _ := healthMapsContain(coord, inflight.Session.ID); inHR {
				t.Error("reaped session kept its in-memory health state")
			}
			if inHR, _ := healthMapsContain(coord, held.Session.ID); !inHR {
				t.Error("spared running session lost its in-memory health state")
			}
		})
	}
}

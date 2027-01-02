package agentws

import (
	"context"
	"io"
	"log/slog"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

type lifecycleRecorder struct {
	noopEvents
	got   chan SessionLifecycleMsg
	state chan SessionStateMsg
}

func (r *lifecycleRecorder) AgentLifecycle(_ context.Context, _ string, m SessionLifecycleMsg) {
	r.got <- m
}
func (r *lifecycleRecorder) AgentState(_ context.Context, _ string, m SessionStateMsg) { r.state <- m }

// session_lifecycle_v1 is echoed in registered, and only a connection that
// advertised it has its session_lifecycle snapshots and swap_id stamps read (#1760).
func TestSessionLifecycleCapability(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	rec := &lifecycleRecorder{got: make(chan SessionLifecycleMsg, 4), state: make(chan SessionStateMsg, 4)}
	h := NewHandler(pool, log, NewRegistry(log), rec, nil, nil, nil)
	t.Cleanup(h.Close)
	srv := httptest.NewServer(h)
	t.Cleanup(srv.Close)
	url := "ws" + strings.TrimPrefix(srv.URL, "http")

	secret := ""
	for _, tc := range []struct{ v1, reap bool }{{false, true}, {true, false}, {true, true}} {
		v1 := tc.v1
		conn, _, err := websocket.DefaultDialer.Dial(url, nil)
		if err != nil {
			t.Fatal(err)
		}
		auth := map[string]string{"enrollment_token": testEnrollmentToken}
		if secret != "" {
			auth = map[string]string{"node_secret": secret}
		}
		must := func(err error) {
			t.Helper()
			if err != nil {
				t.Fatal(err)
			}
		}
		must(conn.WriteJSON(map[string]any{"type": "register", "node_name": "lifecycle-host", "agent_version": "dev",
			"auth": auth, "session_lifecycle_v1": v1, "idle_reap_stopping_v1": tc.reap}))
		_ = conn.SetReadDeadline(time.Now().Add(5 * time.Second))
		var reg RegisteredMsg
		if err := conn.ReadJSON(&reg); err != nil || reg.HostID == "" {
			t.Fatalf("register: %v %+v", err, reg)
		}
		if reg.NodeSecret != "" {
			secret = reg.NodeSecret
		}
		if reg.SessionLifecycleV1 != v1 {
			t.Fatalf("v1=%v: registered echoed %v", v1, reg.SessionLifecycleV1)
		}
		if want := tc.v1 && tc.reap; reg.IdleReapStoppingV1 != want {
			t.Fatalf("advertised %+v: idle_reap_stopping_v1 echoed %v, want %v", tc, reg.IdleReapStoppingV1, want)
		}
		must(conn.WriteJSON(map[string]any{"type": "capacity", "gpus": []any{}}))
		const sid = "11111111-1111-4111-8111-111111111111"
		must(conn.WriteJSON(map[string]any{"type": "session_lifecycle", "session_id": sid, "revealed": true}))
		must(conn.WriteJSON(map[string]any{"type": "session_state", "session_id": sid, "state": "running",
			"detail": "swap complete", "swap_id": sid}))
		select {
		case m := <-rec.state:
			if m.LifecycleV1 != v1 || (m.SwapID != nil) != v1 {
				t.Fatalf("v1=%v: session_state LifecycleV1=%v swap_id=%v", v1, m.LifecycleV1, m.SwapID)
			}
		case <-time.After(5 * time.Second):
			t.Fatal("session_state not delivered")
		}
		select {
		case m := <-rec.got:
			if !v1 || m.SessionID != sid || !m.Revealed {
				t.Fatalf("v1=%v: snapshot %+v", v1, m)
			}
		default:
			if v1 {
				t.Fatal("snapshot from a v1 agent not delivered")
			}
		}
		_ = conn.Close()
		for deadline := time.Now().Add(5 * time.Second); h.registry.IsConnected(reg.HostID); {
			if time.Now().After(deadline) {
				t.Fatal("closed connection still registered")
			}
			time.Sleep(10 * time.Millisecond)
		}
	}
}

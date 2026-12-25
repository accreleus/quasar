package agentws

import (
	"context"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

type mediaClientRecorder struct {
	noopEvents
	got   chan MediaClientMsg
	state chan SessionStateMsg
}

func (r *mediaClientRecorder) AgentMediaClient(_ context.Context, _ string, m MediaClientMsg) {
	r.got <- m
}
func (r *mediaClientRecorder) AgentState(_ context.Context, _ string, m SessionStateMsg) {
	r.state <- m
}

// Amendment 121: media_client_v1 is echoed in registered, and a media_client is read only on
// a connection that advertised it, for a session placed on that host.
func TestMediaClientCapabilityAndOwner(t *testing.T) {
	rec := &mediaClientRecorder{got: make(chan MediaClientMsg, 8), state: make(chan SessionStateMsg, 8)}
	f := newSignalingFixture(t, rec)
	register := func(node string, v1 bool) (*websocket.Conn, string) {
		t.Helper()
		ws, _, err := websocket.DefaultDialer.Dial(f.url, nil)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = ws.Close() })
		a := typedAgent{ws: ws}
		a.send(t, map[string]any{"type": "register", "node_name": node, "agent_version": "test",
			"auth": map[string]string{"enrollment_token": testEnrollmentToken}, "media_client_v1": v1})
		reg := a.readUntil(t, "registered")
		if echoed, _ := reg["media_client_v1"].(bool); echoed != v1 {
			t.Fatalf("%s: registered echoed media_client_v1=%v, want %v", node, echoed, v1)
		}
		a.send(t, map[string]any{"type": "capacity", "host": map[string]any{"cpu_cores": 8, "mem_mb": 32000}, "gpus": []any{}})
		hostID, _ := reg["host_id"].(string)
		return ws, hostID
	}
	report := func(ws *websocket.Conn, sessionID, hash string) {
		t.Helper()
		if err := ws.WriteJSON(map[string]any{"type": "media_client", "session_id": sessionID,
			"transport": "webtransport", "state": "attached", "token_hash": hash}); err != nil {
			t.Fatal(err)
		}
	}
	wsOld, hostOld := register("media-client-old", false)
	wsNew, hostNew := register("media-client-new", true)
	sessOld, sessNew := f.seedSession(t, hostOld), f.seedSession(t, hostNew)

	// No capability: dropped. The session_state behind it on the same read loop is the marker.
	report(wsOld, sessOld, "unnegotiated")
	if err := wsOld.WriteJSON(map[string]any{"type": "session_state", "session_id": sessOld, "state": "starting"}); err != nil {
		t.Fatal(err)
	}
	select {
	case <-rec.state:
	case <-time.After(5 * time.Second):
		t.Fatal("session_state not delivered")
	}
	select {
	case m := <-rec.got:
		t.Fatalf("a connection without media_client_v1 had its report read: %+v", m)
	default:
	}

	// Another host's session: dropped. The host's own, sent after it, is the first one read.
	report(wsNew, sessOld, "forged")
	report(wsNew, sessNew, "own")
	select {
	case m := <-rec.got:
		if m.SessionID != sessNew || m.TokenHash != "own" || m.State != "attached" || m.Transport != "webtransport" {
			t.Fatalf("read %+v, want the host's own session report", m)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("the host's own media_client was not read")
	}
}

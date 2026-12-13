// A raised QUASAR_AGENT_REGISTER_TIMEOUT_S (#674) must reach the agent handler through
// config.Load and NewServices, and a register that arrives after the register DB budget
// (agentws handshakeTimeout, 15 s) but inside the raised window must still register.
//
// TEST_DATABASE_URL-gated like every other DB test in this package.
package main

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

func TestARaisedRegisterWindowOutlastsTheRegisterDBBudget(t *testing.T) {
	t.Setenv("QUASAR_AGENT_REGISTER_TIMEOUT_S", "20")
	t.Setenv("QUASAR_JOBS", "0")
	pool := jobsTestDB(t)
	cfg := jobsTestConfig(t)
	if cfg.AgentRegisterTimeout != 20*time.Second {
		t.Fatalf("config.Load: window %s, want 20s", cfg.AgentRegisterTimeout)
	}

	const token = "register-window-token"
	sum := sha256.Sum256([]byte(token))
	ctx := context.Background()
	if _, err := pool.Exec(ctx, `INSERT INTO host_enrollments (token_hash, created_by, node_name, max_uses, expires_at, note)
		VALUES ($1, NULL, NULL, 10, NULL, 'register window test')
		ON CONFLICT (token_hash) DO UPDATE SET used_count = 0, revoked_at = NULL, expires_at = NULL`,
		hex.EncodeToString(sum[:])); err != nil {
		t.Fatalf("seed enrollment token: %v", err)
	}
	if _, err := pool.Exec(ctx, `INSERT INTO rh05_control_boot(id,incarnation,started_at)
		VALUES(true,gen_random_uuid(),now()) ON CONFLICT(id) DO NOTHING`); err != nil {
		t.Fatalf("seed the rh05 boot row: %v", err)
	}

	svc, err := NewServices(cfg, pool, discardSlogLogger(), nil)
	if err != nil {
		t.Fatalf("NewServices: %v", err)
	}
	mux := http.NewServeMux()
	svc.RegisterRoutes(mux)
	// httptest.Server.Close does not join hijacked WebSocket handlers, so track the
	// /agent/ws handler ourselves: teardown closes the socket, waits for the handler's
	// disconnect cleanup (DB work), and only then stops the handler and services.
	var handlers sync.WaitGroup
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		handlers.Add(1)
		defer handlers.Done()
		mux.ServeHTTP(w, r)
	}))

	conn, _, err := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(srv.URL, "http")+"/agent/ws", nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer func() {
		_ = conn.Close()
		done := make(chan struct{})
		go func() { handlers.Wait(); close(done) }()
		select {
		case <-done:
		case <-time.After(30 * time.Second):
			t.Errorf("the /agent/ws handler did not return after the client closed")
		}
		svc.agentHandler.Close()
		svc.Stop()
		srv.Close()
	}()
	time.Sleep(16 * time.Second) // past the 15 s DB budget, inside the 20 s window
	if err := conn.WriteJSON(map[string]any{
		"type": "register", "node_name": "register-window-host", "agent_version": "dev",
		"auth": map[string]string{"enrollment_token": token},
	}); err != nil {
		t.Fatalf("write register: %v", err)
	}
	_ = conn.SetReadDeadline(time.Now().Add(10 * time.Second))
	var reply struct {
		Type   string `json:"type"`
		HostID string `json:"host_id"`
	}
	if err := conn.ReadJSON(&reply); err != nil || reply.Type != "registered" || reply.HostID == "" {
		t.Fatalf("late register: %v %+v, want registered", err, reply)
	}
}

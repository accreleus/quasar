// NewServices hands the signaling handler the coordinator that serves `attachment`
// (amendment 121): without that one line every session read says nobody is attached.
//
// TEST_DATABASE_URL-gated like every other DB test in this package.
package main

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"

	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/session"
)

func TestNewServicesWiresTheSignalingAttachment(t *testing.T) {
	t.Setenv("QUASAR_JOBS", "0")
	pool := jobsTestDB(t)
	svc, err := NewServices(jobsTestConfig(t), pool, discardSlogLogger(), nil)
	if err != nil {
		t.Fatalf("NewServices: %v", err)
	}
	defer svc.Stop()
	ctx := context.Background()
	user, err := svc.authSvc.MintEphemeral(ctx, auth.RoleUser, time.Minute)
	if err != nil {
		t.Fatalf("mint user: %v", err)
	}
	hostID := seedHomeFixtures(t, pool, user.User.ID)
	var sessionID string
	if err := pool.QueryRow(ctx, `
		INSERT INTO sessions (user_id, app_id, host_id, state, width, height, fps, bitrate_kbps)
		SELECT user_id, app_id, host_id, 'assigned', 1280, 720, 30, 2000 FROM user_homes WHERE host_id = $1::uuid
		RETURNING id::text`, hostID).Scan(&sessionID); err != nil {
		t.Fatalf("seed session: %v", err)
	}
	tok, err := session.NewStore(pool).MintSignalingToken(ctx, sessionID, "")
	if err != nil {
		t.Fatalf("mint signaling token: %v", err)
	}
	mux := http.NewServeMux()
	svc.RegisterRoutes(mux)
	srv := httptest.NewServer(mux)
	defer srv.Close()
	reads := func(want string) {
		t.Helper()
		deadline := time.Now().Add(5 * time.Second)
		for {
			req := httptest.NewRequest(http.MethodGet, "/v1/sessions/"+sessionID, nil)
			req.Header.Set("Authorization", "Bearer "+user.Plaintext)
			rec := httptest.NewRecorder()
			mux.ServeHTTP(rec, req)
			if rec.Code != http.StatusOK {
				t.Fatalf("read: %d %s", rec.Code, rec.Body)
			}
			if strings.Contains(rec.Body.String(), `"attachment":{"attached":`+want) {
				return
			}
			if time.Now().After(deadline) {
				t.Fatalf("attached never read %s: %s", want, rec.Body)
			}
			time.Sleep(20 * time.Millisecond)
		}
	}

	reads("false")
	conn, _, err := websocket.DefaultDialer.Dial(
		"ws"+strings.TrimPrefix(srv.URL, "http")+"/v1/signal?token="+tok.Plaintext, nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	reads("true")
	_ = conn.Close()
	reads("false")
}

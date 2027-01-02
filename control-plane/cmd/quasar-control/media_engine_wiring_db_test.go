// media_engine_wiring_db_test.go: the media engine floor reaches the launch
// only through two lines in NewServices (WithMediaEngineFloor and
// WithMediaEngineGate). Deleting either fails open with every unit test green,
// so this drives the real wiring. TEST_DATABASE_URL-gated; `make test-db` runs it.
package main

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/auth"
)

func TestNewServicesWiresTheMediaEngineFloorOnTheLaunchOnly(t *testing.T) {
	t.Setenv("QUASAR_JOBS", "0")
	pool := jobsTestDB(t)
	cfg := jobsTestConfig(t)
	cfg.MinClientVersion = "1.0.0"
	cfg.MinGStreamerVersion = "1.28.8"

	svc, err := NewServices(cfg, pool, discardSlogLogger(), nil)
	if err != nil {
		t.Fatalf("NewServices: %v", err)
	}
	defer svc.Stop()

	tok, err := svc.authSvc.MintEphemeral(context.Background(), auth.RoleUser, time.Minute)
	if err != nil {
		t.Fatalf("mint identity: %v", err)
	}
	mux := http.NewServeMux()
	svc.sessionHandler.Register(mux, svc.authHandler.RequireAuth, svc.authHandler.RequireAdmin)

	const launch = "/v1/sessions"
	// No such session: a mint that passes every gate answers 404.
	const mint = "/v1/sessions/00000000-0000-0000-0000-000000000000/signaling-token"
	for _, tc := range []struct {
		name, path, token, clientVersion string
		status                           int
		code                             string
	}{
		{"no token", launch, "", "1.0.0", http.StatusUnauthorized, "unauthorized"},
		{"client below its floor", launch, tok.Plaintext, "0.9.0", http.StatusUpgradeRequired, "client_too_old"},
		{"native client that states no engine", launch, tok.Plaintext, "1.0.0", http.StatusUpgradeRequired, "media_engine_too_old"},
		{"the same client minting a token", mint, tok.Plaintext, "1.0.0", http.StatusNotFound, "not_found"},
	} {
		req := httptest.NewRequest(http.MethodPost, tc.path, strings.NewReader(`{}`))
		if tc.token != "" {
			req.Header.Set("Authorization", "Bearer "+tc.token)
		}
		req.Header.Set("X-Quasar-Client-Version", tc.clientVersion)
		rec := httptest.NewRecorder()
		mux.ServeHTTP(rec, req)
		if rec.Code != tc.status || !strings.Contains(rec.Body.String(), `"`+tc.code+`"`) {
			t.Errorf("%s: got %d %s, want %d %s", tc.name, rec.Code, rec.Body, tc.status, tc.code)
		}
	}
}

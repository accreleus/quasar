package main

import (
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

// A document is served to anyone, so its policy must not name a host's media origin
// (#1149), and must name the signaling origin a launch hands out. Drives the real wiring,
// with hosts that have a media origin.
func TestDocumentPolicyNamesNoHost(t *testing.T) {
	t.Setenv("QUASAR_JOBS", "0")
	pool := jobsTestDB(t)
	cfg := jobsTestConfig(t)
	cfg.WebRoot, cfg.PlayDocument = t.TempDir(), true
	cfg.PublicBaseURL = "https://play.example.com:9443"
	for _, name := range []string{"index.html", "play.html"} {
		if err := os.WriteFile(filepath.Join(cfg.WebRoot, name), []byte("<!doctype html>"), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := pool.Exec(t.Context(), `
		INSERT INTO hosts (node_name, status, capacity_detection, transports, wt_port, wt_addresses, wt_certificates, wt_public_url)
		VALUES ('wt-direct', 'online', 'ok', '["webrtc","webtransport"]', 4433, '["192.0.2.10"]', '[]', NULL),
		       ('wt-public', 'online', 'ok', '["webrtc","webtransport"]', 4433, '["192.0.2.11"]', '[]', 'https://stream.example.com/wt')`); err != nil {
		t.Fatalf("seed hosts: %v", err)
	}
	svc, err := NewServices(cfg, pool, discardSlogLogger(), nil)
	if err != nil {
		t.Fatalf("NewServices: %v", err)
	}
	defer svc.Stop()
	mux := http.NewServeMux()
	svc.RegisterRoutes(mux)
	handler := httpx.SecurityHeaders(mux)

	for _, path := range []string{"/", "/app/session/abc", "/no/such/page", "/play"} {
		req := httptest.NewRequest(http.MethodGet, path, nil)
		req.Host = "cp.internal:8080" // a proxy that rewrites Host
		req.Header.Set("X-Forwarded-Proto", "https")
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, req)
		_, got, _ := strings.Cut(rec.Header().Get("Content-Security-Policy"), "connect-src ")
		if want := "'self' wss://play.example.com:9443 https:"; rec.Code != http.StatusOK || got != want {
			t.Errorf("%s: %d connect-src %q, want 200 %q", path, rec.Code, got, want)
		}
	}
}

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

// QUASAR_COMPRESSION=false must wire through RegisterRoutes to SPAHandler so
// precompressed .br/.gz siblings are disabled alongside live gzip middleware.
func TestCompressionConfigDisablesPrecompressedSPA(t *testing.T) {
	t.Setenv("QUASAR_JOBS", "0")
	pool := jobsTestDB(t)
	cfg := jobsTestConfig(t)
	cfg.WebRoot, cfg.PlayDocument, cfg.Compression = t.TempDir(), true, false

	mustWrite := func(rel, body string) {
		p := filepath.Join(cfg.WebRoot, rel)
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	mustWrite("index.html", "<!doctype html>")
	mustWrite("play.html", "<!doctype html>")
	mustWrite("assets/app-123.js", "console.log('raw')")
	mustWrite("assets/app-123.js.br", "fake-br")
	mustWrite("assets/app-123.js.gz", "fake-gz")
	mustWrite("play/assets/app.wasm", "raw-wasm")
	mustWrite("play/assets/app.wasm.br", "fake-wasm-br")

	svc, err := NewServices(cfg, pool, discardSlogLogger(), nil)
	if err != nil {
		t.Fatalf("NewServices: %v", err)
	}
	defer svc.Stop()
	mux := http.NewServeMux()
	svc.RegisterRoutes(mux)

	for _, tc := range []struct{ path, want string }{
		{"/assets/app-123.js", "console.log('raw')"},
		{"/play/assets/app.wasm", "raw-wasm"},
	} {
		req := httptest.NewRequest(http.MethodGet, tc.path, nil)
		req.Header.Set("Accept-Encoding", "br, gzip")
		rec := httptest.NewRecorder()
		mux.ServeHTTP(rec, req)
		if rec.Code != http.StatusOK || rec.Body.String() != tc.want {
			t.Errorf("%s: got %d %q, want 200 %q", tc.path, rec.Code, rec.Body.String(), tc.want)
		}
		if enc := rec.Header().Get("Content-Encoding"); enc != "" {
			t.Errorf("%s: Content-Encoding = %q, want empty", tc.path, enc)
		}
		if vary := rec.Header().Get("Vary"); vary != "" {
			t.Errorf("%s: Vary = %q, want empty", tc.path, vary)
		}
	}
}

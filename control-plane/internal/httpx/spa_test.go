package httpx_test

import (
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"testing"

	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

// buildWebRoot creates a minimal fake web/dist tree for testing:
//
//	index.html
//	assets/main-abc123.js
func buildWebRoot(t *testing.T) string {
	t.Helper()
	root := t.TempDir()
	must(t, os.WriteFile(filepath.Join(root, "index.html"), []byte("<!doctype html><html/>"), 0o644))
	must(t, os.MkdirAll(filepath.Join(root, "assets"), 0o755))
	must(t, os.WriteFile(filepath.Join(root, "assets", "main-abc123.js"), []byte("console.log(1)"), 0o644))
	must(t, os.WriteFile(filepath.Join(root, "favicon.ico"), []byte("ico"), 0o644))
	// #435: the installable-web-app files. They live at the web root (vite
	// copies public/* there), NOT under /assets/ — so they are content-addressed
	// by nothing and must not pick up the immutable cache header.
	must(t, os.WriteFile(filepath.Join(root, "manifest.webmanifest"), []byte(`{"name":"Quasar"}`), 0o644))
	must(t, os.MkdirAll(filepath.Join(root, "icons"), 0o755))
	must(t, os.WriteFile(filepath.Join(root, "icons", "icon-192.png"), []byte("\x89PNG"), 0o644))
	// #100: the second-host installer, copied to the web root by the SPA build.
	must(t, os.WriteFile(filepath.Join(root, "enroll-host.sh"), []byte("#!/bin/sh\necho enroll\n"), 0o644))
	return root
}

// The installer must come back as itself: index.html here would be piped into
// `sh` on the new host.
func TestSPAHandler_EnrollHostScriptServedVerbatim(t *testing.T) {
	h := httpx.SPAHandler(buildWebRoot(t), true, true, testConnectSrc)
	rr := do(t, h, "/enroll-host.sh")
	if rr.Code != http.StatusOK {
		t.Fatalf("want 200, got %d", rr.Code)
	}
	if got := rr.Body.String(); got != "#!/bin/sh\necho enroll\n" {
		t.Fatalf("body = %q, want the script itself", got)
	}
	if cc := rr.Header().Get("Cache-Control"); cc == "public, max-age=31536000, immutable" {
		t.Fatalf("a root file is not content-addressed; must not be immutable")
	}
}

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

func do(t *testing.T, h http.Handler, path string) *httptest.ResponseRecorder {
	t.Helper()
	req := httptest.NewRequest(http.MethodGet, path, nil)
	rr := httptest.NewRecorder()
	h.ServeHTTP(rr, req)
	return rr
}

func TestSPAHandler_AssetHit(t *testing.T) {
	h := httpx.SPAHandler(buildWebRoot(t), true, true, testConnectSrc)
	rr := do(t, h, "/assets/main-abc123.js")
	if rr.Code != http.StatusOK {
		t.Fatalf("want 200, got %d", rr.Code)
	}
	cc := rr.Header().Get("Cache-Control")
	if cc != "public, max-age=31536000, immutable" {
		t.Fatalf("want immutable cache header, got %q", cc)
	}
}

func TestSPAHandler_AssetMiss(t *testing.T) {
	h := httpx.SPAHandler(buildWebRoot(t), true, true, testConnectSrc)
	rr := do(t, h, "/assets/nonexistent-xyz.js")
	if rr.Code != http.StatusNotFound {
		t.Fatalf("want 404, got %d", rr.Code)
	}
	// Response body must NOT be the SPA index.html (the MIME-block trap)
	body := rr.Body.String()
	if body == "<!doctype html><html/>" {
		t.Fatal("asset miss returned SPA HTML — MIME-block trap active")
	}
}

func TestSPAHandler_IndexRoot(t *testing.T) {
	h := httpx.SPAHandler(buildWebRoot(t), true, true, testConnectSrc)
	rr := do(t, h, "/")
	if rr.Code != http.StatusOK {
		t.Fatalf("want 200, got %d", rr.Code)
	}
	cc := rr.Header().Get("Cache-Control")
	if cc != "no-cache" {
		t.Fatalf("want no-cache on /, got %q", cc)
	}
}

func TestSPAHandler_SPARouteApp(t *testing.T) {
	h := httpx.SPAHandler(buildWebRoot(t), true, true, testConnectSrc)
	rr := do(t, h, "/app/games")
	if rr.Code != http.StatusOK {
		t.Fatalf("want 200 for SPA route /app/games, got %d", rr.Code)
	}
	cc := rr.Header().Get("Cache-Control")
	if cc != "no-cache" {
		t.Fatalf("want no-cache on SPA route, got %q", cc)
	}
}

func TestSPAHandler_SPARouteAdmin(t *testing.T) {
	h := httpx.SPAHandler(buildWebRoot(t), true, true, testConnectSrc)
	rr := do(t, h, "/admin/users")
	if rr.Code != http.StatusOK {
		t.Fatalf("want 200 for SPA route /admin/users, got %d", rr.Code)
	}
	cc := rr.Header().Get("Cache-Control")
	if cc != "no-cache" {
		t.Fatalf("want no-cache on admin SPA route, got %q", cc)
	}
}

func TestSPAHandler_UnmatchedAPIPath404(t *testing.T) {
	h := httpx.SPAHandler(buildWebRoot(t), true, true, testConnectSrc)
	// An unregistered /v1/* path (e.g. a method/route the mux never matched)
	// must 404, NOT fall through to the SPA index.html with 200 — otherwise a
	// call to a nonexistent endpoint looks like it succeeded.
	rr := do(t, h, "/v1/admin/sessions/some-id")
	if rr.Code != http.StatusNotFound {
		t.Fatalf("want 404 for unmatched API path, got %d", rr.Code)
	}
	if body := rr.Body.String(); body == "<!doctype html><html/>" {
		t.Fatal("unmatched API path returned SPA HTML — masks the missing route")
	}
}

// #435 serves the manifest and its icons as ordinary static files through the
// existing "real file" branch — no new routing, no new cache policy. The trap
// this guards is the SPA fallback: a path that does not exist on disk returns
// index.html with 200, so a mis-copied manifest would look like it was served
// while actually handing the browser HTML.
func TestSPAHandler_ManifestAndIcons(t *testing.T) {
	h := httpx.SPAHandler(buildWebRoot(t), true, true, testConnectSrc)
	for _, tc := range []struct{ path, want string }{
		{"/manifest.webmanifest", `{"name":"Quasar"}`},
		{"/icons/icon-192.png", "\x89PNG"},
	} {
		rr := do(t, h, tc.path)
		if rr.Code != http.StatusOK {
			t.Fatalf("%s: want 200, got %d", tc.path, rr.Code)
		}
		if body := rr.Body.String(); body != tc.want {
			t.Fatalf("%s: served %q, not the file on disk (SPA fallback?)", tc.path, body)
		}
		if cc := rr.Header().Get("Cache-Control"); cc != "" {
			t.Fatalf("%s: want no explicit cache header, got %q", tc.path, cc)
		}
	}
}

func TestSPAHandler_RealStaticFile(t *testing.T) {
	h := httpx.SPAHandler(buildWebRoot(t), true, true, testConnectSrc)
	rr := do(t, h, "/favicon.ico")
	if rr.Code != http.StatusOK {
		t.Fatalf("want 200 for favicon.ico, got %d", rr.Code)
	}
}

func TestSPAHandler_PrecompressedAssetsWithoutPlay(t *testing.T) {
	root := buildWebRoot(t)
	// A body > 1400 B so Compress() would live-gzip it if prepareStatic didn't
	// already set Content-Encoding.
	rawJS := make([]byte, 4096)
	for i := range rawJS {
		rawJS[i] = 'a'
	}
	must(t, os.WriteFile(filepath.Join(root, "assets", "app-xyz.js"), rawJS, 0o644))
	must(t, os.WriteFile(filepath.Join(root, "assets", "app-xyz.js.br"), []byte("precompressed-br"), 0o644))
	must(t, os.WriteFile(filepath.Join(root, "assets", "app-xyz.js.gz"), []byte("precompressed-gz"), 0o644))

	// Behind Compress(), just like the production mux.
	h := httpx.Compress(httpx.SPAHandler(root, true, true, testConnectSrc))

	for _, tc := range []struct {
		name, path, accept, wantEnc, wantBody string
	}{
		{"prefers br over gzip", "/assets/app-xyz.js", "gzip, deflate, br", "br", "precompressed-br"},
		{"serves gz when client lacks br", "/assets/app-xyz.js", "gzip", "gzip", "precompressed-gz"},
		{"serves identity when client accepts none", "/assets/app-xyz.js", "", "", string(rawJS)},
		{"bandwidth probe stays uncompressed", "/assets/app-xyz.js?probe=1", "gzip, br", "", string(rawJS)},
	} {
		t.Run(tc.name, func(t *testing.T) {
			req := httptest.NewRequest(http.MethodGet, tc.path, nil)
			if tc.accept != "" {
				req.Header.Set("Accept-Encoding", tc.accept)
			}
			rr := httptest.NewRecorder()
			h.ServeHTTP(rr, req)
			if rr.Code != http.StatusOK {
				t.Fatalf("status = %d, want 200", rr.Code)
			}
			if got := rr.Header().Get("Content-Encoding"); got != tc.wantEnc {
				t.Errorf("Content-Encoding = %q, want %q", got, tc.wantEnc)
			}
			if got := rr.Body.String(); got != tc.wantBody {
				t.Errorf("body len=%d, want len=%d", len(got), len(tc.wantBody))
			}
			if cc := rr.Header().Get("Cache-Control"); cc != "public, max-age=31536000, immutable" {
				t.Errorf("Cache-Control = %q, want immutable", cc)
			}
		})
	}
}

// QUASAR_COMPRESSION=false must disable prebuilt .br/.gz siblings as well as
// live gzip middleware so operators get strictly uncompressed responses.
func TestSPAHandler_CompressionDisabledServesUncompressed(t *testing.T) {
	root := buildPlayRoot(t)
	h := httpx.SPAHandler(root, true, false, testConnectSrc)

	for _, tc := range []struct {
		name, path, wantBody string
	}{
		{"SPA asset ignores br/gz siblings", "/assets/main-abc123.js", "console.log(1)"},
		{"play asset ignores br/gz siblings", "/play/assets/app.wasm", "wasm-identity"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			req := httptest.NewRequest(http.MethodGet, tc.path, nil)
			req.Header.Set("Accept-Encoding", "br, gzip")
			rr := httptest.NewRecorder()
			h.ServeHTTP(rr, req)
			if rr.Code != http.StatusOK {
				t.Fatalf("status = %d, want 200", rr.Code)
			}
			if got := rr.Header().Get("Content-Encoding"); got != "" {
				t.Errorf("Content-Encoding = %q, want empty", got)
			}
			if got := rr.Header().Get("Vary"); got != "" {
				t.Errorf("Vary = %q, want empty", got)
			}
			if got := rr.Body.String(); got != tc.wantBody {
				t.Errorf("body = %q, want %q", got, tc.wantBody)
			}
		})
	}
}

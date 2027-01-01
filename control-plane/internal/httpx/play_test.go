package httpx_test

import (
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

const (
	appDoc  = "<!doctype html><html/>" // buildWebRoot's index.html
	playDoc = "<!doctype html><title>play</title>"
)

func testConnectSrc(*http.Request) string { return "'self' wss://doc.example" }

func buildPlayRoot(t *testing.T) string {
	t.Helper()
	root := buildWebRoot(t)
	must(t, os.MkdirAll(filepath.Join(root, "play", "assets"), 0o755))
	for name, body := range map[string]string{
		"play.html":                playDoc,
		"play/assets/app.wasm":     "wasm-identity",
		"play/assets/app.wasm.br":  "wasm-br",
		"play/assets/app.wasm.gz":  "wasm-gz",
		"play/assets/worker.js":    "worker",
		"play/index.html":          "nested",
		"assets/main-abc123.js.br": "main-br",
	} {
		must(t, os.WriteFile(filepath.Join(root, name), []byte(body), 0o644))
	}
	return root
}

// served runs the request behind SecurityHeaders, as the server does.
func served(root string, play bool, path string, headers ...string) *httptest.ResponseRecorder {
	req := httptest.NewRequest(http.MethodGet, path, nil)
	for i := 0; i+1 < len(headers); i += 2 {
		req.Header.Set(headers[i], headers[i+1])
	}
	rr := httptest.NewRecorder()
	httpx.SecurityHeaders(httpx.SPAHandler(root, play, true, testConnectSrc)).ServeHTTP(rr, req)
	return rr
}

func assertPlayPolicy(t *testing.T, path string, rr *httptest.ResponseRecorder, want bool) {
	t.Helper()
	csp := rr.Header().Get("Content-Security-Policy")
	got := strings.Contains(csp, "'wasm-unsafe-eval'")
	if got != want || (rr.Header().Get("Cross-Origin-Embedder-Policy") == "require-corp") != want {
		t.Errorf("%s: play policy = %v, want %v (csp %q)", path, got, want, csp)
	}
	if !want {
		return
	}
	for _, d := range []string{"script-src 'self' 'wasm-unsafe-eval';", "worker-src 'self';", "default-src 'self';", "frame-ancestors 'none';"} {
		if !strings.Contains(csp, d) {
			t.Errorf("%s: csp lacks %q: %q", path, d, csp)
		}
	}
	if rr.Header().Get("Cross-Origin-Opener-Policy") != "same-origin" || rr.Header().Get("Cross-Origin-Resource-Policy") != "same-origin" {
		t.Errorf("%s: isolation headers = %v", path, rr.Header())
	}
}

func TestPlayRoutesAndHeaders(t *testing.T) {
	root := buildPlayRoot(t)
	for _, tc := range []struct {
		path, body, cache string
		status            int
		policy            bool
	}{
		{"/play", playDoc, "no-cache", 200, true},
		{"/play/", playDoc, "no-cache", 200, true},
		{"/play/session/abc", playDoc, "no-cache", 200, true},
		{"/play/assets", playDoc, "no-cache", 200, true},
		{"/play.html", playDoc, "no-cache", 200, true},
		{"/play/index.html", "nested", "no-cache", 200, true},
		{"/play/assets/worker.js", "worker", "public, max-age=31536000, immutable", 200, true},
		{"/play/assets/missing.js", "404 page not found\n", "", 404, false},
		// Everything else keeps the app's policy, lookalikes and traversals included.
		{"/", appDoc, "no-cache", 200, false},
		{"/app", appDoc, "no-cache", 200, false},
		{"/playground", appDoc, "no-cache", 200, false},
		{"/play/../app", "invalid URL path\n", "", 400, false},
		{"/assets/main-abc123.js", "console.log(1)", "public, max-age=31536000, immutable", 200, false},
	} {
		rr := served(root, true, tc.path)
		if rr.Code != tc.status || rr.Body.String() != tc.body || rr.Header().Get("Cache-Control") != tc.cache {
			t.Errorf("%s: got %d %q cache=%q, want %d %q cache=%q", tc.path, rr.Code, rr.Body.String(),
				rr.Header().Get("Cache-Control"), tc.status, tc.body, tc.cache)
		}
		assertPlayPolicy(t, tc.path, rr, tc.policy)
	}
}

func TestPlayOff(t *testing.T) {
	root := buildPlayRoot(t)
	for _, path := range []string{"/play", "/play/x", "/play.html", "/play/index.html"} {
		// A validator left from the play document must not 304 the app.
		rr := served(root, false, path, "If-Modified-Since", time.Now().Add(time.Hour).UTC().Format(http.TimeFormat))
		if rr.Code != 200 || rr.Body.String() != appDoc || rr.Header().Get("Last-Modified") != "" {
			t.Errorf("%s: got %d %q", path, rr.Code, rr.Body.String())
		}
		assertPlayPolicy(t, path, rr, false)
	}
	if rr := served(root, false, "/play/assets/worker.js"); rr.Code != 404 {
		t.Errorf("asset while off: got %d", rr.Code)
	}
}

func TestNoPlayDocumentIsUnchanged(t *testing.T) {
	root := buildPlayRoot(t)
	must(t, os.Remove(filepath.Join(root, "play.html")))
	for _, path := range []string{"/play", "/play/x", "/play.html"} {
		rr := served(root, true, path)
		if rr.Code != 200 || rr.Body.String() != appDoc || rr.Header().Get("Last-Modified") == "" {
			t.Errorf("%s: got %d %q", path, rr.Code, rr.Body.String())
		}
		assertPlayPolicy(t, path, rr, false)
	}
}

func TestPrecompressedSiblings(t *testing.T) {
	root := buildPlayRoot(t)
	for _, tc := range []struct{ path, accept, enc, body string }{
		{"/play/assets/app.wasm", "gzip, br", "br", "wasm-br"},
		{"/play/assets/app.wasm", "gzip", "gzip", "wasm-gz"},
		{"/play/assets/app.wasm", "", "", "wasm-identity"},
		{"/play/assets/app.wasm?probe=1", "br", "", "wasm-identity"},
		{"/play/assets/worker.js", "br", "", "worker"},
		{"/assets/main-abc123.js", "br", "br", "main-br"},
	} {
		rr := served(root, true, tc.path, "Accept-Encoding", tc.accept)
		h := rr.Header()
		if rr.Body.String() != tc.body || h.Get("Content-Encoding") != tc.enc || h.Get("Vary") != "Accept-Encoding" {
			t.Errorf("%s %q: got %q enc=%q vary=%q", tc.path, tc.accept, rr.Body.String(), h.Get("Content-Encoding"), h.Get("Vary"))
		}
		if tc.enc != "" && h.Get("Content-Length") != strconv.Itoa(len(tc.body)) {
			t.Errorf("%s: Content-Length %q", tc.path, h.Get("Content-Length"))
		}
		if strings.Contains(tc.path, ".wasm") && h.Get("Content-Type") != "application/wasm" {
			t.Errorf("%s: Content-Type %q", tc.path, h.Get("Content-Type"))
		}
	}
	rr := served(root, true, "/play/assets/app.wasm", "Accept-Encoding", "br", "Range", "bytes=0-1")
	if rr.Code != 200 || rr.Body.String() != "wasm-br" {
		t.Errorf("range on an encoded body: got %d %q", rr.Code, rr.Body.String())
	}
}

// A client that stalls past WriteTimeout still gets the whole file, through the
// server's own wrappers (both with and without play.html). A plain FileServer
// control without prepareStatic is cut, showing the stall is long enough to
// prove the deadline extension works.
func TestSlowLargeAssetDownloadCompletes(t *testing.T) {
	const size = 32 << 20 // well past what the socket buffers can swallow
	download := func(handler http.Handler, h2 bool) (int64, error) {
		h := httpx.RequestLog(httpx.Compress(httpx.SecurityHeaders(handler)), discardLog(), httpx.AccessLogAll, nil)
		srv := httptest.NewUnstartedServer(h)
		srv.Config.WriteTimeout = 200 * time.Millisecond
		// HTTP/2 is what the TLS listener speaks, with a per-stream deadline.
		if srv.EnableHTTP2 = h2; h2 {
			srv.StartTLS()
		} else {
			srv.Start()
		}
		defer srv.Close()
		res, err := srv.Client().Get(srv.URL + "/assets/big.bin")
		if err != nil {
			return 0, err
		}
		defer res.Body.Close()
		if h2 != (res.ProtoMajor == 2) {
			t.Fatalf("protocol %s, h2=%v", res.Proto, h2)
		}
		time.Sleep(600 * time.Millisecond)
		return io.Copy(io.Discard, res.Body)
	}
	for _, h2 := range []bool{false, true} {
		root := buildPlayRoot(t)
		must(t, os.WriteFile(filepath.Join(root, "assets", "big.bin"), make([]byte, size), 0o644))
		if n, err := download(httpx.SPAHandler(root, true, true, testConnectSrc), h2); err != nil || n != size {
			t.Errorf("with play, h2=%v: got %d of %d bytes: %v", h2, n, size, err)
		}
		must(t, os.Remove(filepath.Join(root, "play.html")))
		if n, err := download(httpx.SPAHandler(root, true, true, testConnectSrc), h2); err != nil || n != size {
			t.Errorf("without play, h2=%v: got %d of %d bytes: %v", h2, n, size, err)
		}
		if n, err := download(http.FileServer(http.Dir(root)), h2); err == nil && n == size {
			t.Errorf("control FileServer, h2=%v: control download was not cut: the stall proves nothing", h2)
		}
	}
}

func discardLog() *slog.Logger { return slog.New(slog.NewTextHandler(io.Discard, nil)) }

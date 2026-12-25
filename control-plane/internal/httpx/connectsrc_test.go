package httpx_test

import (
	"crypto/tls"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

func connectSrcOf(t *testing.T, rr *httptest.ResponseRecorder) string {
	t.Helper()
	for _, d := range strings.Split(rr.Header().Get("Content-Security-Policy"), ";") {
		if v, ok := strings.CutPrefix(strings.TrimSpace(d), "connect-src "); ok {
			return v
		}
	}
	t.Fatalf("no connect-src in %q", rr.Header().Get("Content-Security-Policy"))
	return ""
}

func TestConnectSrc(t *testing.T) {
	https := map[string]string{"X-Forwarded-Proto": "https"}
	forwarded := func(host string) map[string]string {
		return map[string]string{"X-Forwarded-Proto": "https", "X-Forwarded-Host": host}
	}
	for _, tc := range []struct {
		name, base, host string
		tls              bool
		headers          map[string]string
		want             string
	}{
		{name: "direct on a non-default port", host: "play.lan:8443", tls: true, want: "'self' wss://play.lan:8443 https:"},
		{name: "plain http", host: "play.lan:8080", want: "'self' ws://play.lan:8080 https:"},
		{name: "direct request ignores PUBLIC_BASE_URL", base: "https://play.example.com", host: "192.0.2.1:8443", tls: true,
			want: "'self' wss://192.0.2.1:8443 https:"},
		{name: "proxy keeps Host", host: "play.example.com", headers: https, want: "'self' wss://play.example.com https:"},
		{name: "proxy rewrites Host, PUBLIC_BASE_URL set", base: "https://play.example.com:9443/quasar/", host: "cp:8080", headers: https,
			want: "'self' wss://play.example.com:9443 https:"},
		{name: "proxy rewrites Host, X-Forwarded-Host", host: "cp:8080", headers: forwarded("Play.example.com, inner:8443"),
			want: "'self' wss://play.example.com https:"},
		{name: "a forwarded host cannot add a directive", host: "cp:8080", headers: forwarded("a.example;script-src *"), want: "'self' https:"},
		{name: "nor a wildcard", host: "cp:8080", headers: forwarded("*"), want: "'self' https:"},
		{name: "nor can Host", host: "a.example;b", tls: true, want: "'self' https:"},
		// 'self' covers signaling on these; CSP has no source for them.
		{name: "IPv6 page", host: "[2001:db8::1]:8443", tls: true, want: "'self' https:"},
		{name: "underscore page", host: "my_host:8443", tls: true, want: "'self' https:"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := httptest.NewRequest(http.MethodGet, "/app", nil)
			r.Host = tc.host
			if tc.tls {
				r.TLS = &tls.ConnectionState{}
			}
			for k, v := range tc.headers {
				r.Header.Set(k, v)
			}
			rr := httptest.NewRecorder()
			httpx.SecurityHeaders(httpx.SPAHandler(buildWebRoot(t), true, httpx.ConnectSrc(tc.base))).ServeHTTP(rr, r)
			if got := connectSrcOf(t, rr); got != tc.want {
				t.Errorf("connect-src = %q, want %q", got, tc.want)
			}
		})
	}
}

// Only documents get the wider policy, and only they vary on what it is made from: hashed
// files are cached for a year, policy included.
func TestConnectSrcPerResponse(t *testing.T) {
	root := buildPlayRoot(t)
	const doc, vary = "'self' wss://doc.example", "X-Forwarded-Host, X-Forwarded-Proto"
	for _, tc := range []struct {
		path string
		play bool
		doc  bool
	}{
		{"/", true, true}, {"/app", true, true}, {"/admin/fleet", true, true},
		{"/play", true, true}, {"/play/session/x", true, true}, {"/play", false, true},
		{"/play/assets/worker.js", true, false}, {"/assets/main-abc123.js", true, false}, {"/v1/nope", true, false},
	} {
		rr := served(root, tc.play, tc.path)
		wantSrc := "'self'"
		if tc.doc {
			wantSrc = doc
		}
		if got := connectSrcOf(t, rr); got != wantSrc {
			t.Errorf("%s (play=%v): connect-src = %q, want %q", tc.path, tc.play, got, wantSrc)
		}
		if got := strings.Join(rr.Header().Values("Vary"), ", "); strings.Contains(got, vary) != tc.doc {
			t.Errorf("%s (play=%v): Vary = %q, want the forwarded headers: %v", tc.path, tc.play, got, tc.doc)
		}
	}
}

package httpx_test

import (
	"context"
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

func fleet(urls ...string) func(context.Context) []string {
	return func(context.Context) []string { return urls }
}

func TestConnectSrc(t *testing.T) {
	direct := "https://192.0.2.10:4433/wt"
	for _, tc := range []struct {
		name, base, host string
		tls              bool
		headers          map[string]string
		media            []string
		want             string
	}{
		{name: "direct on a non-default port", host: "play.lan:8443", tls: true, media: []string{direct},
			want: "'self' wss://play.lan:8443 https://192.0.2.10:4433"},
		{name: "plain http", host: "play.lan:8080", want: "'self' ws://play.lan:8080"},
		{name: "direct request ignores PUBLIC_BASE_URL", base: "https://play.example.com", host: "192.0.2.1:8443", tls: true,
			want: "'self' wss://192.0.2.1:8443"},
		{name: "proxy that rewrites Host, PUBLIC_BASE_URL set", base: "https://play.example.com:9443/quasar/", host: "cp:8080",
			headers: map[string]string{"X-Forwarded-For": "203.0.113.7", "X-Forwarded-Proto": "https"},
			want:    "'self' wss://play.example.com:9443"},
		{name: "proxy that rewrites Host, X-Forwarded-Host", host: "cp:8080",
			headers: map[string]string{"X-Forwarded-Proto": "https", "X-Forwarded-Host": "Play.example.com, inner:8443"},
			want:    "'self' wss://play.example.com"},
		{name: "a forwarded host cannot add a source or a directive", host: "cp:8080",
			headers: map[string]string{"X-Forwarded-Proto": "https", "X-Forwarded-Host": "a.example;script-src *"},
			want:    "'self'"},
		{name: "nor a wildcard", host: "cp:8080",
			headers: map[string]string{"X-Forwarded-Proto": "https", "X-Forwarded-Host": "*"}, want: "'self'"},
		{name: "nor can Host", host: "a.example;b", tls: true, want: "'self'"},
		{name: "IPv6 page: 'self' covers it, CSP has no source for it", host: "[2001:db8::1]:8443", tls: true, want: "'self'"},
		{name: "public URL keeps only its origin, hosts behind one name share it", host: "p.lan", tls: true,
			media: []string{"https://stream.example.com/wt/a", "https://stream.example.com/wt/b", "https://stream.example.com:4434/wt"},
			want:  "'self' wss://p.lan https://stream.example.com https://stream.example.com:4434"},
		{name: "IPv6 endpoint is bound to its port", host: "p.lan", tls: true, media: []string{"https://[2001:db8::10]:4433/wt"},
			want: "'self' wss://p.lan https://*:4433"},
		{name: "a media URL cannot widen the policy", host: "p.lan", tls: true,
			media: []string{"https://*/wt", "https://a;b/wt", "http://a.example/wt", "https:", "", "::"},
			want:  "'self' wss://p.lan"},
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
			httpx.SecurityHeaders(httpx.SPAHandler(buildWebRoot(t), true, httpx.ConnectSrc(tc.base, fleet(tc.media...)))).ServeHTTP(rr, r)
			got := connectSrcOf(t, rr)
			if got != tc.want {
				t.Errorf("connect-src = %q, want %q", got, tc.want)
			}
			for _, s := range strings.Fields(got) {
				if strings.HasSuffix(s, ":") || s == "*" {
					t.Errorf("bare scheme or wildcard %q", s)
				}
			}
		})
	}
}

// A host added, or its public URL changed, after the page loaded is in the next
// document, including one the browser revalidates to a 304.
func TestConnectSrcFollowsTheFleet(t *testing.T) {
	media := []string{"https://192.0.2.10:4433/wt"}
	h := httpx.SecurityHeaders(httpx.SPAHandler(buildWebRoot(t), true,
		httpx.ConnectSrc("", func(context.Context) []string { return media })))
	get := func(since string) *httptest.ResponseRecorder {
		r := httptest.NewRequest(http.MethodGet, "/app", nil)
		r.Host = "p.lan"
		r.Header.Set("If-Modified-Since", since)
		rr := httptest.NewRecorder()
		h.ServeHTTP(rr, r)
		return rr
	}
	first := get("")
	if got := connectSrcOf(t, first); got != "'self' ws://p.lan https://192.0.2.10:4433" {
		t.Fatalf("first load: %q", got)
	}
	media = []string{"https://stream.example.com/wt", "https://192.0.2.11:4433/wt"}
	again := get(first.Header().Get("Last-Modified"))
	if again.Code != http.StatusNotModified {
		t.Fatalf("revalidation: %d, want 304", again.Code)
	}
	if got := connectSrcOf(t, again); got != "'self' ws://p.lan https://stream.example.com https://192.0.2.11:4433" {
		t.Errorf("after the change: %q", got)
	}
}

// Only documents get the wider list: hashed files are cached for a year with their policy.
func TestConnectSrcPerResponse(t *testing.T) {
	root := buildPlayRoot(t)
	const doc = "'self' wss://doc.example"
	for _, tc := range []struct {
		path, want string
		play       bool
	}{
		{"/", doc, true}, {"/app", doc, true}, {"/admin/fleet", doc, true}, {"/play/session/x", doc, true}, {"/play", doc, false},
		{"/play/assets/worker.js", "'self'", true}, {"/assets/main-abc123.js", "'self'", true}, {"/v1/nope", "'self'", true},
	} {
		if got := connectSrcOf(t, served(root, tc.play, tc.path)); got != tc.want {
			t.Errorf("%s (play=%v): connect-src = %q, want %q", tc.path, tc.play, got, tc.want)
		}
	}
}

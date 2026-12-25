package session

import (
	"net/http"
	"testing"
)

type recordingRouter map[string]http.Handler

func (r recordingRouter) Handle(pattern string, h http.Handler) { r[pattern] = h }
func (r recordingRouter) HandleFunc(pattern string, h func(http.ResponseWriter, *http.Request)) {
	r[pattern] = http.HandlerFunc(h)
}

type authWrapped struct{ next http.Handler }

func (authWrapped) ServeHTTP(http.ResponseWriter, *http.Request) {}

type mediaGated struct{}

func (mediaGated) ServeHTTP(http.ResponseWriter, *http.Request) {}

// The media engine gate wraps the launch and no other route, inside the auth
// middleware: gating a mint would let a floor end a running session
// (control-api.md §Media engine).
func TestMediaEngineGateWrapsOnlyTheLaunch(t *testing.T) {
	routes := recordingRouter{}
	requireAuth := func(next http.Handler) http.Handler { return authWrapped{next} }
	// The count covers what the loop below cannot see: closures and admin routes.
	wrapped := 0
	h := (&Handler{}).WithMediaEngineGate(func(http.Handler) http.Handler { wrapped++; return mediaGated{} })
	h.Register(routes, requireAuth, requireAuth)

	var gated []string
	for pattern, handler := range routes {
		if outer, ok := handler.(authWrapped); ok {
			if _, ok := outer.next.(mediaGated); ok {
				gated = append(gated, pattern)
			}
		}
	}
	if wrapped != 1 || len(gated) != 1 || gated[0] != "POST /v1/sessions" {
		t.Fatalf("gated routes = %v, gate used %d times, want only POST /v1/sessions, once", gated, wrapped)
	}
	if len(routes) < 10 {
		t.Fatalf("only %d routes registered: the check above saw too little", len(routes))
	}
}

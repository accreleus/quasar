package session

import (
	"net/http"
	"sort"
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

// The media engine gate wraps exactly the routes that hand out a stream, inside
// the auth middleware (control-api.md §Media engine).
func TestMediaEngineGateWrapsOnlyTheStreamRoutes(t *testing.T) {
	routes := recordingRouter{}
	requireAuth := func(next http.Handler) http.Handler { return authWrapped{next} }
	h := (&Handler{}).WithMediaEngineGate(func(http.Handler) http.Handler { return mediaGated{} })
	h.Register(routes, requireAuth, requireAuth)

	var gated []string
	for pattern, handler := range routes {
		if outer, ok := handler.(authWrapped); ok {
			if _, ok := outer.next.(mediaGated); ok {
				gated = append(gated, pattern)
			}
		}
	}
	sort.Strings(gated)
	want := []string{
		"POST /v1/sessions",
		"POST /v1/sessions/{id}/signaling-token",
		"POST /v1/sessions/{id}/transport-token",
	}
	if len(gated) != len(want) {
		t.Fatalf("gated routes = %v, want %v", gated, want)
	}
	for i := range want {
		if gated[i] != want[i] {
			t.Fatalf("gated routes = %v, want %v", gated, want)
		}
	}
}

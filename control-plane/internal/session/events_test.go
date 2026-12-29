package session

import (
	"net/http"
	"net/http/httptest"
	"os"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

// stuckWriter is a client that stopped reading: a write blocks until its deadline.
type stuckWriter struct {
	deadline time.Time
}

func (s *stuckWriter) Header() http.Header { return http.Header{} }
func (s *stuckWriter) WriteHeader(int)     {}
func (s *stuckWriter) Write(p []byte) (int, error) {
	if s.deadline.IsZero() {
		return len(p), nil // no deadline armed: the test then fails on success
	}
	time.Sleep(time.Until(s.deadline))
	return 0, os.ErrDeadlineExceeded
}
func (s *stuckWriter) Flush() {}
func (s *stuckWriter) SetWriteDeadline(t time.Time) error {
	s.deadline = t
	return nil
}

// A reader slower than the per-write deadline is dropped by that write's error;
// nothing is queued for it.
func TestSSEWriterDropsAStuckReader(t *testing.T) {
	w := &stuckWriter{}
	out := sseWriter{w: w, rc: http.NewResponseController(w), deadline: 50 * time.Millisecond}
	start := time.Now()
	if err := out.write("data: x\n\n"); err == nil {
		t.Fatal("write to a stuck reader succeeded")
	}
	if took := time.Since(start); took > time.Second {
		t.Fatalf("stuck write took %v", took)
	}
}

// After a successful write the deadline is cleared, so the idle gap to the next
// one is not under the server's WriteTimeout.
func TestSSEWriterClearsDeadlineAfterFlush(t *testing.T) {
	w := &okWriter{}
	out := sseWriter{w: w, rc: http.NewResponseController(w), deadline: time.Second}
	if err := out.write(":\n\n"); err != nil {
		t.Fatal(err)
	}
	if len(w.deadlines) != 2 || w.deadlines[0].IsZero() || !w.deadlines[1].IsZero() {
		t.Fatalf("deadlines: %v", w.deadlines)
	}
}

type okWriter struct{ deadlines []time.Time }

func (o *okWriter) Header() http.Header         { return http.Header{} }
func (o *okWriter) WriteHeader(int)             {}
func (o *okWriter) Write(p []byte) (int, error) { return len(p), nil }
func (o *okWriter) Flush()                      {}
func (o *okWriter) SetWriteDeadline(t time.Time) error {
	o.deadlines = append(o.deadlines, t)
	return nil
}

func TestEventHubCapHoldAndRelease(t *testing.T) {
	h := newEventHub(nil, testLogger())
	h.t.perUser, h.t.holdMax = 1, 50*time.Millisecond
	wake, unsub, ok := h.subscribe("s1", "u1")
	if !ok {
		t.Fatal("first subscribe refused")
	}
	select {
	case <-wake: // a new stream re-derives once, whatever the detector already saw
	default:
		t.Fatal("no initial wake")
	}
	if _, _, ok := h.subscribe("s2", "u1"); ok {
		t.Fatal("over the cap accepted")
	}
	h.holdTerminal("s1")
	if !h.isHeld("s1") {
		t.Fatal("not held")
	}
	h.release("s1")
	select {
	case <-wake:
	default:
		t.Fatal("release did not wake the stream")
	}
	h.holdTerminal("s1")
	time.Sleep(60 * time.Millisecond)
	if h.isHeld("s1") {
		t.Fatal("hold outlived holdMax")
	}
	unsub()
	if _, unsub2, ok := h.subscribe("s2", "u1"); !ok {
		t.Fatal("cap not returned on unsubscribe")
	} else {
		unsub2()
	}
	h.Close()
}

// Two reports in flight: the first release must not clear the second's hold, and
// ids are matched case-insensitively against the canonical key.
func TestEventHubHoldIsCounted(t *testing.T) {
	h := newEventHub(nil, testLogger())
	h.holdTerminal("ABC")
	h.holdTerminal("abc")
	h.release("abc")
	if !h.isHeld("abc") {
		t.Fatal("one release cleared both holds")
	}
	h.release("ABC")
	if h.isHeld("abc") {
		t.Fatal("still held after both released")
	}
	h.Close()
	if _, _, ok := h.subscribe("abc", "u"); ok {
		t.Fatal("subscribed after close")
	}
}

func TestRecheckEventsAuthTreats503AsTransient(t *testing.T) {
	cases := []struct {
		name     string
		status   int
		wantCode string
	}{
		{"store error 503 keeps stream open", http.StatusServiceUnavailable, ""},
		{"client version floor 426", http.StatusUpgradeRequired, httpx.CodeClientTooOld},
		{"auth rejection 401", http.StatusUnauthorized, httpx.CodeUnauthorized},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			h := &Handler{
				requireAuth: func(http.Handler) http.Handler {
					return http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
						w.WriteHeader(tc.status)
					})
				},
			}
			req := httptest.NewRequest(http.MethodGet, "/v1/sessions/s1/events", nil)
			code, _ := h.recheckEventsAuth(req, "s1")
			if code != tc.wantCode {
				t.Fatalf("status %d: recheckEventsAuth code = %q, want %q", tc.status, code, tc.wantCode)
			}
		})
	}
}

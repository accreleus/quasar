package session

import (
	"bufio"
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

// #1765: GET /v1/sessions/{id}/events against a real Postgres and a real
// http.Server whose timeouts are far shorter than the stream's idle gaps.

type sseEvent struct {
	event string // "session", "stream_error", ":" for a comment, "EOF"
	id    int64
	data  string
}

type eventsFixture struct {
	store   *Store
	coord   *Coordinator
	authSvc *auth.Service
	srv     *httptest.Server
	s       seedIDs
	userID  string
	tok     string
	sid     string
}

func newEventsFixture(t *testing.T) *eventsFixture {
	t.Helper()
	pool := testDB(t)
	ctx := context.Background()
	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	if err != nil {
		t.Fatalf("auth service: %v", err)
	}
	store := NewStore(pool)
	coord := newTestCoordinator(t, store, newFakeDispatcher(true), testLogger())
	coord.events.t = eventTimings{
		heartbeat: 300 * time.Millisecond, safety: 5 * time.Second, detect: 20 * time.Millisecond,
		writeDeadline: time.Second, holdMax: 2 * time.Second, perUser: 2,
	}
	mux := http.NewServeMux()
	authHandler := auth.NewHandler(authSvc)
	authHandler.Register(mux)
	NewHandler(coord, store).Register(mux, authHandler.RequireAuth, authHandler.RequireAdmin)
	srv := httptest.NewUnstartedServer(httpx.Compress(mux))
	srv.Config.ReadTimeout = 150 * time.Millisecond
	srv.Config.WriteTimeout = 150 * time.Millisecond
	srv.Config.RegisterOnShutdown(coord.CloseEventStreams)
	srv.Start()
	t.Cleanup(srv.Close)

	_ = seed(t, pool, 4)
	u, err := authSvc.Register(ctx, "events@test.local", "events", "quasar-fixture-pw-07")
	if err != nil {
		t.Fatalf("register: %v", err)
	}
	s := currentSeed(t, pool)
	coord.setHostUp(ctx, s.hostID, true)
	return &eventsFixture{
		store: store, coord: coord, authSvc: authSvc, srv: srv, s: s, userID: u.ID,
		tok: loginTok(t, authSvc, "events@test.local", "quasar-fixture-pw-07"),
		sid: sessionForUser(t, store, s, u.ID),
	}
}

// open subscribes and returns the events as they arrive; the channel closes at EOF.
func (f *eventsFixture) open(t *testing.T) (*http.Response, <-chan sseEvent) {
	t.Helper()
	req, _ := http.NewRequest(http.MethodGet, f.srv.URL+"/v1/sessions/"+f.sid+"/events", nil)
	req.Header.Set("Authorization", "Bearer "+f.tok)
	resp, err := f.srv.Client().Do(req)
	if err != nil {
		t.Fatalf("subscribe: %v", err)
	}
	t.Cleanup(func() { resp.Body.Close() })
	ch := make(chan sseEvent, 64)
	if resp.StatusCode != http.StatusOK {
		close(ch)
		return resp, ch
	}
	go func() {
		defer close(ch)
		sc := bufio.NewScanner(resp.Body)
		sc.Buffer(make([]byte, 64<<10), 1<<20)
		var ev sseEvent
		for sc.Scan() {
			line := sc.Text()
			switch {
			case line == "":
				if ev.event != "" {
					ch <- ev
				}
				ev = sseEvent{}
			case strings.HasPrefix(line, ":"):
				ev.event = ":"
			case strings.HasPrefix(line, "event: "):
				ev.event = strings.TrimPrefix(line, "event: ")
			case strings.HasPrefix(line, "id: "):
				ev.id, _ = strconv.ParseInt(strings.TrimPrefix(line, "id: "), 10, 64)
			case strings.HasPrefix(line, "data: "):
				ev.data = strings.TrimPrefix(line, "data: ")
			}
		}
		ch <- sseEvent{event: "EOF"}
	}()
	return resp, ch
}

// next returns the next event that is not a comment, or fails after d.
func next(t *testing.T, ch <-chan sseEvent, d time.Duration) sseEvent {
	t.Helper()
	timeout := time.After(d)
	for {
		select {
		case ev, ok := <-ch:
			if !ok {
				return sseEvent{event: "EOF"}
			}
			if ev.event != ":" {
				return ev
			}
		case <-timeout:
			t.Fatalf("no event within %v", d)
		}
	}
}

func envelope(t *testing.T, data string) map[string]any {
	t.Helper()
	var m struct {
		Session map[string]any `json:"session"`
	}
	if err := json.Unmarshal([]byte(data), &m); err != nil || m.Session == nil {
		t.Fatalf("event data %q: %v", data, err)
	}
	return m.Session
}

// An idle stream outlives the server's read and write timeouts many times over on
// heartbeats alone, uncompressed, and still delivers the next change.
func TestEventsIdleStreamSurvivesServerTimeouts(t *testing.T) {
	f := newEventsFixture(t)
	resp, ch := f.open(t)
	if resp.StatusCode != http.StatusOK || resp.Header.Get("Content-Type") != "text/event-stream" || resp.Uncompressed {
		t.Fatalf("subscribe: %d %q uncompressed=%v", resp.StatusCode, resp.Header.Get("Content-Type"), resp.Uncompressed)
	}
	first := next(t, ch, 2*time.Second)
	if first.event != "session" || first.id < 1 || int64(envelope(t, first.data)["revision"].(float64)) != first.id {
		t.Fatalf("first event: %+v", first)
	}
	heartbeats := 0
	idle := time.After(1500 * time.Millisecond) // 10x the server's WriteTimeout
	for done := false; !done; {
		select {
		case ev := <-ch:
			if ev.event != ":" {
				t.Fatalf("idle stream sent %+v", ev)
			}
			heartbeats++
		case <-idle:
			done = true
		}
	}
	if heartbeats < 3 {
		t.Fatalf("heartbeats in 1.5 s at 300 ms: %d", heartbeats)
	}
	f.coord.AgentState(context.Background(), f.s.hostID, agentws.SessionStateMsg{SessionID: f.sid, State: "running", Detail: "app presented"})
	// The transition and the reveal latch are two writes; the stream may show both.
	for prev := first.id; ; {
		ev := next(t, ch, 2*time.Second)
		if ev.event != "session" || ev.id <= prev {
			t.Fatalf("after reveal: %+v", ev)
		}
		if envelope(t, ev.data)["ready_to_reveal"] == true {
			break
		}
		prev = ev.id
	}
}

// A change with no row write of its own (the agent disconnecting) reaches the
// stream with a new revision, and GET serves the same envelope for it.
func TestEventsAgentDisconnectNewRevisionMatchesGet(t *testing.T) {
	f := newEventsFixture(t)
	_, ch := f.open(t)
	first := next(t, ch, 2*time.Second)
	if envelope(t, first.data)["reconnectable"].(map[string]any)["signaling"] != true {
		t.Fatalf("first: %s", first.data)
	}
	f.coord.setHostUp(context.Background(), f.s.hostID, false)
	ev := next(t, ch, 2*time.Second)
	if ev.id <= first.id || envelope(t, ev.data)["reconnectable"].(map[string]any)["signaling"] != false {
		t.Fatalf("after disconnect: %+v", ev)
	}
	got := doJSON(t, http.MethodGet, f.srv.URL+"/v1/sessions/"+f.sid, f.tok, nil)
	defer got.Body.Close()
	var body struct {
		Session map[string]any `json:"session"`
	}
	_ = json.NewDecoder(got.Body).Decode(&body)
	a, _ := json.Marshal(body.Session)
	b, _ := json.Marshal(envelope(t, ev.data))
	if int64(body.Session["revision"].(float64)) != ev.id || string(a) != string(b) {
		t.Fatalf("GET and stream differ at one revision:\nGET    %s\nstream %s", a, b)
	}
}

// The terminal event carries the log tail written after the transition, ends
// the stream, and an immediate GET agrees.
func TestEventsTerminalCarriesLogTailThenCloses(t *testing.T) {
	f := newEventsFixture(t)
	_, ch := f.open(t)
	next(t, ch, 2*time.Second)
	tail, code, msg := "line 1\nline 2", "app_exited_early", "app exited"
	f.coord.AgentState(context.Background(), f.s.hostID, agentws.SessionStateMsg{
		SessionID: f.sid, State: "failed", Error: &msg, ReasonCode: &code, AppLogTail: &tail,
	})
	var last sseEvent
	for ev := next(t, ch, 3*time.Second); ev.event != "EOF"; ev = next(t, ch, 3*time.Second) {
		if ev.event != "session" {
			t.Fatalf("unexpected %+v", ev)
		}
		last = ev
	}
	s := envelope(t, last.data)
	if s["state"] != "failed" || s["app_log_tail"] != tail || s["failure_code"] != code {
		t.Fatalf("terminal event: %s", last.data)
	}
	got := doJSON(t, http.MethodGet, f.srv.URL+"/v1/sessions/"+f.sid, f.tok, nil)
	defer got.Body.Close()
	var body struct {
		Session map[string]any `json:"session"`
	}
	_ = json.NewDecoder(got.Body).Decode(&body)
	if body.Session["app_log_tail"] != tail {
		t.Fatalf("GET after terminal: %v", body.Session)
	}
}

// A token revoked mid-stream ends it at the next heartbeat with a stream error,
// never a session event.
func TestEventsAuthRevokedClosesWithStreamError(t *testing.T) {
	f := newEventsFixture(t)
	_, ch := f.open(t)
	next(t, ch, 2*time.Second)
	if err := f.authSvc.Logout(context.Background(), f.tok); err != nil {
		t.Fatal(err)
	}
	ev := next(t, ch, 2*time.Second)
	if ev.event != "stream_error" || !strings.Contains(ev.data, `"code":"unauthorized"`) {
		t.Fatalf("after revoke: %+v", ev)
	}
	if ev := next(t, ch, 2*time.Second); ev.event != "EOF" {
		t.Fatalf("stream stayed open: %+v", ev)
	}
}

// Over the per-user cap a subscribe is refused 429, and server shutdown ends
// every open stream.
func TestEventsPerUserCapAndShutdown(t *testing.T) {
	f := newEventsFixture(t)
	_, a := f.open(t)
	_, b := f.open(t)
	next(t, a, 2*time.Second)
	next(t, b, 2*time.Second)
	if resp, _ := f.open(t); resp.StatusCode != http.StatusTooManyRequests {
		t.Fatalf("third stream: %d", resp.StatusCode)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	go func() { _ = f.srv.Config.Shutdown(ctx) }()
	if ev := next(t, a, 2*time.Second); ev.event != "EOF" {
		t.Fatalf("stream a after shutdown: %+v", ev)
	}
	if ev := next(t, b, 2*time.Second); ev.event != "EOF" {
		t.Fatalf("stream b after shutdown: %+v", ev)
	}
}

// The stream is keyed by the canonical id, whatever case the URL used, and a
// request with a body is refused before it can stall the handler.
func TestEventsCanonicalIDAndNoBody(t *testing.T) {
	f := newEventsFixture(t)
	f.sid = strings.ToUpper(f.sid)
	_, ch := f.open(t)
	first := next(t, ch, 2*time.Second)
	if envelope(t, first.data)["id"] != strings.ToLower(f.sid) {
		t.Fatalf("first: %+v", first)
	}
	f.coord.events.mu.Lock()
	_, lower := f.coord.events.subs[strings.ToLower(f.sid)]
	f.coord.events.mu.Unlock()
	if !lower {
		t.Fatal("stream not keyed by the canonical id: the agent's terminal hold would miss it")
	}
	req, _ := http.NewRequest(http.MethodGet, f.srv.URL+"/v1/sessions/"+f.sid+"/events", strings.NewReader("x"))
	req.Header.Set("Authorization", "Bearer "+f.tok)
	resp, err := f.srv.Client().Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("body: %d", resp.StatusCode)
	}
}

// The stream reads the terminal row while it is held, the detail lands, then the
// hold is released: the event carries the detail. The narrower window (hold clears
// between a derive and the send) has no injection point; the re-derive in
// handleEvents covers it.
func TestEventsTerminalReadWhileHeldIsRederived(t *testing.T) {
	f := newEventsFixture(t)
	ctx := context.Background()
	_, ch := f.open(t)
	next(t, ch, 2*time.Second)
	f.coord.events.holdTerminal(f.sid)
	if _, err := f.store.Transition(ctx, f.sid, StateFailed, nil, nil); err != nil {
		t.Fatal(err)
	}
	time.Sleep(10 * f.coord.events.t.detect) // the stream reads the held terminal row
	tail := "late tail"
	if err := f.store.SetFailureDetail(ctx, f.sid, nil, &tail); err != nil {
		t.Fatal(err)
	}
	f.coord.events.release(f.sid)
	var last sseEvent
	for ev := next(t, ch, 3*time.Second); ev.event != "EOF"; ev = next(t, ch, 3*time.Second) {
		last = ev
	}
	if s := envelope(t, last.data); s["state"] != "failed" || s["app_log_tail"] != tail {
		t.Fatalf("terminal event: %s", last.data)
	}
}

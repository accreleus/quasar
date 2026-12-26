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
	t.Parallel()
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
	t.Parallel()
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
	t.Parallel()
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
	t.Parallel()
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
	t.Parallel()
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
	t.Parallel()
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
	t.Parallel()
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

// SSE over HTTP/2 delivers the initial snapshot, heartbeats past WriteTimeout,
// and live updates without hanging or failing on ResponseController deadlines.
func TestEventsOverHTTP2(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	ctx := context.Background()
	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	if err != nil {
		t.Fatalf("auth service: %v", err)
	}
	store := NewStore(pool)
	coord := newTestCoordinator(t, store, newFakeDispatcher(true), testLogger())
	coord.events.t = eventTimings{
		heartbeat: 150 * time.Millisecond, safety: 5 * time.Second, detect: 20 * time.Millisecond,
		writeDeadline: time.Second, holdMax: 2 * time.Second, perUser: 2,
	}
	mux := http.NewServeMux()
	authHandler := auth.NewHandler(authSvc)
	authHandler.Register(mux)
	NewHandler(coord, store).Register(mux, authHandler.RequireAuth, authHandler.RequireAdmin)

	srv := httptest.NewUnstartedServer(httpx.Compress(mux))
	srv.EnableHTTP2 = true
	srv.Config.ReadTimeout = 150 * time.Millisecond
	srv.Config.WriteTimeout = 150 * time.Millisecond
	srv.Config.RegisterOnShutdown(coord.CloseEventStreams)
	srv.StartTLS()
	t.Cleanup(srv.Close)

	_ = seed(t, pool, 4)
	u, err := authSvc.Register(ctx, "h2events@test.local", "h2events", "quasar-fixture-pw-07")
	if err != nil {
		t.Fatalf("register: %v", err)
	}
	s := currentSeed(t, pool)
	coord.setHostUp(ctx, s.hostID, true)
	f := &eventsFixture{
		store: store, coord: coord, authSvc: authSvc, srv: srv, s: s, userID: u.ID,
		tok: loginTok(t, authSvc, "h2events@test.local", "quasar-fixture-pw-07"),
		sid: sessionForUser(t, store, s, u.ID),
	}

	resp, ch := f.open(t)
	if resp.ProtoMajor != 2 {
		t.Fatalf("expected HTTP/2, got %s", resp.Proto)
	}
	if resp.StatusCode != http.StatusOK || resp.Header.Get("Content-Type") != "text/event-stream" {
		t.Fatalf("subscribe: %d %q", resp.StatusCode, resp.Header.Get("Content-Type"))
	}
	first := next(t, ch, 2*time.Second)
	if first.event != "session" || first.id < 1 {
		t.Fatalf("first event: %+v", first)
	}
	// Outlive WriteTimeout (150ms) and receive a live update over the same HTTP/2 stream.
	time.Sleep(400 * time.Millisecond)
	f.coord.setHostUp(ctx, s.hostID, false)
	ev := next(t, ch, 2*time.Second)
	if ev.event != "session" || ev.id <= first.id {
		t.Fatalf("after disconnect over HTTP/2: %+v", ev)
	}
}

// Non-owner gets 403, parked session gets 404 for its owner, and below-floor
// client version gets 426.
func TestEventsAccessControlParkedAndVersionFloor(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	ctx := context.Background()
	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	if err != nil {
		t.Fatalf("auth service: %v", err)
	}
	store := NewStore(pool)
	coord := newTestCoordinator(t, store, newFakeDispatcher(true), testLogger())
	mux := http.NewServeMux()
	authHandler := auth.NewHandler(authSvc).WithVersionPolicy("2.0.0", "2.0.0")
	authHandler.Register(mux)
	NewHandler(coord, store).Register(mux, authHandler.RequireAuth, authHandler.RequireAdmin)

	srv := httptest.NewServer(httpx.Compress(mux))
	t.Cleanup(srv.Close)

	_ = seed(t, pool, 4)
	owner, err := authSvc.Register(ctx, "evowner@test.local", "evowner", "quasar-fixture-pw-07")
	if err != nil {
		t.Fatalf("register owner: %v", err)
	}
	other, err := authSvc.Register(ctx, "evother@test.local", "evother", "quasar-fixture-pw-07")
	if err != nil {
		t.Fatalf("register other: %v", err)
	}
	_ = other
	ownerTok := loginTok(t, authSvc, "evowner@test.local", "quasar-fixture-pw-07")
	otherTok := loginTok(t, authSvc, "evother@test.local", "quasar-fixture-pw-07")
	s := currentSeed(t, pool)
	sid := sessionForUser(t, store, s, owner.ID)

	// 1. Non-owner -> 403
	req, _ := http.NewRequest(http.MethodGet, srv.URL+"/v1/sessions/"+sid+"/events", nil)
	req.Header.Set("Authorization", "Bearer "+otherTok)
	resp, err := srv.Client().Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("non-owner: got %d want 403", resp.StatusCode)
	}

	// 2. Parked session -> 404 for owner
	var parkedID string
	must(t, store.pool.QueryRow(ctx, `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, kind, parked_until)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'running', 1280, 720, 60, 6000, 'parked', now() + interval '5 minutes')
		RETURNING id::text`, owner.ID, s.appID, s.hostID, s.gpuID).Scan(&parkedID))
	req, _ = http.NewRequest(http.MethodGet, srv.URL+"/v1/sessions/"+parkedID+"/events", nil)
	req.Header.Set("Authorization", "Bearer "+ownerTok)
	resp, err = srv.Client().Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusNotFound {
		t.Fatalf("parked session for owner: got %d want 404", resp.StatusCode)
	}

	// 3. Below-floor client version -> 426
	req, _ = http.NewRequest(http.MethodGet, srv.URL+"/v1/sessions/"+sid+"/events", nil)
	req.Header.Set("Authorization", "Bearer "+ownerTok)
	req.Header.Set("X-Quasar-Client-Version", "1.0.0")
	resp, err = srv.Client().Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusUpgradeRequired {
		t.Fatalf("below-floor client version: got %d want 426", resp.StatusCode)
	}
}

// Writers wake the SSE hub directly without waiting for the backstop poll, and
// the server sends one immediate heartbeat right after the first session event.
func TestEventsDirectWakeAndImmediateHeartbeat(t *testing.T) {
	t.Parallel()
	f := newEventsFixture(t)
	ctx := context.Background()
	// Make detect/safety/heartbeat very slow so only direct wakes and the
	// immediate post-first-event heartbeat can satisfy our tight deadlines.
	f.coord.events.t.detect = 10 * time.Second
	f.coord.events.t.safety = 10 * time.Second
	f.coord.events.t.heartbeat = 10 * time.Second

	_, ch := f.open(t)

	// Expect first session event, followed immediately by a ":" heartbeat.
	first := next(t, ch, time.Second)
	if first.event != "session" {
		t.Fatalf("first event: %+v", first)
	}
	select {
	case hb := <-ch:
		if hb.event != ":" {
			t.Fatalf("expected immediate heartbeat after first event, got %+v", hb)
		}
	case <-time.After(time.Second):
		t.Fatal("no immediate heartbeat after first session event")
	}

	// 1. AgentLifecycle direct wake.
	f.coord.AgentLifecycle(ctx, f.s.hostID, agentws.SessionLifecycleMsg{
		SessionID:    f.sid,
		Revealed:     true,
		RevealReason: strptr("app_drawn"),
	})
	ev := next(t, ch, time.Second)
	if ev.event != "session" || envelope(t, ev.data)["ready_to_reveal"] != true {
		t.Fatalf("AgentLifecycle did not wake stream directly: %+v", ev)
	}

	// 2. Display change direct wake.
	rw, rh := int32(640), int32(360)
	f.coord.changeDisplay(f.sid, func() {
		f.coord.display.setRender(f.sid, &rw, &rh, nil)
	})
	ev = next(t, ch, time.Second)
	stream := envelope(t, ev.data)["stream"].(map[string]any)
	if stream["render_width"] != float64(640) {
		t.Fatalf("changeDisplay did not wake stream directly: %+v", ev)
	}

	// 3. App launch state direct wake.
	f.coord.noteAppLaunchState(ctx, f.sid, strptr("game_running"))
	ev = next(t, ch, time.Second)
	if ev.event != "session" {
		t.Fatalf("noteAppLaunchState did not wake stream directly: %+v", ev)
	}

	// 4. Host disconnect direct wake.
	f.coord.setHostUp(ctx, f.s.hostID, false)
	ev = next(t, ch, time.Second)
	if envelope(t, ev.data)["reconnectable"].(map[string]any)["signaling"] != false {
		t.Fatalf("setHostUp(false) did not wake stream directly: %+v", ev)
	}

	// 5. Swap start + commit direct wake.
	f.coord.setHostUp(ctx, f.s.hostID, true)
	_ = next(t, ch, time.Second) // host up wake
	appB := insertApp(t, f.store.pool, "appB", 512, 1)
	if _, err := f.coord.Swap(ctx, f.sid, appB); err != nil {
		t.Fatalf("swap: %v", err)
	}
	ev = next(t, ch, time.Second)
	if envelope(t, ev.data)["state_detail"] != swapDetailInProgress {
		t.Fatalf("Swap did not wake stream directly: %+v", ev)
	}
	f.coord.AgentState(ctx, f.s.hostID, agentws.SessionStateMsg{
		SessionID: f.sid, State: "running", Detail: swapDetailComplete,
	})
	ev = next(t, ch, time.Second)
	if envelope(t, ev.data)["generation"] != float64(2) {
		t.Fatalf("swap commit did not wake stream directly: %+v", ev)
	}
}

// Store writes (SetStateDetail, Transition), a reader latching the reveal
// deadline, and swap-sweep timeouts must all wake SSE subscribers directly
// without waiting for the 1 s poll backstop.
func TestEventsDirectWakeStoreWritersAndRevealLatch(t *testing.T) {
	t.Parallel()
	f := newEventsFixture(t)
	ctx := context.Background()
	f.coord.events.t.detect = 10 * time.Second
	f.coord.events.t.safety = 10 * time.Second
	f.coord.events.t.heartbeat = 10 * time.Second

	// Push reveal_deadline_at far into the future first so opening the stream does
	// not immediately latch it.
	must(t, exec(t, f.store.pool, `UPDATE sessions SET reveal_deadline_at = now() + interval '1 hour', reveal_reason = NULL WHERE id = $1::uuid`, f.sid))

	_, ch := f.open(t)
	first := next(t, ch, time.Second)
	if first.event != "session" {
		t.Fatalf("first event: %+v", first)
	}

	// 1. Direct Store.SetStateDetail write wakes the stream without the backstop poll.
	if err := f.store.SetStateDetail(ctx, f.sid, "pulling image"); err != nil {
		t.Fatalf("SetStateDetail: %v", err)
	}
	ev := next(t, ch, time.Second)
	if envelope(t, ev.data)["state_detail"] != "pulling image" {
		t.Fatalf("SetStateDetail did not wake stream directly: %+v", ev)
	}

	// 2. Reader-triggered reveal deadline latch wakes another open SSE stream directly.
	must(t, exec(t, f.store.pool, `UPDATE sessions SET reveal_deadline_at = now() - interval '1 second' WHERE id = $1::uuid`, f.sid))
	getResp := doJSON(t, "GET", f.srv.URL+"/v1/sessions/"+f.sid, f.tok, nil)
	if getResp.StatusCode != http.StatusOK {
		t.Fatalf("GET session: %d", getResp.StatusCode)
	}
	getResp.Body.Close()
	ev = next(t, ch, time.Second)
	if env := envelope(t, ev.data); env["ready_to_reveal"] != true || env["reveal_reason"] != "deadline" {
		t.Fatalf("latchRevealDeadline did not wake stream directly: %+v", env)
	}

	// 3. Swap-sweep timeout wakes the stream directly.
	appB := insertApp(t, f.store.pool, "appB", 512, 1)
	if _, err := f.coord.Swap(ctx, f.sid, appB); err != nil {
		t.Fatalf("swap: %v", err)
	}
	_ = next(t, ch, time.Second) // swap-start wake
	f.coord.swapper.mu.Lock()
	f.coord.swapper.swapSince[f.sid] = time.Now().Add(-swapUnresolvedAfter - time.Second)
	f.coord.swapper.mu.Unlock()
	if _, err := f.coord.StopUnentitledSessions(ctx, ""); err != nil {
		t.Fatalf("swap sweep: %v", err)
	}
	ev = next(t, ch, time.Second)
	if envelope(t, ev.data)["state"] != "stopping" {
		t.Fatalf("swap sweep did not wake stream directly: %+v", ev)
	}
}

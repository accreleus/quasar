package agentws

import (
	"errors"
	"fmt"
	"io"
	stdlog "log"
	"log/slog"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

func websocketTestServer(t *testing.T, opts ...func(*Handler)) (*httptest.Server, string) {
	t.Helper()
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	h := NewHandler(nil, log, nil, nil, nil, nil, nil)
	for _, o := range opts {
		o(h)
	}
	// #401/#406: a Handler owns two drain goroutines. Without Close every test
	// that builds one leaks them for the life of the test binary, which is what
	// the package's goleak ignores were papering over.
	t.Cleanup(h.Close)
	srv := httptest.NewServer(h)
	t.Cleanup(srv.Close)
	return srv, "ws" + strings.TrimPrefix(srv.URL, "http")
}

func TestAgentRejectsBinaryRegister(t *testing.T) {
	t.Parallel()
	_, url := websocketTestServer(t)
	conn, _, err := websocket.DefaultDialer.Dial(url, nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer conn.Close()
	if err := conn.WriteMessage(websocket.BinaryMessage, []byte(`{"type":"register"}`)); err != nil {
		t.Fatalf("write binary: %v", err)
	}
	conn.SetReadDeadline(time.Now().Add(3 * time.Second))
	_, _, err = conn.ReadMessage()
	var closeErr *websocket.CloseError
	if !errors.As(err, &closeErr) || closeErr.Code != websocket.CloseUnsupportedData {
		t.Fatalf("close = %v, want code %d", err, websocket.CloseUnsupportedData)
	}
}

// silentHold dials and sends nothing; it returns how long the server held the socket.
func silentHold(t *testing.T, url string) time.Duration {
	t.Helper()
	conn, _, err := websocket.DefaultDialer.Dial(url, nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer conn.Close()
	start := time.Now()
	conn.SetReadDeadline(start.Add(20 * time.Second))
	if _, _, err := conn.ReadMessage(); err == nil {
		t.Fatal("a silent peer was sent a message instead of being dropped")
	}
	return time.Since(start)
}

// #627, #674: a peer that upgrades and never sends register holds an admission slot
// until the server drops it, so that hold is the 5 s register window.
func TestSilentAgentSocketIsDroppedQuickly(t *testing.T) {
	t.Parallel()
	_, url := websocketTestServer(t)
	if held := silentHold(t, url); held < 4*time.Second || held > 7*time.Second {
		t.Fatalf("silent peer held its slot for %s, want about 5s", held)
	}
}

// #674: an install with a pre-0.5.0 agent raises the window; the raise is honoured.
func TestRaisedRegisterWindowIsHonoured(t *testing.T) {
	t.Parallel()
	_, url := websocketTestServer(t, func(h *Handler) { h.WithRegisterTimeout(7 * time.Second) })
	if held := silentHold(t, url); held < 6500*time.Millisecond || held > 9*time.Second {
		t.Fatalf("silent peer held its slot for %s, want about 7s", held)
	}
}

func TestAgentRejectsOversizedRegister(t *testing.T) {
	t.Parallel()
	_, url := websocketTestServer(t)
	conn, _, err := websocket.DefaultDialer.Dial(url, nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer conn.Close()
	if err := conn.WriteMessage(websocket.TextMessage, make([]byte, agentReadLimit+1)); err != nil {
		t.Fatalf("write oversized: %v", err)
	}
	conn.SetReadDeadline(time.Now().Add(3 * time.Second))
	_, _, err = conn.ReadMessage()
	var closeErr *websocket.CloseError
	if !errors.As(err, &closeErr) || closeErr.Code != websocket.CloseMessageTooBig {
		t.Fatalf("close = %v, want code %d", err, websocket.CloseMessageTooBig)
	}
}

// FuzzAgentPeekType exercises the shared text-frame discriminator used during
// register, capacity, and the steady-state agent message loop. The WebSocket
// boundary itself enforces agentReadLimit (covered above); this target protects
// the untrusted JSON payload passed beyond that boundary without needing a DB
// or a live agent connection.
func FuzzAgentPeekType(f *testing.F) {
	for _, seed := range [][]byte{
		nil,
		[]byte(`{"type":"register"}`),
		[]byte(`{"type":`),
		[]byte(`null`),
		[]byte(`[]`),
		[]byte{'{', 0xff, '}'},
	} {
		f.Add(seed)
	}

	f.Fuzz(func(t *testing.T, raw []byte) {
		// The invariant is deliberately narrow: arbitrary frame bytes must be
		// accepted or rejected without panicking before the protocol dispatcher
		// sees them. Semantic type validation remains the caller's contract.
		_, _ = peekType(raw)
	})
}

func failedAgentRegister(t *testing.T, url string, headers map[string]string) {
	t.Helper()
	h := make(http.Header)
	for k, v := range headers {
		h.Set(k, v)
	}
	conn, _, err := websocket.DefaultDialer.Dial(url, h)
	if err != nil {
		t.Fatalf("dial failed attempt: %v", err)
	}
	defer conn.Close()
	if err := conn.WriteJSON(map[string]any{
		"type": "register", "node_name": "bad", "agent_version": "test",
		"auth": map[string]string{"enrollment_token": "wrong"},
	}); err != nil {
		t.Fatalf("write register: %v", err)
	}
	conn.SetReadDeadline(time.Now().Add(3 * time.Second))
	for {
		if _, _, err := conn.ReadMessage(); err != nil {
			return
		}
	}
}

func TestEnrollmentFailuresAreRateLimitedPreUpgradeAndIgnoreXFF(t *testing.T) {
	t.Parallel()
	// The nil pool makes every failed enrollment panic in enrollHost; net/http recovers and
	// closes the socket, which is the failure this test counts. Keep the stacks out of the log.
	h := NewHandler(nil, slog.New(slog.NewTextHandler(io.Discard, nil)), nil, nil, nil, nil, nil)
	t.Cleanup(h.Close)
	srv := httptest.NewUnstartedServer(h)
	srv.Config.ErrorLog = stdlog.New(io.Discard, "", 0)
	srv.Start()
	t.Cleanup(srv.Close)
	url := "ws" + strings.TrimPrefix(srv.URL, "http")
	for i := 0; i < enrollmentFailureLimit; i++ {
		failedAgentRegister(t, url, map[string]string{"X-Forwarded-For": fmt.Sprintf("203.0.113.%d", i)})
	}
	_, resp, err := websocket.DefaultDialer.Dial(url, nil)
	if err == nil {
		t.Fatal("blocked enrollment unexpectedly upgraded")
	}
	if resp == nil || resp.StatusCode != http.StatusTooManyRequests {
		t.Fatalf("status=%v, want 429", resp)
	}
}

func TestSuccessfulEnrollmentClearsPriorFailures(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	h := NewHandler(pool, log, nil, nil, nil, nil, nil)
	t.Cleanup(h.Close) // #401/#406: stop the drain goroutines with the Handler.
	srv := httptest.NewServer(h)
	t.Cleanup(srv.Close)
	url := "ws" + strings.TrimPrefix(srv.URL, "http")
	for i := 0; i < enrollmentFailureLimit-1; i++ {
		failedAgentRegister(t, url, nil)
	}
	conn, _, err := websocket.DefaultDialer.Dial(url, nil)
	if err != nil {
		t.Fatalf("valid dial: %v", err)
	}
	if err := conn.WriteJSON(map[string]any{
		"type": "register", "node_name": "valid-after-failures", "agent_version": "test",
		"auth": map[string]string{"enrollment_token": "test-token"},
	}); err != nil {
		t.Fatalf("valid register: %v", err)
	}
	var registered map[string]any
	if err := conn.ReadJSON(&registered); err != nil {
		t.Fatalf("read registered: %v", err)
	}
	conn.Close()
	for i := 0; i < enrollmentFailureLimit-1; i++ {
		failedAgentRegister(t, url, nil)
	}
	// The successful enrollment cleared the first batch, so one more upgrade is
	// still admitted (and becomes the new threshold failure).
	failedAgentRegister(t, url, nil)
}

// registerWithNodeSecret registers with a reconnect credential and returns the
// control plane's first reply (an `error` frame on every path this exercises).
func registerWithNodeSecret(t *testing.T, url, nodeName, secret string) map[string]any {
	t.Helper()
	conn, resp, err := websocket.DefaultDialer.Dial(url, nil)
	if err != nil {
		status := 0
		if resp != nil {
			status = resp.StatusCode
		}
		t.Fatalf("dial: %v (status %d)", err, status)
	}
	defer conn.Close()
	if err := conn.WriteJSON(map[string]any{
		"type": "register", "node_name": nodeName, "agent_version": "test",
		"auth": map[string]string{"node_secret": secret},
	}); err != nil {
		t.Fatalf("write register: %v", err)
	}
	conn.SetReadDeadline(time.Now().Add(3 * time.Second))
	var reply map[string]any
	if err := conn.ReadJSON(&reply); err != nil {
		t.Fatalf("read reply: %v", err)
	}
	return reply
}

// #199: what a node_secret this control plane never minted gets told, and what it
// costs.
//
// The message names the credential that was refused. The old wording ("node not
// enrolled; use enrollment_token to enroll first") named a remedy the operator had
// already applied — the token was in the environment all along, losing to the saved
// secret on every attempt — which is what sent the reported investigation at the
// token instead of at the volume. It carries nothing about the peer's deployment
// shape: this is a pre-auth surface, and the agent's own log is where the file and
// the volume are named.
//
// It also still spends the enrollment-failure budget. That is deliberate and worth a
// test, because the obvious "a stale secret is not a bad token, don't count it" reads
// like a kindness and is an enumeration oracle: unknown node_name answers
// host_not_found and a known one answers auth_failed, so free misses let an
// unauthenticated caller walk a hostname dictionary and learn the fleet's node names.
// agent-api.md §Auth takes the same line for the token. The operator's case does not
// need the exemption — with a token configured the agent re-registers with it on the
// next attempt, so a working re-enrollment costs one counted reject.
func TestUnknownNodeSecretIsRefusedByCredentialAndStillCounted(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	h := NewHandler(pool, log, nil, nil, nil, nil, nil)
	t.Cleanup(h.Close)
	srv := httptest.NewServer(h)
	t.Cleanup(srv.Close)
	url := "ws" + strings.TrimPrefix(srv.URL, "http")

	for i := 0; i < enrollmentFailureLimit; i++ {
		reply := registerWithNodeSecret(t, url, "never-enrolled-here", "deadbeef")
		if reply["code"] != "host_not_found" {
			t.Fatalf("attempt %d: code=%v message=%v, want host_not_found", i, reply["code"], reply["message"])
		}
		msg, _ := reply["message"].(string)
		if !strings.Contains(msg, "node_secret") {
			t.Errorf("attempt %d: message %q should name the credential that was refused", i, msg)
		}
		// Nothing the control plane cannot know about this peer.
		for _, leaked := range []string{"quasar-agent-data", "docker", "volume", "compose"} {
			if strings.Contains(strings.ToLower(msg), leaked) {
				t.Errorf("attempt %d: message %q assumes the peer's deployment shape (%q)", i, msg, leaked)
			}
		}
	}

	// Counted like any other refused credential: the budget is spent and the next
	// upgrade is refused before it can become another probe.
	_, resp, err := websocket.DefaultDialer.Dial(url, nil)
	if err == nil {
		t.Fatal("walking unknown node names was not rate limited — /agent/ws is a node-name oracle")
	}
	if resp == nil || resp.StatusCode != http.StatusTooManyRequests {
		t.Fatalf("status=%v, want 429", resp)
	}
}

// A node_secret that is WRONG for a node_name this control plane does know is a
// credential guess, and must keep spending the budget (the limiter's whole job).
func TestWrongNodeSecretForAKnownHostStillSpendsTheBudget(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	h := NewHandler(pool, log, nil, nil, nil, nil, nil)
	t.Cleanup(h.Close)
	srv := httptest.NewServer(h)
	t.Cleanup(srv.Close)
	url := "ws" + strings.TrimPrefix(srv.URL, "http")

	// A genuinely enrolled host, so its node_secret_hash is set and a wrong secret
	// is a real mismatch rather than an absent column.
	enroll := func() {
		conn, _, err := websocket.DefaultDialer.Dial(url, nil)
		if err != nil {
			t.Fatalf("dial for enrollment: %v", err)
		}
		defer conn.Close()
		if err := conn.WriteJSON(map[string]any{
			"type": "register", "node_name": "known-host", "agent_version": "test",
			"auth": map[string]string{"enrollment_token": "test-token"},
		}); err != nil {
			t.Fatalf("enroll register: %v", err)
		}
		var registered map[string]any
		conn.SetReadDeadline(time.Now().Add(3 * time.Second))
		if err := conn.ReadJSON(&registered); err != nil {
			t.Fatalf("read registered: %v", err)
		}
		if registered["type"] != "registered" {
			t.Fatalf("enroll reply=%v, want registered", registered)
		}
	}
	enroll()

	for i := 0; i < enrollmentFailureLimit; i++ {
		reply := registerWithNodeSecret(t, url, "known-host", fmt.Sprintf("guess-%d", i))
		if reply["code"] != "auth_failed" {
			t.Fatalf("attempt %d: code=%v, want auth_failed", i, reply["code"])
		}
	}
	_, resp, err := websocket.DefaultDialer.Dial(url, nil)
	if err == nil {
		t.Fatal("guessing a known host's node_secret was not rate limited")
	}
	if resp == nil || resp.StatusCode != http.StatusTooManyRequests {
		t.Fatalf("status=%v, want 429", resp)
	}
}

// heldServer serves h through a listener whose connection blocks right after its
// second write, the first frame after the 101 upgrade, until the test releases it.
// While it is held the test reads the limiter: whatever a peer could do after
// reading that frame must find the limiter already updated (#984). One connection
// per server.
func heldServer(t *testing.T, h *Handler) (url string, written <-chan struct{}, release func()) {
	t.Helper()
	srv := httptest.NewUnstartedServer(h)
	l := &holdAfterSecondWrite{Listener: srv.Listener, written: make(chan struct{}), resume: make(chan struct{})}
	srv.Listener = l
	srv.Start()
	t.Cleanup(srv.Close)
	var once sync.Once
	release = func() { once.Do(func() { close(l.resume) }) }
	t.Cleanup(release) // runs before srv.Close, so a failed test never leaves the server held
	return "ws" + strings.TrimPrefix(srv.URL, "http"), l.written, release
}

type holdAfterSecondWrite struct {
	net.Listener
	written, resume chan struct{}
}

func (l *holdAfterSecondWrite) Accept() (net.Conn, error) {
	c, err := l.Listener.Accept()
	if err != nil {
		return nil, err
	}
	return &heldConn{Conn: c, l: l}, nil
}

type heldConn struct {
	net.Conn
	l      *holdAfterSecondWrite
	writes atomic.Int32
}

func (c *heldConn) Write(p []byte) (int, error) {
	n, err := c.Conn.Write(p)
	if c.writes.Add(1) == 2 {
		close(c.l.written)
		<-c.l.resume
	}
	return n, err
}

func waitWritten(t *testing.T, written <-chan struct{}) {
	t.Helper()
	select {
	case <-written:
	case <-time.After(5 * time.Second):
		t.Fatal("the server never wrote its reply")
	}
}

// The peer's address as the limiter keys it (an IPv4 key is the bare address).
const loopbackKey = "127.0.0.1"

// A refusal is counted before it is written: a peer that has read the 10th
// refusal and dials again must be refused at the upgrade. The two tests above
// catch a reversion only under load; this one catches it every time.
func TestRefusalIsCountedBeforeItIsWritten(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	h := NewHandler(pool, slog.New(slog.NewTextHandler(io.Discard, nil)), nil, nil, nil, nil, nil)
	t.Cleanup(h.Close)
	url, written, release := heldServer(t, h)
	for i := 0; i < enrollmentFailureLimit-1; i++ {
		h.failures.Failure(loopbackKey)
	}

	conn, _, err := websocket.DefaultDialer.Dial(url, nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer conn.Close()
	if err := conn.WriteJSON(map[string]any{
		"type": "register", "node_name": "never-enrolled-here", "agent_version": "test",
		"auth": map[string]string{"node_secret": "deadbeef"},
	}); err != nil {
		t.Fatalf("write register: %v", err)
	}
	waitWritten(t, written)
	allowed := h.failures.Allow(loopbackKey)
	release()
	if allowed {
		t.Fatal("the refusal was on the wire before it was counted: a peer redialling at once gets a free attempt")
	}
}

// A successful register clears the budget before `registered` is written. Clearing
// it after would wipe failures the peer's next dials spent in between.
func TestRegisterClearsTheBudgetBeforeRegisteredIsWritten(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	h := NewHandler(pool, slog.New(slog.NewTextHandler(io.Discard, nil)), nil, nil, nil, nil, nil)
	t.Cleanup(h.Close)
	url, written, release := heldServer(t, h)

	conn, _, err := websocket.DefaultDialer.Dial(url, nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer conn.Close()
	if err := conn.WriteJSON(map[string]any{
		"type": "register", "node_name": "budget-host", "agent_version": "test",
		"auth": map[string]string{"enrollment_token": testEnrollmentToken},
	}); err != nil {
		t.Fatalf("write register: %v", err)
	}
	waitWritten(t, written)
	// The failures a peer that read `registered` could spend before the server goes on.
	for i := 0; i < enrollmentFailureLimit; i++ {
		h.failures.Failure(loopbackKey)
	}
	release()

	var registered RegisteredMsg
	conn.SetReadDeadline(time.Now().Add(3 * time.Second))
	if err := conn.ReadJSON(&registered); err != nil || registered.Type != "registered" {
		t.Fatalf("reply=%+v err=%v, want registered", registered, err)
	}
	// handleConn adds the connection to the registry after every limiter call it makes.
	deadline := time.Now().Add(5 * time.Second)
	for !h.registry.IsConnected(registered.HostID) {
		if time.Now().After(deadline) {
			t.Fatal("the connection never reached the registry")
		}
		time.Sleep(5 * time.Millisecond)
	}
	if h.failures.Allow(loopbackKey) {
		t.Fatal("failures spent after `registered` was written were wiped by a late Forget")
	}
}

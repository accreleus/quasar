package signal

import (
	"context"
	"encoding/json"
	"errors"
	"net"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/dbtest"
	"github.com/accreleus/quasar/control-plane/internal/origins"
	"github.com/accreleus/quasar/control-plane/internal/session"
)

// Amendment 111 relay rows: protocol/signaling-transport-failed.md §2.2.

const (
	reportFrame = `{"type":"transport_failed","pc":"video","reason":"ice_failed"}`
	probeFrame  = `{"type":"ice","pc":"video","candidate":"registration probe"}`
)

type stampedFrame struct{ attachmentID, msg string }

// stampedAgentSender records each frame for the node with the attachment_id on its envelope.
// With a gate it parks the pump once, at the top of the iteration after the first send, until
// released: there the pump holds no admission, so a takeover can land behind it.
type stampedAgentSender struct {
	frames  chan stampedFrame
	entered chan struct{}
	release chan struct{}
	sent    atomic.Bool
	parked  atomic.Bool
	// inSend runs inside every send, before the frame is recorded: the gap between the pump's
	// current check and the frame being queued for the node.
	inSend func()
}

func newStampedAgentSender(gated bool) *stampedAgentSender {
	s := &stampedAgentSender{frames: make(chan stampedFrame, 16)}
	if gated {
		s.entered, s.release = make(chan struct{}), make(chan struct{})
	}
	return s
}

func (s *stampedAgentSender) SendSignaling(_, _, attachmentID string, innerMsg json.RawMessage) error {
	if s.inSend != nil {
		s.inSend()
	}
	s.frames <- stampedFrame{attachmentID, string(innerMsg)}
	s.sent.Store(true)
	return nil
}

// pumpGate is the Handler.pumpGate hook of a gated sender. Every socket's pump runs it, so it
// must not make a second pump wait for the parked one: no sync.Once.
func (s *stampedAgentSender) pumpGate() {
	if s.sent.Load() && s.parked.CompareAndSwap(false, true) {
		close(s.entered)
		<-s.release
	}
}

func (s *stampedAgentSender) next(t *testing.T) stampedFrame {
	t.Helper()
	select {
	case f := <-s.frames:
		return f
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for a frame to reach the node")
		return stampedFrame{}
	}
}

func newStampedServer(t *testing.T, pool *pgxpool.Pool, agent agentSender) (*httptest.Server, *agentws.RelayBus, *Handler) {
	t.Helper()
	relay := agentws.NewRelayBus(discardLog())
	h := NewHandler(session.NewStore(pool), agentws.NewRegistry(discardLog()), relay, discardLog(),
		origins.NewResolver("", false, nil, discardLog()))
	if agent != nil {
		h.registry = agent
	}
	if gated, ok := agent.(*stampedAgentSender); ok && gated.entered != nil {
		h.pumpGate = gated.pumpGate
	}
	srv := httptest.NewServer(h)
	t.Cleanup(srv.Close)
	return srv, relay, h
}

// attachNext attaches one more socket to a session that already has one, and returns once it
// is the current socket. Probes land on the previous socket until then, so keep delivering.
func attachNext(t *testing.T, srv *httptest.Server, relay *agentws.RelayBus, pool *pgxpool.Pool, sess session.Session) *websocket.Conn {
	t.Helper()
	conn := dialNext(t, srv, pool, sess)
	awaitRegistered(t, relay, sess, conn)
	return conn
}

// dialNext dials one more socket for the session. It returns at the upgrade, before R1.
func dialNext(t *testing.T, srv *httptest.Server, pool *pgxpool.Pool, sess session.Session) *websocket.Conn {
	t.Helper()
	tok, err := session.NewStore(pool).MintSignalingToken(context.Background(), sess.ID, "")
	if err != nil {
		t.Fatalf("mint next token: %v", err)
	}
	conn, _, err := websocket.DefaultDialer.Dial(signalURL(srv, tok.Plaintext), nil)
	if err != nil {
		t.Fatalf("dial next: %v", err)
	}
	t.Cleanup(func() { conn.Close() })
	return conn
}

// awaitRegistered returns once conn has read a probe, which only the current socket gets.
func awaitRegistered(t *testing.T, relay *agentws.RelayBus, sess session.Session, conn *websocket.Conn) {
	t.Helper()
	registered := make(chan struct{})
	go func() {
		conn.SetReadDeadline(time.Now().Add(5 * time.Second))
		if _, _, err := conn.ReadMessage(); err == nil {
			close(registered)
		}
	}()
	for attempt := 0; ; attempt++ {
		_ = relay.Deliver(sess.ID, []byte(probeFrame))
		select {
		case <-registered:
			return
		case <-time.After(20 * time.Millisecond):
			if attempt > 200 {
				t.Fatal("the next socket never registered")
			}
		}
	}
}

// readUntil reads frames until one equals want, failing on a transport_failed before it.
func readUntil(t *testing.T, conn *websocket.Conn, want string) {
	t.Helper()
	for {
		got := readBrowserFrame(t, conn)
		if got == want {
			return
		}
		if strings.Contains(got, "transport_failed") {
			t.Fatalf("a report reached a socket it was not for: %s", got)
		}
	}
}

// R1, R7: every answer carries the id of the socket it came from, and no two sockets of a
// session share one. R9, R10: other frames carry none. R5: the client gets the inner message only.
func TestR7EveryAnswerCarriesItsSocketsAttachmentID(t *testing.T) {
	pool := testDB(t)
	sess, token := seedAssignedSession(t, pool)
	agent := newStampedAgentSender(false)
	srv, relay, _ := newStampedServer(t, pool, agent)

	first := attach(t, srv, relay, sess, token)
	videoAnswer := `{"type":"answer","pc":"video","offer_seq":7,"accepts":["transport_failed"],"sdp":"v=0 video"}`
	writeBrowserFrame(t, first, videoAnswer)
	a := agent.next(t)
	if a.attachmentID == "" || a.msg != videoAnswer {
		t.Fatalf("video answer reached the node as %+v; want an attachment id and the answer verbatim", a)
	}
	writeBrowserFrame(t, first, `{"type":"answer","pc":"audio","sdp":"v=0 audio"}`)
	if got := agent.next(t); got.attachmentID != a.attachmentID {
		t.Fatalf("audio answer carries %q, want the socket's id %q", got.attachmentID, a.attachmentID)
	}
	for _, other := range []string{
		`{"type":"restart_ice","pc":"video"}`,
		`{"type":"ice","pc":"video","candidate":{"candidate":"c"}}`,
	} {
		writeBrowserFrame(t, first, other)
		if got := agent.next(t); got.attachmentID != "" || got.msg != other {
			t.Fatalf("%s reached the node as %+v; want it unstamped", other, got)
		}
	}

	second := attachNext(t, srv, relay, pool, sess)
	writeBrowserFrame(t, second, videoAnswer)
	b := agent.next(t)
	if b.attachmentID == "" || b.attachmentID == a.attachmentID {
		t.Fatalf("second socket's id %q, first socket's %q: want two different ids", b.attachmentID, a.attachmentID)
	}

	relay.DeliverTo(sess.ID, a.attachmentID, []byte(reportFrame)) // R6: the displaced socket's id
	relay.DeliverTo(sess.ID, b.attachmentID, []byte(reportFrame)) // R5
	for {
		got := readBrowserFrame(t, second) // earlier probes may still be queued
		if got == probeFrame {
			continue
		}
		if got != reportFrame {
			t.Fatalf("the current socket read %s, want the report's inner message verbatim", got)
		}
		break
	}
	sentinel := `{"type":"ice","pc":"video","candidate":"sentinel"}`
	if err := relay.Deliver(sess.ID, []byte(sentinel)); err != nil {
		t.Fatal(err)
	}
	if got := readBrowserFrame(t, second); got != sentinel {
		t.Fatalf("read %s after the report, want only the sentinel: the displaced socket's report was delivered", got)
	}
}

// R6: a report queued for a socket that is displaced before the write is dropped. It reaches
// neither that socket nor its successor.
//
// Each round parks the pump right after a send, queues a report for the still-current socket,
// lets a takeover land, and releases. Without the check at the write, the pump writes the
// report in about half the rounds.
func TestR6ReportQueuedForASocketDisplacedBeforeTheWriteIsDropped(t *testing.T) {
	pool := testDB(t)
	for round := 0; round < 12; round++ {
		sess, token := seedAssignedSession(t, pool)
		agent := newStampedAgentSender(true)
		srv, relay, _ := newStampedServer(t, pool, agent)

		first, _, err := websocket.DefaultDialer.Dial(signalURL(srv, token), nil)
		if err != nil {
			t.Fatalf("round %d: dial first: %v", round, err)
		}
		writeBrowserFrame(t, first, `{"type":"answer","pc":"video","accepts":["transport_failed"],"sdp":"v=0"}`)
		select {
		case <-agent.entered:
		case <-time.After(3 * time.Second):
			t.Fatalf("round %d: the answer never reached the node", round)
		}
		id := agent.next(t).attachmentID
		if !relay.Current(sess.ID, id) {
			t.Fatalf("round %d: the first socket is not current", round)
		}
		relay.DeliverTo(sess.ID, id, []byte(reportFrame))

		second := attachNext(t, srv, relay, pool, sess)
		close(agent.release)

		first.SetReadDeadline(time.Now().Add(5 * time.Second))
		for {
			_, frame, err := first.ReadMessage()
			if err != nil {
				var ce *websocket.CloseError
				if !errors.As(err, &ce) || ce.Code != wsCloseTakenOver {
					t.Fatalf("round %d: displaced socket ended with %v, want close %d", round, err, wsCloseTakenOver)
				}
				break
			}
			if strings.Contains(string(frame), "transport_failed") {
				t.Fatalf("round %d: a report was written to a socket displaced before the write", round)
			}
		}
		sentinel := `{"type":"ice","pc":"video","candidate":"sentinel"}`
		if err := relay.Deliver(sess.ID, []byte(sentinel)); err != nil {
			t.Fatal(err)
		}
		readUntil(t, second, sentinel)
		first.Close()
		second.Close()
		srv.Close()
	}
}

// R5, R6: no displacement lands between the pump's current check and its write of an addressed
// frame. The gate sits in that gap: it starts a displacement and gives it a bounded chance to
// finish before the write. Without the admission, the displacement finishes inside the gate.
func TestR5NoDisplacementBetweenTheCurrentCheckAndTheAddressedWrite(t *testing.T) {
	pool := testDB(t)
	sess, token := seedAssignedSession(t, pool)
	agent := newStampedAgentSender(false)
	relay := agentws.NewRelayBus(discardLog())
	relay.DisplaceWait = time.Minute // a slow runner must not fire the abort
	h := NewHandler(session.NewStore(pool), agentws.NewRegistry(discardLog()), relay, discardLog(),
		origins.NewResolver("", false, nil, discardLog()))
	h.registry = agent
	landedInGate := make(chan bool, 1)
	var once sync.Once
	h.addressedWriteGate = func() {
		once.Do(func() {
			landed := make(chan struct{})
			go func() {
				_, _ = relay.RegisterSocket(context.Background(), sess.ID, time.Now().Add(time.Hour), make(chan agentws.RelayFrame, 4), nil)
				close(landed)
			}()
			select {
			case <-landed:
				landedInGate <- true
			case <-time.After(200 * time.Millisecond):
				landedInGate <- false
			}
		})
	}
	srv := httptest.NewServer(h)
	t.Cleanup(srv.Close)

	first := attach(t, srv, relay, sess, token)
	writeBrowserFrame(t, first, `{"type":"answer","pc":"video","accepts":["transport_failed"],"sdp":"v=0"}`)
	if !relay.DeliverTo(sess.ID, agent.next(t).attachmentID, []byte(reportFrame)) {
		t.Fatal("the report for the current socket was not queued")
	}
	select {
	case landed := <-landedInGate:
		if landed {
			t.Fatal("a displacement landed between the current check and the write of an addressed frame")
		}
	case <-time.After(3 * time.Second):
		t.Fatal("the report never reached the addressed-write gate")
	}
	// Admitted while current, so the report is written; the displacement lands after it.
	if got := readBrowserFrame(t, first); got != reportFrame {
		t.Fatalf("the socket read %s, want the report it was admitted to", got)
	}
	if code := awaitClose(t, first); code != wsCloseTakenOver {
		t.Fatalf("close code = %d, want %d", code, wsCloseTakenOver)
	}
}

// R1 keeps its bound behind a stalled addressed write: the later attach waits a moment, then
// closes the old socket's connection so the write fails, and registers. The gate is the
// blocked writer: it returns only once the client has seen its connection dropped. The report
// reaches neither socket. Without the abort the old socket is never dropped.
func TestR1LaterAttachAbortsAStalledAddressedWrite(t *testing.T) {
	pool := testDB(t)
	sess, token := seedAssignedSession(t, pool)
	agent := newStampedAgentSender(false)
	relay := agentws.NewRelayBus(discardLog())
	h := NewHandler(session.NewStore(pool), agentws.NewRegistry(discardLog()), relay, discardLog(),
		origins.NewResolver("", false, nil, discardLog()))
	h.registry = agent
	parked, release := make(chan struct{}), make(chan struct{})
	var once sync.Once
	h.addressedWriteGate = func() {
		once.Do(func() {
			close(parked)
			<-release
		})
	}
	srv := httptest.NewServer(h)
	t.Cleanup(srv.Close)
	unpark := sync.OnceFunc(func() { close(release) })
	t.Cleanup(unpark) // a failed run must not leave the pump parked

	const answer = `{"type":"answer","pc":"video","accepts":["transport_failed"],"sdp":"v=0"}`
	first := attach(t, srv, relay, sess, token)
	writeBrowserFrame(t, first, answer)
	a := agent.next(t).attachmentID
	if !relay.DeliverTo(sess.ID, a, []byte(reportFrame)) {
		t.Fatal("the report for the current socket was not queued")
	}
	select {
	case <-parked:
	case <-time.After(3 * time.Second):
		t.Fatal("the report never reached the addressed-write gate")
	}

	second := dialNext(t, srv, pool, sess)
	first.SetReadDeadline(time.Now().Add(5 * time.Second))
	_, frame, err := first.ReadMessage()
	var timeout net.Error
	var closed *websocket.CloseError
	switch {
	case err == nil:
		t.Fatalf("the old socket read %s, want its connection dropped", frame)
	case errors.As(err, &timeout) && timeout.Timeout():
		t.Fatal("the later attach did not abort the stalled write within its bound")
	case errors.As(err, &closed) && closed.Code != websocket.CloseAbnormalClosure:
		t.Fatalf("the old socket got close %d, want its connection dropped with no close frame", closed.Code)
	}
	unpark() // the blocked write returns, on a closed connection

	awaitRegistered(t, relay, sess, second)
	sentinel := `{"type":"ice","pc":"video","candidate":"sentinel"}`
	if err := relay.Deliver(sess.ID, []byte(sentinel)); err != nil {
		t.Fatal(err)
	}
	readUntil(t, second, sentinel) // fails on a report before the sentinel
	writeBrowserFrame(t, second, answer)
	if b := agent.next(t).attachmentID; b == "" || b == a || !relay.Current(sess.ID, b) {
		t.Fatalf("new socket's id %q (old %q) is not the session's current one", b, a)
	}
}

// R1b: the token consume and the registration share one bound. The consume spends part of it
// behind a held row, the registration then waits behind a stalled addressed write, and the
// socket is closed 4404 when the bound passes, not a whole bound after the consume returned.
// The previous socket stays current and its admitted write completes.
func TestR1bConsumeAndRegistrationShareOneBound(t *testing.T) {
	const bound, consumeHeld = 2 * time.Second, 1200 * time.Millisecond
	pool := testDB(t)
	sess, token := seedAssignedSession(t, pool)
	agent := newStampedAgentSender(false)
	relay := agentws.NewRelayBus(discardLog())
	relay.DisplaceWait = time.Minute // the bound passes before the abort would run
	h := NewHandler(session.NewStore(pool), agentws.NewRegistry(discardLog()), relay, discardLog(),
		origins.NewResolver("", false, nil, discardLog()))
	h.registry = agent
	h.validationTimeout = bound
	parked, release := make(chan struct{}), make(chan struct{})
	var once sync.Once
	h.addressedWriteGate = func() {
		once.Do(func() {
			close(parked)
			<-release
		})
	}
	srv := httptest.NewServer(h)
	t.Cleanup(srv.Close)
	unpark := sync.OnceFunc(func() { close(release) })
	t.Cleanup(unpark) // a failed run must not leave the pump parked

	first := attach(t, srv, relay, sess, token)
	writeBrowserFrame(t, first, `{"type":"answer","pc":"video","accepts":["transport_failed"],"sdp":"v=0"}`)
	a := agent.next(t).attachmentID
	if !relay.DeliverTo(sess.ID, a, []byte(reportFrame)) {
		t.Fatal("the report for the current socket was not queued")
	}
	select {
	case <-parked:
	case <-time.After(3 * time.Second):
		t.Fatal("the report never reached the addressed-write gate")
	}

	// Mint first: the held rows are the session's tokens, the new one among them.
	ctx := context.Background()
	tok, err := session.NewStore(pool).MintSignalingToken(ctx, sess.ID, "")
	must(t, err)
	tx, err := pool.Begin(ctx)
	must(t, err)
	unlock := sync.OnceFunc(func() { _ = tx.Rollback(ctx) })
	t.Cleanup(unlock)
	_, err = tx.Exec(ctx, `SELECT 1 FROM session_tokens WHERE session_id = $1::uuid FOR UPDATE`, sess.ID)
	must(t, err)

	start := time.Now()
	second, _, err := websocket.DefaultDialer.Dial(signalURL(srv, tok.Plaintext), nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	t.Cleanup(func() { second.Close() })
	defer time.AfterFunc(consumeHeld, unlock).Stop() // the consume returns inside the bound

	if code := awaitClose(t, second); code != wsCloseNotFound {
		t.Fatalf("close code = %d, want %d", code, wsCloseNotFound)
	}
	if elapsed := time.Since(start); elapsed >= consumeHeld+bound {
		t.Fatalf("closed after %v: the registration got a bound of its own after the consume (one bound is %v)", elapsed, bound)
	}
	if !relay.Current(sess.ID, a) {
		t.Fatal("the previous socket is no longer current after an attach that gave up")
	}
	unpark()
	if got := readBrowserFrame(t, first); got != reportFrame {
		t.Fatalf("the previous socket read %s, want the report it was admitted to", got)
	}
}

// R1b, the timeout arm: a token consume that passes its bound closes the socket 4404, and the
// frame the client wrote before R1 is discarded, not forwarded.
func TestR1bTokenConsumePastItsBoundCloses4404(t *testing.T) {
	pool := testDB(t)
	sess, token := seedAssignedSession(t, pool)
	agent := newStampedAgentSender(false)
	srv, _, h := newStampedServer(t, pool, agent)
	h.validationTimeout = 300 * time.Millisecond

	// Hold the token row so the consume cannot finish inside the bound.
	ctx := context.Background()
	tx, err := pool.Begin(ctx)
	must(t, err)
	defer tx.Rollback(ctx) //nolint:errcheck
	_, err = tx.Exec(ctx, `SELECT 1 FROM session_tokens WHERE session_id = $1::uuid FOR UPDATE`, sess.ID)
	must(t, err)

	conn, _, err := websocket.DefaultDialer.Dial(signalURL(srv, token), nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer conn.Close()
	writeBrowserFrame(t, conn, `{"type":"answer","pc":"video","sdp":"v=0"}`)

	if code := awaitClose(t, conn); code != wsCloseNotFound {
		t.Fatalf("close code = %d, want %d", code, wsCloseNotFound)
	}
	select {
	case f := <-agent.frames:
		t.Fatalf("a frame written before R1 reached the node: %+v", f)
	default:
	}
}

// R13, the not-connected arm: with the host's connection gone the socket stays attached, and
// closes 4500 when a client frame needs forwarding.
func TestR13HostAwayCloses4500WhenAClientFrameNeedsForwarding(t *testing.T) {
	pool := testDB(t)
	sess, token := seedAssignedSession(t, pool)
	srv, relay, _ := newStampedServer(t, pool, nil) // the real registry, with no host connected

	conn := attach(t, srv, relay, sess, token) // reads a frame: attached and open with the host away
	writeBrowserFrame(t, conn, `{"type":"ice","pc":"video","candidate":{"candidate":"c"}}`)
	if code := awaitClose(t, conn); code != wsCloseRelayUnavail {
		t.Fatalf("close code = %d, want %d", code, wsCloseRelayUnavail)
	}
}

// §4, B2, B3: fields this relay does not know pass both ways byte for byte, and the relay still
// reads the frame's type and pc (R3 sets awaiting, so R8 drops the restart_ice).
func TestFieldsTheRelayDoesNotKnowPassVerbatim(t *testing.T) {
	pool := testDB(t)
	sess, token := seedAssignedSession(t, pool)
	agent := newStampedAgentSender(false)
	srv, relay, _ := newStampedServer(t, pool, agent)
	conn := attach(t, srv, relay, sess, token)

	offer := `{"type":"offer","pc":"video","offer_seq":7,"from_a_later_amendment":{"k":[1,2]},"sdp":"v=0"}`
	if err := relay.Deliver(sess.ID, []byte(offer)); err != nil {
		t.Fatal(err)
	}
	if got := readBrowserFrame(t, conn); got != offer {
		t.Fatalf("client read %s, want the offer verbatim", got)
	}
	writeBrowserFrame(t, conn, `{"type":"restart_ice","pc":"video","from_a_later_amendment":true}`)
	answer := `{"type":"answer","pc":"video","offer_seq":7,"accepts":["transport_failed","a_later_type"],"from_a_later_amendment":{"k":[1,2]},"sdp":"v=0"}`
	writeBrowserFrame(t, conn, answer)
	if got := agent.next(t); got.msg != answer || got.attachmentID == "" {
		t.Fatalf("node received %+v; want the answer verbatim and stamped, with the restart_ice dropped", got)
	}
}

// R6, no current socket: a report still queued when the session ends is dropped by the drain
// that precedes the 4404, not flushed with the node's last frames.
//
// Each round parks the pump right after a send, queues a report, ends the session, and
// releases. Without the check in the drain, the report is written in about half the rounds.
func TestR6ReportQueuedWhenTheSessionEndsIsNotFlushed(t *testing.T) {
	pool := testDB(t)
	for round := 0; round < 12; round++ {
		sess, token := seedAssignedSession(t, pool)
		agent := newStampedAgentSender(true)
		srv, relay, _ := newStampedServer(t, pool, agent)

		conn, _, err := websocket.DefaultDialer.Dial(signalURL(srv, token), nil)
		if err != nil {
			t.Fatalf("round %d: dial: %v", round, err)
		}
		writeBrowserFrame(t, conn, `{"type":"answer","pc":"video","accepts":["transport_failed"],"sdp":"v=0"}`)
		select {
		case <-agent.entered:
		case <-time.After(3 * time.Second):
			t.Fatalf("round %d: the answer never reached the node", round)
		}
		if !relay.DeliverTo(sess.ID, agent.next(t).attachmentID, []byte(reportFrame)) {
			t.Fatalf("round %d: the report for the current socket was not queued", round)
		}
		relay.Forget(sess.ID)
		close(agent.release)

		conn.SetReadDeadline(time.Now().Add(5 * time.Second))
		for {
			_, frame, err := conn.ReadMessage()
			if err != nil {
				var ce *websocket.CloseError
				if !errors.As(err, &ce) || ce.Code != wsCloseNotFound {
					t.Fatalf("round %d: socket ended with %v, want close %d", round, err, wsCloseNotFound)
				}
				break
			}
			if strings.Contains(string(frame), "transport_failed") {
				t.Fatalf("round %d: a report was written after the session ended", round)
			}
		}
		conn.Close()
		srv.Close()
	}
}

// R11: no displacement lands between the pump's current check and the frame being queued for
// the node. inSend is that gap: it starts a displacement and gives it a bounded chance to
// finish. Without the admission around the forward, the displacement finishes inside the send
// and the frame is queued for the node after its socket was displaced.
func TestR11NoDisplacementBetweenTheCurrentCheckAndTheForward(t *testing.T) {
	pool := testDB(t)
	sess, token := seedAssignedSession(t, pool)
	agent := newStampedAgentSender(false)
	srv, relay, _ := newStampedServer(t, pool, agent)
	relay.DisplaceWait = time.Minute // a slow runner must not fire the abort
	landedInSend := make(chan bool, 1)
	var once sync.Once
	agent.inSend = func() {
		once.Do(func() {
			landed := make(chan struct{})
			go func() {
				_, _ = relay.RegisterSocket(context.Background(), sess.ID, time.Now().Add(time.Hour), make(chan agentws.RelayFrame, 4), nil)
				close(landed)
			}()
			select {
			case <-landed:
				landedInSend <- true
			case <-time.After(200 * time.Millisecond):
				landedInSend <- false
			}
		})
	}

	first := attach(t, srv, relay, sess, token)
	frame := `{"type":"ice","pc":"video","candidate":{"candidate":"c"}}`
	writeBrowserFrame(t, first, frame)
	select {
	case landed := <-landedInSend:
		if landed {
			t.Fatal("a displacement landed between the current check and the forward of a client frame")
		}
	case <-time.After(3 * time.Second):
		t.Fatal("the client frame never reached the forward")
	}
	// Forwarded while current; the displacement lands after it.
	if got := agent.next(t); got.msg != frame {
		t.Fatalf("the node received %+v, want the frame its socket forwarded while current", got)
	}
	if code := awaitClose(t, first); code != wsCloseTakenOver {
		t.Fatalf("close code = %d, want %d", code, wsCloseTakenOver)
	}
}

// stalledAddressedWrite attaches a socket and parks its pump inside the write of a report it
// was admitted to, as a client that has stopped reading would. The registration of a later
// attach waits behind that write, and after displaceWait drops the first socket's connection.
// unpark lets the write return.
func stalledAddressedWrite(t *testing.T, pool *pgxpool.Pool, displaceWait time.Duration) (srv *httptest.Server,
	relay *agentws.RelayBus, h *Handler, sess session.Session, first *websocket.Conn, unpark func()) {
	t.Helper()
	sess, token := seedAssignedSession(t, pool)
	agent := newStampedAgentSender(false)
	relay = agentws.NewRelayBus(discardLog())
	relay.DisplaceWait = displaceWait
	h = NewHandler(session.NewStore(pool), agentws.NewRegistry(discardLog()), relay, discardLog(),
		origins.NewResolver("", false, nil, discardLog()))
	h.registry = agent
	h.authSettled = make(chan string, 4)
	parked, release := make(chan struct{}), make(chan struct{})
	var once sync.Once
	h.addressedWriteGate = func() {
		once.Do(func() {
			close(parked)
			<-release
		})
	}
	srv = httptest.NewServer(h)
	t.Cleanup(srv.Close)
	unpark = sync.OnceFunc(func() { close(release) })
	t.Cleanup(unpark) // a failed run must not leave the pump parked

	first = attach(t, srv, relay, sess, token)
	<-h.authSettled // the first socket's consume
	writeBrowserFrame(t, first, `{"type":"answer","pc":"video","accepts":["transport_failed"],"sdp":"v=0"}`)
	if !relay.DeliverTo(sess.ID, agent.next(t).attachmentID, []byte(reportFrame)) {
		t.Fatal("the report for the current socket was not queued")
	}
	select {
	case <-parked:
	case <-time.After(3 * time.Second):
		t.Fatal("the report never reached the addressed-write gate")
	}
	return srv, relay, h, sess, first, unpark
}

// endSession ends a session as the coordinator does: the terminal state is stored, and only
// then is the bus told to forget it.
func endSession(t *testing.T, pool *pgxpool.Pool, relay *agentws.RelayBus, sess session.Session) {
	t.Helper()
	store := session.NewStore(pool)
	for _, st := range []session.State{
		session.StateStarting, session.StateRunning, session.StateStopping, session.StateStopped,
	} {
		if _, err := store.Transition(context.Background(), sess.ID, st, nil, nil); err != nil {
			t.Fatalf("transition to %s: %v", st, err)
		}
	}
	relay.Forget(sess.ID)
}

// A socket whose session ended between its token consume and its registration is closed 4404.
// The consume sees a live session; the registration then waits behind a stalled write while
// the session ends, and lands on a session the bus has already forgotten. Without the read
// after registering, that socket stays open and hears nothing.
func TestSocketRegisteredAfterTheSessionEndedCloses4404(t *testing.T) {
	pool := testDB(t)
	srv, relay, h, sess, _, unpark := stalledAddressedWrite(t, pool, time.Minute)

	second := dialNext(t, srv, pool, sess)
	select {
	case <-h.authSettled: // consumed against a live session; it registers next
	case <-time.After(3 * time.Second):
		t.Fatal("the second socket's token was never consumed")
	}
	endSession(t, pool, relay, sess)
	unpark()

	if code := awaitClose(t, second); code != wsCloseNotFound {
		t.Fatalf("close code = %d, want %d", code, wsCloseNotFound)
	}
}

// Ending a session never waits for a client's socket, so a report admitted to its socket
// before the session ended is written just after, and the 4404 follows it on that socket.
// RelayBus.WhileCurrent says why the contract allows that order.
func TestReportAdmittedBeforeTheSessionEndedPrecedesIts4404(t *testing.T) {
	pool := testDB(t)
	_, relay, _, sess, first, unpark := stalledAddressedWrite(t, pool, time.Minute)

	forgot := make(chan struct{})
	go func() {
		relay.Forget(sess.ID)
		close(forgot)
	}()
	select {
	case <-forgot:
	case <-time.After(2 * time.Second):
		t.Fatal("ending the session waited for a write stalled on a client's socket")
	}
	unpark()

	if got := readBrowserFrame(t, first); got != reportFrame {
		t.Fatalf("the socket read %s, want the report it was admitted to", got)
	}
	if code := awaitClose(t, first); code != wsCloseNotFound {
		t.Fatalf("close code = %d, want %d", code, wsCloseNotFound)
	}
}

// awaitDropped returns once the socket's connection is dropped with no close frame: the abort
// a later attach runs from inside its wait to register. From then on that attach has consumed
// its token and registers as soon as the stalled write returns.
func awaitDropped(t *testing.T, conn *websocket.Conn) {
	t.Helper()
	conn.SetReadDeadline(time.Now().Add(5 * time.Second))
	_, frame, err := conn.ReadMessage()
	var timeout net.Error
	if err == nil || (errors.As(err, &timeout) && timeout.Timeout()) {
		t.Fatalf("the later attach never aborted the stalled write (read %q, %v)", frame, err)
	}
}

// R1 sends the frames buffered for the session, also to a socket that registers after the
// session ended: the node's `bye`, buffered while no socket was current, is written before
// the 4404. Without the drain in that arm the socket is closed with the `bye` unwritten.
func TestSocketRegisteredAfterTheSessionEndedGetsTheBufferedByeBeforeIts4404(t *testing.T) {
	pool := testDB(t)
	srv, relay, _, sess, first, unpark := stalledAddressedWrite(t, pool, 50*time.Millisecond)

	second := dialNext(t, srv, pool, sess)
	awaitDropped(t, first)
	endSession(t, pool, relay, sess)
	const bye = `{"type":"bye"}`
	if err := relay.Deliver(sess.ID, []byte(bye)); err != nil { // no socket is current: buffered
		t.Fatal(err)
	}
	unpark()

	if got := readBrowserFrame(t, second); got != bye {
		t.Fatalf("the socket read %s, want the buffered bye", got)
	}
	if code := awaitClose(t, second); code != wsCloseNotFound {
		t.Fatalf("close code = %d, want %d", code, wsCloseNotFound)
	}
}

// A failed read of the session after registering keeps the socket: the failure does not say
// the session ended, and the previous socket is already displaced. The handler's own pool is
// closed once the second socket's token is consumed, so only that read fails.
func TestSocketIsKeptWhenTheSessionReadAfterRegisteringFails(t *testing.T) {
	// Two pools over ONE database: the handler's pool is closed mid-test to make its
	// session read fail, while the test's own pool keeps the row readable and mintable.
	pool, url := dbtest.OpenURL(t)
	handlerPool := secondPool(t, url)
	srv, relay, _, sess, first, unpark := stalledAddressedWrite(t, handlerPool, 50*time.Millisecond)

	second := dialNext(t, srv, pool, sess)
	awaitDropped(t, first)
	handlerPool.Close()
	unpark()

	awaitRegistered(t, relay, sess, second) // reads a frame: registered, open and flushing
}

// secondPool opens an independent pool to a database already cloned by dbtest.OpenURL,
// for the one test that needs two pools over one database.
func secondPool(t *testing.T, url string) *pgxpool.Pool {
	t.Helper()
	cfg, err := pgxpool.ParseConfig(url)
	if err != nil {
		t.Fatalf("parse clone url: %v", err)
	}
	cfg.MaxConns = 4
	pool, err := pgxpool.NewWithConfig(context.Background(), cfg)
	if err != nil {
		t.Fatalf("open second pool: %v", err)
	}
	t.Cleanup(pool.Close)
	return pool
}

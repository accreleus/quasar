package signal

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"net/http/httptest"
	"os"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/origins"
	"github.com/accreleus/quasar/control-plane/internal/session"
)

// #526 — attach is explicit takeover, and the loser is TOLD.
//
// Two tabs on one session used to ping-pong forever: the relay displaces the
// incumbent browser channel, the displaced socket closed with
// CloseNormalClosure (1000), and the client could not tell that apart from an
// ordinary hang-up — so it escalated, minted a fresh single-use token,
// re-attached, and displaced the tab that had just displaced it. The fix is a
// close code that only ever means "someone else attached": 4410.
//
// This test is the red/green boundary for the SERVER half. It is DB-gated like
// the rest of this package (TEST_DATABASE_URL); `make test-db` runs it.
func TestDisplacedBrowserGetsTakeoverCloseCode(t *testing.T) {
	pool := testDB(t)
	srv, relay, _ := newTestServerWithRelay(t, pool)
	store := session.NewStore(pool)

	sess, firstToken := seedAssignedSession(t, pool)

	// Tab 1 attaches and stays attached.
	first, _, err := websocket.DefaultDialer.Dial(signalURL(srv, firstToken), nil)
	if err != nil {
		t.Fatalf("dial first: %v", err)
	}
	defer first.Close()

	// Dial returning only means the upgrade finished — the handler still has
	// the token consume (DB roundtrips) ahead of it before it reaches
	// relay.RegisterSocket. The last mint wins, so if tab 2 registered first,
	// tab 1 would be refused instead of displaced: the same 4410, but not what
	// this test is about. Observe tab 1's registration before creating tab 2: a
	// frame delivered on the agent leg reaches the browser socket only after it
	// (buffered frames flush immediately after it).
	if err := relay.Deliver(sess.ID, []byte(`{"type":"ice","pc":"video","candidate":"registration probe"}`)); err != nil {
		t.Fatalf("deliver registration probe: %v", err)
	}
	if frame := readBrowserFrame(t, first); frame == "" {
		t.Fatalf("empty registration probe frame")
	}

	// Tab 2 mints its own (independently single-use) token and attaches. This is
	// exactly the #524 resume path: the mint succeeds, so the second attach is
	// legitimate as far as the token store is concerned.
	second, err := store.MintSignalingToken(context.Background(), sess.ID, "")
	if err != nil {
		t.Fatalf("mint second token: %v", err)
	}
	secondConn, _, err := websocket.DefaultDialer.Dial(signalURL(srv, second.Plaintext), nil)
	if err != nil {
		t.Fatalf("dial second: %v", err)
	}
	defer secondConn.Close()

	// Tab 1 must be closed with the takeover code — not 1000, which is what let
	// it mistake a takeover for a blip worth recovering from.
	first.SetReadDeadline(time.Now().Add(5 * time.Second))
	for {
		if _, _, err := first.ReadMessage(); err != nil {
			var ce *websocket.CloseError
			if !errors.As(err, &ce) {
				t.Fatalf("first socket ended with a non-close error: %v", err)
			}
			if ce.Code != wsCloseTakenOver {
				t.Fatalf("displaced socket close code = %d, want %d (taken over)", ce.Code, wsCloseTakenOver)
			}
			// The handler's reader is still parked on this socket: it must end in order all the same (#1879).
			if n, err := first.NetConn().Read(make([]byte, 1)); n != 0 || err != io.EOF {
				t.Fatalf("read after the close frame = %d, %v; want EOF", n, err)
			}
			return
		}
	}
}

// A socket displaced while client frames wait unread still ends with 4410 and a clean end of the
// connection, not a reset (#1888). The pump is parked, so most of these 35 KiB are still in the
// kernel at the takeover. The client never answers the close, so the end comes at closeAnswerWait.
func TestDisplacedSocketWithClientFramesWaitingClosesWithoutAReset(t *testing.T) {
	pool := testDB(t)
	sess, token := seedAssignedSession(t, pool)
	agent := newStampedAgentSender(true)
	srv, relay, _ := newStampedServer(t, pool, agent)

	conn, _, err := websocket.DefaultDialer.Dial(signalURL(srv, token), nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer conn.Close()
	// No close reply: a write after a reset would take the error this test reads.
	conn.SetCloseHandler(func(int, string) error { return nil })
	writeBrowserFrame(t, conn, `{"type":"ice","pc":"video","candidate":"forwarded"}`)
	select {
	case <-agent.entered:
	case <-time.After(3 * time.Second):
		t.Fatal("the first frame never reached the node")
	}
	waiting := `{"type":"ice","pc":"video","candidate":"` + strings.Repeat("x", 2<<10) + `"}`
	for range 16 {
		writeBrowserFrame(t, conn, waiting)
	}
	// The bus, not a second client: a client's registration probes could precede the 4410 here.
	_, err = relay.RegisterSocket(context.Background(), sess.ID, time.Now().Add(time.Hour),
		make(chan agentws.RelayFrame, 1), nil)
	must(t, err)
	writeBrowserFrame(t, conn, waiting)
	close(agent.release)

	requireOrderlyClose(t, conn, wsCloseTakenOver)
	if got := len(agent.frames); got != 1 {
		t.Fatalf("%d frames reached the node, want only the one sent before the takeover", got)
	}
}

// The takeover code must stay distinct from every other code the handler can
// send: the client's whole no-escalate decision keys on it, so a collision
// would silently re-enable the loop for one of the other outcomes.
func TestTakeoverCloseCodeIsDistinct(t *testing.T) {
	codes := map[int]string{
		wsCloseTokenInvalid: "token invalid",
		wsCloseNotFound:     "not found",
		wsCloseNotAssigned:  "not assigned",
		wsCloseRelayUnavail: "relay unavailable",
	}
	if name, clash := codes[wsCloseTakenOver]; clash {
		t.Fatalf("wsCloseTakenOver (%d) collides with %s", wsCloseTakenOver, name)
	}
	if wsCloseTakenOver < 4000 || wsCloseTakenOver > 4999 {
		t.Fatalf("wsCloseTakenOver (%d) is outside the application close-code range", wsCloseTakenOver)
	}
}

// gatedAgentSender parks the handler's pump once, at the top of the iteration after its first
// send, until released, so a test can pile a second frame and a takeover up behind the pump.
// Parked inside the send the pump would hold its socket's admission, and no takeover could land.
type gatedAgentSender struct {
	frames  chan []byte
	entered chan struct{}
	release chan struct{}
	sent    atomic.Bool
	parked  atomic.Bool
}

func (g *gatedAgentSender) SendSignaling(_, _, _ string, innerMsg json.RawMessage) error {
	g.frames <- append([]byte(nil), innerMsg...)
	g.sent.Store(true)
	return nil
}

// pumpGate is the Handler.pumpGate hook. Every socket's pump runs it, so it must not make a
// second pump wait for the parked one: no sync.Once.
func (g *gatedAgentSender) pumpGate() {
	if g.sent.Load() && g.parked.CompareAndSwap(false, true) {
		close(g.entered)
		<-g.release
	}
}

// #535 — a displaced socket forwards nothing it had already read.
//
// The pump selects on the browser's next frame and on the takeover together,
// and Go picks at random when both are ready. A frame from the displaced tab
// that wins that draw reaches the agent after the new tab attached: an answer
// there is applied to the transport the agent built for the new tab.
//
// Each round parks the pump right after a send, lets a second frame and a
// takeover arrive behind it, and releases. Unfixed, the second frame is
// forwarded in about half the rounds.
func TestDisplacedSocketForwardsNothingItHadAlreadyRead(t *testing.T) {
	pool := testDB(t)
	store := session.NewStore(pool)

	for round := 0; round < 12; round++ {
		sess, firstToken := seedAssignedSession(t, pool)
		relay := agentws.NewRelayBus(discardLog())
		h := NewHandler(store, agentws.NewRegistry(discardLog()), relay, discardLog(),
			origins.NewResolver("", false, nil, discardLog()))
		agent := &gatedAgentSender{
			frames:  make(chan []byte, 4),
			entered: make(chan struct{}),
			release: make(chan struct{}),
		}
		h.registry = agent
		h.pumpGate = agent.pumpGate
		srv := httptest.NewServer(h)

		first, _, err := websocket.DefaultDialer.Dial(signalURL(srv, firstToken), nil)
		if err != nil {
			t.Fatalf("round %d: dial first: %v", round, err)
		}
		writeBrowserFrame(t, first, `{"type":"ice","pc":"video","candidate":{"candidate":"first"}}`)
		select {
		case <-agent.entered:
		case <-time.After(3 * time.Second):
			t.Fatalf("round %d: the first frame never reached the agent", round)
		}
		// Read by the handler's reader while the pump is parked after the send.
		writeBrowserFrame(t, first, `{"type":"answer","pc":"video","sdp":"v=0 stale"}`)
		time.Sleep(50 * time.Millisecond)

		second, err := store.MintSignalingToken(context.Background(), sess.ID, "")
		if err != nil {
			t.Fatalf("round %d: mint second token: %v", round, err)
		}
		secondConn, _, err := websocket.DefaultDialer.Dial(signalURL(srv, second.Plaintext), nil)
		if err != nil {
			t.Fatalf("round %d: dial second: %v", round, err)
		}
		// A probe reaches the second socket only once it is registered, which is
		// what displaces the first. Until then probes go to the first socket's
		// queue, so keep delivering.
		registered := make(chan struct{})
		go func() {
			secondConn.SetReadDeadline(time.Now().Add(5 * time.Second))
			if _, _, err := secondConn.ReadMessage(); err == nil {
				close(registered)
			}
		}()
		for attempt := 0; ; attempt++ {
			_ = relay.Deliver(sess.ID, []byte(`{"type":"ice","pc":"video","candidate":"registration probe"}`))
			select {
			case <-registered:
			case <-time.After(20 * time.Millisecond):
				if attempt > 200 {
					t.Fatalf("round %d: the second socket never registered", round)
				}
				continue
			}
			break
		}

		close(agent.release)
		first.SetReadDeadline(time.Now().Add(5 * time.Second))
		for {
			if _, _, err := first.ReadMessage(); err != nil {
				var ce *websocket.CloseError
				if !errors.As(err, &ce) || ce.Code != wsCloseTakenOver {
					t.Fatalf("round %d: displaced socket ended with %v, want close %d", round, err, wsCloseTakenOver)
				}
				break
			}
		}
		if got := len(agent.frames); got != 1 {
			t.Fatalf("round %d: %d frames reached the agent, want only the one sent before the takeover", round, got)
		}
		first.Close()
		secondConn.Close()
		srv.Close()
	}
}

// A WebTransport client taking the session over reaches this socket as an agent error frame
// (agent-api.md §Signaling relay): the browser gets it, then the same 4410 as a later attach.
func TestAgentTakenOverErrorClosesWith4410(t *testing.T) {
	pool := testDB(t)
	srv, relay, _ := newTestServerWithRelay(t, pool)
	sess, token := seedAssignedSession(t, pool)

	conn, _, err := websocket.DefaultDialer.Dial(signalURL(srv, token), nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer conn.Close()
	if err := relay.Deliver(sess.ID, []byte(`{"type":"ice","pc":"video","candidate":"registration probe"}`)); err != nil {
		t.Fatal(err)
	}
	readBrowserFrame(t, conn)

	// The frame the node agent sends, pinned on its side by
	// signaling::tests::taken_over_is_the_frame_the_control_plane_is_tested_with.
	raw, err := os.ReadFile("../../../testdata/signaling/taken_over.json")
	if err != nil {
		t.Fatal(err)
	}
	taken := strings.TrimSpace(string(raw))
	if err := relay.Deliver(sess.ID, []byte(taken)); err != nil {
		t.Fatal(err)
	}
	if got := readBrowserFrame(t, conn); got != taken {
		t.Errorf("relayed frame = %q, want the agent's error verbatim", got)
	}
	conn.SetReadDeadline(time.Now().Add(5 * time.Second))
	_, _, err = conn.ReadMessage()
	var ce *websocket.CloseError
	if !errors.As(err, &ce) || ce.Code != wsCloseTakenOver {
		t.Fatalf("after the error: %v, want close %d", err, wsCloseTakenOver)
	}
}

// A taken_over error that lands while the attach-time flush is still writing
// buffered frames must close with 4410 too: the flush never reaches the pump.
// The buffered frames are large enough that the flush stays blocked in a write
// until the client reads on, so the error is queued behind it deterministically.
func TestTakenOverErrorDuringTheAttachFlushClosesWith4410(t *testing.T) {
	pool := testDB(t)
	srv, relay, _ := newTestServerWithRelay(t, pool)
	sess, token := seedAssignedSession(t, pool)

	big := `{"type":"ice","pc":"video","candidate":"` + strings.Repeat("x", 64<<10) + `"}`
	for i := 0; i < 254; i++ {
		if err := relay.Deliver(sess.ID, []byte(big)); err != nil {
			t.Fatalf("buffer frame %d: %v", i, err)
		}
	}
	conn, _, err := websocket.DefaultDialer.Dial(signalURL(srv, token), nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer conn.Close()

	// The first buffered frame arrives only after Register, with the rest of the flush pending.
	conn.SetReadDeadline(time.Now().Add(10 * time.Second))
	if _, _, err := conn.ReadMessage(); err != nil {
		t.Fatalf("read first buffered frame: %v", err)
	}
	if err := relay.Deliver(sess.ID, []byte(`{"type":"error","code":"taken_over","message":"taken over by a webtransport client"}`)); err != nil {
		t.Fatal(err)
	}
	// Queued behind the error: it must not reach the browser.
	if err := relay.Deliver(sess.ID, []byte(`{"type":"ice","pc":"video","candidate":"behind the error"}`)); err != nil {
		t.Fatal(err)
	}
	for {
		_, frame, err := conn.ReadMessage()
		if err == nil {
			if strings.Contains(string(frame), "behind the error") {
				t.Fatalf("a frame queued behind taken_over reached the browser")
			}
			continue
		}
		var ce *websocket.CloseError
		if !errors.As(err, &ce) || ce.Code != wsCloseTakenOver {
			t.Fatalf("socket ended with %v, want close %d", err, wsCloseTakenOver)
		}
		return
	}
}

// Any other agent error leaves the socket open.
func TestOtherAgentErrorsDoNotClose(t *testing.T) {
	for _, f := range []string{
		`{"type":"error","code":"other","message":"x"}`, `{"type":"ice"}`, `not json`,
		`{"type":"offer","code":"taken_over"}`,
		// Member names in another letter case are not the members a client reads.
		`{"Type":"error","code":"taken_over"}`, `{"type":"error","Code":"taken_over"}`,
	} {
		if isTakenOverError([]byte(f)) {
			t.Errorf("isTakenOverError(%s) = true", f)
		}
	}
	// A case variant beside the real member does not hide it.
	for _, f := range []string{
		`{"type":"error","code":"taken_over","Code":"other"}`,
		`{"type":"error","Type":"ice","code":"taken_over"}`,
	} {
		if !isTakenOverError([]byte(f)) {
			t.Errorf("isTakenOverError(%s) = false", f)
		}
	}
}

// setMintedAt moves a token's place in its session's mint order.
func setMintedAt(t *testing.T, pool *pgxpool.Pool, tokenPlain, interval string) {
	t.Helper()
	sum := sha256.Sum256([]byte(tokenPlain))
	tag, err := pool.Exec(context.Background(),
		`UPDATE session_tokens SET created_at = now() + $2::interval WHERE token_hash = $1`,
		hex.EncodeToString(sum[:]), interval)
	must(t, err)
	if tag.RowsAffected() != 1 {
		t.Fatalf("moved %d tokens, want 1", tag.RowsAffected())
	}
}

// R1c: an attach that lands after one with a later token is closed 4410 with no host frame, its
// client frames never reach the node, and the current socket keeps receiving host frames.
func TestR1cAnAttachWithAnEarlierTokenIsRefused(t *testing.T) {
	pool := testDB(t)
	sess, firstToken := seedAssignedSession(t, pool)
	agent := newStampedAgentSender(false)
	srv, relay, _ := newStampedServer(t, pool, agent)

	second := attachNext(t, srv, relay, pool, sess)

	first, _, err := websocket.DefaultDialer.Dial(signalURL(srv, firstToken), nil)
	if err != nil {
		t.Fatalf("dial with the first token: %v", err)
	}
	defer first.Close()
	writeBrowserFrame(t, first, `{"type":"answer","pc":"video","sdp":"v=0 refused"}`)
	first.SetReadDeadline(time.Now().Add(5 * time.Second))
	_, frame, err := first.ReadMessage()
	var ce *websocket.CloseError
	if !errors.As(err, &ce) || ce.Code != wsCloseTakenOver {
		t.Fatalf("the refused socket read %q, %v; want close %d and nothing before it", frame, err, wsCloseTakenOver)
	}

	const next = `{"type":"ice","pc":"video","candidate":"after the refusal"}`
	if err := relay.Deliver(sess.ID, []byte(next)); err != nil {
		t.Fatal(err)
	}
	readUntil(t, second, next)
	const answer = `{"type":"answer","pc":"video","sdp":"v=0 current"}`
	writeBrowserFrame(t, second, answer)
	if got := agent.next(t); got.msg != answer {
		t.Fatalf("the node received %s, want only the current socket's answer", got.msg)
	}
}

// R1c: the relay never cuts short a write to the current socket for an attach it refuses.
func TestR1cARefusedAttachDoesNotAbortAStalledAddressedWrite(t *testing.T) {
	pool := testDB(t)
	srv, _, _, sess, first, unpark := stalledAddressedWrite(t, pool, 50*time.Millisecond)

	tok, err := session.NewStore(pool).MintSignalingToken(context.Background(), sess.ID, "")
	must(t, err)
	setMintedAt(t, pool, tok.Plaintext, "-1 hour")
	refused, _, err := websocket.DefaultDialer.Dial(signalURL(srv, tok.Plaintext), nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer refused.Close()
	if code := awaitClose(t, refused); code != wsCloseTakenOver {
		t.Fatalf("close code = %d, want %d", code, wsCloseTakenOver)
	}

	unpark()
	if got := readBrowserFrame(t, first); got != reportFrame {
		t.Fatalf("the current socket read %s, want the report it was admitted to", got)
	}
}

// The mint order survives a clock that stepped back: with the current socket's token minted an
// hour in the future, the next mint is still later and its attach displaces that socket.
func TestAMintAfterTheClockSteppedBackStillWins(t *testing.T) {
	pool := testDB(t)
	sess, token := seedAssignedSession(t, pool)
	srv, relay, _ := newTestServerWithRelay(t, pool)
	setMintedAt(t, pool, token, "1 hour")

	first := attach(t, srv, relay, sess, token)
	second := dialNext(t, srv, pool, sess)
	if code := awaitClose(t, first); code != wsCloseTakenOver {
		t.Fatalf("the earlier socket's close code = %d, want %d", code, wsCloseTakenOver)
	}
	awaitRegistered(t, relay, sess, second)
}

// R1c: a client that sent restart_ice before the relay refused it reads the 4410 and then a
// clean end of the connection. Closing with those bytes unread resets the connection, and a
// reset can destroy a close frame in flight. Loopback delivers the frame first either way, so
// the end of the connection is what tells the two apart.
func TestR1cRefusalWithClientFramesWaitingClosesWithoutAReset(t *testing.T) {
	pool := testDB(t)
	sess, firstToken := seedAssignedSession(t, pool)
	srv, relay, _ := newTestServerWithRelay(t, pool)
	attachNext(t, srv, relay, pool, sess)

	// Hold the consume until the client's frame is waiting on the socket.
	ctx := context.Background()
	tx, err := pool.Begin(ctx)
	must(t, err)
	defer tx.Rollback(ctx) //nolint:errcheck
	_, err = tx.Exec(ctx, `SELECT 1 FROM session_tokens WHERE session_id = $1::uuid FOR UPDATE`, sess.ID)
	must(t, err)
	refused, _, err := websocket.DefaultDialer.Dial(signalURL(srv, firstToken), nil)
	if err != nil {
		t.Fatalf("dial with the first token: %v", err)
	}
	defer refused.Close()
	writeBrowserFrame(t, refused, `{"type":"restart_ice","pc":"video"}`)
	writeBrowserFrame(t, refused, `{"type":"restart_ice","pc":"audio"}`)
	must(t, tx.Rollback(ctx))

	// A reset shows once, on whichever of the close reply and the read after it comes first.
	var replyErr error
	raw := refused.NetConn()
	refused.SetCloseHandler(func(code int, _ string) error {
		// The server's side stays open until this answer: a proxy may end the tunnel with it.
		_ = raw.SetReadDeadline(time.Now().Add(200 * time.Millisecond))
		if _, err := raw.Read(make([]byte, 1)); !errors.Is(err, os.ErrDeadlineExceeded) {
			t.Errorf("before the client's close answer the connection gave %v, want it still open", err)
		}
		replyErr = refused.WriteControl(websocket.CloseMessage, websocket.FormatCloseMessage(code, ""), time.Now().Add(time.Second))
		return nil
	})
	if code := awaitClose(t, refused); code != wsCloseTakenOver {
		t.Fatalf("close code = %d, want %d", code, wsCloseTakenOver)
	}
	if replyErr != nil {
		t.Fatalf("answering the close: %v, want the connection still open", replyErr)
	}
	must(t, raw.SetReadDeadline(time.Now().Add(5*time.Second)))
	if _, err := raw.Read(make([]byte, 1)); !errors.Is(err, io.EOF) {
		t.Fatalf("after the close frame the connection ended with %v, want a clean end", err)
	}
}

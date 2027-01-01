package agentws

import (
	"bytes"
	"fmt"
	"log/slog"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"

	"github.com/gorilla/websocket"
)

// Amendment 111 relay rows over a real agent connection, in the envelope shapes of
// protocol/agent-api.md §Signaling relay.

func sendRaw(t *testing.T, ws *websocket.Conn, envelope string) {
	t.Helper()
	if err := ws.WriteMessage(websocket.TextMessage, []byte(envelope)); err != nil {
		t.Fatal(err)
	}
}

// sentinel proves the agent connection outlived the frames before it: the read loop is
// sequential, so once the sentinel arrives every earlier frame was handled.
func sentinel(t *testing.T, ws *websocket.Conn, sessionID string, ch <-chan RelayFrame, n int) {
	t.Helper()
	want := fmt.Sprintf(`{"type":"ice","pc":"video","candidate":"sentinel %d"}`, n)
	sendRaw(t, ws, fmt.Sprintf(`{"type":"signaling","session_id":%q,"msg":%s}`, sessionID, want))
	got, ok := recv(ch)
	if !ok {
		t.Fatalf("sentinel %d never arrived: the agent connection did not survive", n)
	}
	if got != want {
		t.Fatalf("got %s before sentinel %d: a frame that must be dropped was relayed", got, n)
	}
}

// R2: a transport_failed whose attachment_id is missing or not a non-empty string is dropped.
// It reaches no socket, is not buffered, and fails neither the session nor the connection.
func TestR2ReportWithoutAValidAttachmentIDIsDropped(t *testing.T) {
	t.Parallel()
	ev := &failureEvents{}
	f := newSignalingFixture(t, ev)
	ws, host := f.connect(t, "amend111-r2")
	sess := f.seedSession(t, host)

	bad := []string{
		`{"type":"signaling","session_id":%q,"msg":` + reportFrame + `}`,
		`{"type":"signaling","session_id":%q,"attachment_id":"","msg":` + reportFrame + `}`,
		`{"type":"signaling","session_id":%q,"attachment_id":null,"msg":` + reportFrame + `}`,
		`{"type":"signaling","session_id":%q,"attachment_id":7,"msg":` + reportFrame + `}`,
		`{"type":"signaling","session_id":%q,"attachment_id":{"id":"x"},"msg":` + reportFrame + `}`,
		`{"type":"signaling","session_id":%q,"attachment_id":["x"],"msg":` + reportFrame + `}`,
	}
	// No socket current (R4 would buffer an ordinary frame): nothing may wait for the attach.
	for _, shape := range bad {
		sendRaw(t, ws, fmt.Sprintf(shape, sess))
	}
	ch := make(chan RelayFrame, 8)
	f.h.relay.Register(sess, ch)
	sentinel(t, ws, sess, ch, 0)

	// A socket current (R3 would relay an ordinary frame).
	for i, shape := range bad {
		sendRaw(t, ws, fmt.Sprintf(shape, sess))
		sentinel(t, ws, sess, ch, i+1)
	}
	ev.mu.Lock()
	defer ev.mu.Unlock()
	if ev.failures != 0 {
		t.Fatalf("a dropped report failed the session %d times", ev.failures)
	}
}

// R2 from the wire: a frame that carries `type` or `attachment_id` twice, or in another case,
// is dropped whichever of the two the read loop meets, and the connection survives it.
func TestR2AmbiguousRoutedMemberIsDroppedOnTheWire(t *testing.T) {
	t.Parallel()
	ev := &failureEvents{}
	f := newSignalingFixture(t, ev)
	ws, host := f.connect(t, "amend111-ambiguous")
	sess := f.seedSession(t, host)
	ch := make(chan RelayFrame, 8)
	id := f.h.relay.Register(sess, ch).AttachmentID

	const masked = `{"type":"transport_failed","Type":"ice","pc":"video","reason":"ice_failed"}`
	bad := []string{
		fmt.Sprintf(`{"type":"signaling","session_id":%q,"msg":%s}`, sess, masked),
		fmt.Sprintf(`{"type":"signaling","session_id":%q,"Attachment_ID":%q,"msg":%s}`, sess, id, reportFrame),
		fmt.Sprintf(`{"type":"signaling","session_id":%q,"attachment_id":"","attachment_id":%q,"msg":%s}`, sess, id, reportFrame),
		fmt.Sprintf(`{"type":"signaling","Type":"signaling","session_id":%q,"attachment_id":%q,"msg":%s}`, sess, id, reportFrame),
		fmt.Sprintf(`{"Type":"heartbeat","type":"signaling","session_id":%q,"attachment_id":%q,"msg":%s}`, sess, id, reportFrame),
	}
	for i, frame := range bad {
		sendRaw(t, ws, frame)
		sentinel(t, ws, sess, ch, i)
	}
	ev.mu.Lock()
	defer ev.mu.Unlock()
	if ev.failures != 0 {
		t.Fatalf("a dropped frame failed the session %d times", ev.failures)
	}
}

// R5, R6 from the wire: a report reaches the socket its attachment_id names, as the inner
// message only. Any other id is dropped without failing the session or the connection.
func TestR5R6ReportIsDeliveredByAttachmentID(t *testing.T) {
	t.Parallel()
	ev := &failureEvents{}
	f := newSignalingFixture(t, ev)
	ws, host := f.connect(t, "amend111-r5")
	sess := f.seedSession(t, host)
	report := func(id string) {
		t.Helper()
		sendRaw(t, ws, fmt.Sprintf(`{"type":"signaling","session_id":%q,"attachment_id":%q,"msg":%s}`, sess, id, reportFrame))
	}

	chA := make(chan RelayFrame, 8)
	a := f.h.relay.Register(sess, chA)
	report(a.AttachmentID)
	if got, ok := recv(chA); !ok || got != reportFrame {
		t.Fatalf("report for the current socket = %q, %v; want the inner message verbatim", got, ok)
	}
	report("an id no socket had")
	sentinel(t, ws, sess, chA, 0)

	chB := make(chan RelayFrame, 8)
	b := f.h.relay.Register(sess, chB)
	report(a.AttachmentID) // another socket's id: dropped, not moved to B
	sentinel(t, ws, sess, chB, 1)
	report(b.AttachmentID)
	if got, ok := recv(chB); !ok || got != reportFrame {
		t.Fatalf("report for the new current socket = %q, %v", got, ok)
	}
	silent(t, chA)

	f.h.relay.Unregister(sess, chB)
	report(b.AttachmentID) // no current socket: dropped, never buffered
	chC := make(chan RelayFrame, 8)
	f.h.relay.Register(sess, chC)
	sentinel(t, ws, sess, chC, 2)

	// R6, a full socket queue: the second report is dropped at once. The sentinel rides another
	// session of the same connection, so the full queue is still full when both were handled.
	full := make(chan RelayFrame, 1)
	d := f.h.relay.Register(sess, full)
	other := f.seedSession(t, host)
	chOther := make(chan RelayFrame, 8)
	f.h.relay.Register(other, chOther)
	report(d.AttachmentID)
	report(d.AttachmentID)
	sentinel(t, ws, other, chOther, 3)
	if got, ok := recv(full); !ok || got != reportFrame {
		t.Fatalf("first report on the full queue = %q, %v", got, ok)
	}
	silent(t, full)

	ev.mu.Lock()
	defer ev.mu.Unlock()
	if ev.failures != 0 {
		t.Fatalf("a dropped report failed the session %d times", ev.failures)
	}
}

// R6 for a frame that is not a report: an attachment_id that is not a non-empty string names no
// socket, so the frame is dropped, not relayed or buffered as an ordinary one.
func TestR6FrameWithAnInvalidAttachmentIDIsDropped(t *testing.T) {
	t.Parallel()
	ev := &failureEvents{}
	f := newSignalingFixture(t, ev)
	ws, host := f.connect(t, "amend111-r6-invalid")
	sess := f.seedSession(t, host)
	const offer = `{"type":"offer","pc":"video","offer_seq":1,"sdp":"v=0"}`
	bad := []string{
		`{"type":"signaling","session_id":%q,"attachment_id":"","msg":` + offer + `}`,
		`{"type":"signaling","session_id":%q,"attachment_id":7,"msg":` + offer + `}`,
	}
	for _, shape := range bad { // no socket current
		sendRaw(t, ws, fmt.Sprintf(shape, sess))
	}
	ch := make(chan RelayFrame, 8)
	f.h.relay.Register(sess, ch)
	sentinel(t, ws, sess, ch, 0)
	for i, shape := range bad { // a socket current
		sendRaw(t, ws, fmt.Sprintf(shape, sess))
		sentinel(t, ws, sess, ch, i+1)
	}
	ev.mu.Lock()
	defer ev.mu.Unlock()
	if ev.failures != 0 {
		t.Fatalf("a dropped frame failed the session %d times", ev.failures)
	}
}

// §4: a control plane ignores an envelope field it does not know, and relays the inner
// message byte for byte (offer_seq included).
func TestEnvelopeFieldTheControlPlaneDoesNotKnowIsIgnored(t *testing.T) {
	t.Parallel()
	f := newSignalingFixture(t)
	ws, host := f.connect(t, "amend111-unknown")
	sess := f.seedSession(t, host)
	ch := make(chan RelayFrame, 8)
	f.h.relay.Register(sess, ch)

	offer := `{"type":"offer","pc":"video","offer_seq":7,"from_a_later_amendment":{"a":[1,2]},"sdp":"v=0"}`
	sendRaw(t, ws, fmt.Sprintf(`{"type":"signaling","session_id":%q,"from_a_later_amendment":{"b":true},"msg":%s}`, sess, offer))
	if got, ok := recv(ch); !ok || got != offer {
		t.Fatalf("relayed = %q, %v; want the offer verbatim", got, ok)
	}
}

// syncBuffer is a log sink the test can read while the handler still writes.
type syncBuffer struct {
	mu  sync.Mutex
	buf bytes.Buffer
}

func (b *syncBuffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.Write(p)
}

func (b *syncBuffer) String() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.String()
}

// A report whose attachment_id is the wrong JSON type fails to decode, before R2. Its log line
// is throttled too: a host can loop it.
func TestUndecodableSignalingEnvelopeLogIsThrottled(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	var logs syncBuffer
	log := slog.New(slog.NewTextHandler(&logs, nil))
	h := NewHandler(pool, log, NewRegistry(log), nil, nil, nil, nil)
	t.Cleanup(h.Close)
	srv := httptest.NewServer(h)
	t.Cleanup(srv.Close)
	f := &signalingFixture{h: h, pool: pool, url: "ws" + strings.TrimPrefix(srv.URL, "http")}
	ws, host := f.connect(t, "amend111-undecodable")
	sess := f.seedSession(t, host)
	ch := make(chan RelayFrame, 8)
	f.h.relay.Register(sess, ch)

	for i := 0; i < 50; i++ {
		sendRaw(t, ws, fmt.Sprintf(`{"type":"signaling","session_id":%q,"attachment_id":7,"msg":%s}`, sess, reportFrame))
	}
	sentinel(t, ws, sess, ch, 0)
	if n := strings.Count(logs.String(), "decode signaling envelope failed"); n != 1 {
		t.Fatalf("50 undecodable envelopes logged %d lines, want 1", n)
	}
}

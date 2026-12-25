package agentws

import (
	"fmt"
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

// R5, R6 from the wire: a report reaches the socket its attachment_id names, as the inner
// message only. Any other id is dropped without failing the session or the connection.
func TestR5R6ReportIsDeliveredByAttachmentID(t *testing.T) {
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

	ev.mu.Lock()
	defer ev.mu.Unlock()
	if ev.failures != 0 {
		t.Fatalf("a dropped report failed the session %d times", ev.failures)
	}
}

// §4: a control plane ignores an envelope field it does not know, and relays the inner
// message byte for byte (offer_seq included).
func TestEnvelopeFieldTheControlPlaneDoesNotKnowIsIgnored(t *testing.T) {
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

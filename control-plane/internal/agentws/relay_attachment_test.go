package agentws

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"log/slog"
	"strings"
	"testing"
	"time"
)

// Amendment 111 relay rows: protocol/signaling-transport-failed.md §2.2.

const reportFrame = `{"type":"transport_failed","pc":"video","reason":"ice_failed"}`

func quietBus() *RelayBus {
	return NewRelayBus(slog.New(slog.NewTextHandler(io.Discard, nil)))
}

func empty(t *testing.T, what string, ch <-chan RelayFrame) {
	t.Helper()
	select {
	case f := <-ch:
		t.Fatalf("%s: unexpected frame %s (attachment %q)", what, f.Msg, f.AttachmentID)
	default:
	}
}

// R1: every accepted socket gets an id no other socket of the session has had.
func TestR1EachRegistrationMintsAnAttachmentIDNoOtherSocketHad(t *testing.T) {
	bus := quietBus()
	seen := map[string]bool{}
	for i := 0; i < 64; i++ {
		id := bus.Register("s", make(chan RelayFrame, 1)).AttachmentID
		if id == "" {
			t.Fatalf("registration %d has no attachment id", i)
		}
		if seen[id] {
			t.Fatalf("registration %d reuses attachment id %q within the session", i, id)
		}
		seen[id] = true
	}
}

// R5, R6: an addressed frame goes to the socket its id names while that socket is current.
// Otherwise it is dropped: never buffered, never moved to another socket.
func TestR5R6AddressedFrameReachesOnlyTheCurrentSocketItNames(t *testing.T) {
	bus := quietBus()

	// R6, no current socket: dropped, and R1 flushes nothing that carries an id.
	bus.DeliverTo("s", "nobody", []byte(reportFrame))
	chA := make(chan RelayFrame, 4)
	a := bus.Register("s", chA)
	empty(t, "a report sent while no socket was current was buffered", chA)

	// R5.
	bus.DeliverTo("s", a.AttachmentID, []byte(reportFrame))
	select {
	case f := <-chA:
		if string(f.Msg) != reportFrame || f.AttachmentID != a.AttachmentID {
			t.Fatalf("delivered %s for %q, want the inner message for %q", f.Msg, f.AttachmentID, a.AttachmentID)
		}
	default:
		t.Fatal("a report for the current socket's id was not delivered")
	}

	// R6, an id no socket had.
	bus.DeliverTo("s", "an id no socket had", []byte(reportFrame))
	empty(t, "an id no socket had", chA)

	// R6, another socket's id: A is displaced, and its report is not moved to B.
	chB := make(chan RelayFrame, 4)
	b := bus.Register("s", chB)
	bus.DeliverTo("s", a.AttachmentID, []byte(reportFrame))
	empty(t, "displaced socket", chA)
	empty(t, "a report for the displaced socket moved to its successor", chB)
	if bus.Current("s", a.AttachmentID) || !bus.Current("s", b.AttachmentID) {
		t.Fatal("Current does not follow the displacement")
	}

	// R12: a closed socket's registration is cleared.
	bus.Unregister("s", chB)
	if bus.Current("s", b.AttachmentID) {
		t.Fatal("an unregistered socket is still current")
	}
	bus.DeliverTo("s", b.AttachmentID, []byte(reportFrame))
	chC := make(chan RelayFrame, 4)
	bus.Register("s", chC)
	empty(t, "a report for a closed socket was buffered for the next attach", chC)
}

// R6: a full socket queue drops the addressed frame; DeliverTo never blocks or fails.
func TestR6AddressedFrameIsDroppedWhenTheSocketQueueIsFull(t *testing.T) {
	bus := quietBus()
	ch := make(chan RelayFrame, 1)
	a := bus.Register("s", ch)
	bus.DeliverTo("s", a.AttachmentID, []byte(reportFrame))
	returned := make(chan struct{})
	go func() {
		bus.DeliverTo("s", a.AttachmentID, []byte(reportFrame))
		close(returned)
	}()
	select {
	case <-returned:
	case <-time.After(200 * time.Millisecond):
		t.Fatal("DeliverTo waited on a full socket queue")
	}
	if len(ch) != 1 {
		t.Fatalf("queue holds %d frames, want 1", len(ch))
	}
}

// R7 and §4: the envelope the node receives carries attachment_id when one is given, and the
// inner message byte for byte (accepts and offer_seq pass unchanged).
func TestR7SendSignalingPutsTheAttachmentIDOnTheEnvelope(t *testing.T) {
	r := NewRegistry(slog.New(slog.NewTextHandler(io.Discard, nil)))
	c := newConn("host", nil)
	r.add(c)
	answer := `{"type":"answer","pc":"video","offer_seq":7,"accepts":["transport_failed"],"sdp":"v=0"}`
	for _, tc := range []struct{ id, want string }{
		{"A1", `{"type":"signaling","session_id":"s","attachment_id":"A1","msg":` + answer + `}`},
		{"", `{"type":"signaling","session_id":"s","msg":` + answer + `}`},
	} {
		if err := r.SendSignaling("host", "s", tc.id, json.RawMessage(answer)); err != nil {
			t.Fatal(err)
		}
		if got := string(<-c.out); got != tc.want {
			t.Fatalf("envelope = %s\nwant       %s", got, tc.want)
		}
	}
}

// R13: with the host's connection gone, a frame that needs forwarding gets ErrAgentNotConnected.
func TestR13SendSignalingReportsAHostThatIsAway(t *testing.T) {
	r := NewRegistry(slog.New(slog.NewTextHandler(io.Discard, nil)))
	c := newConn("host", nil)
	r.add(c)
	r.remove(c)
	if err := r.SendSignaling("host", "s", "", json.RawMessage(`{"type":"ice"}`)); err != ErrAgentNotConnected {
		t.Fatalf("err = %v, want ErrAgentNotConnected", err)
	}
}

// R2's drop is logged at most once per window and without the agent-supplied session id: it
// runs before the placement check, so a host can loop it.
func TestR2DropLogIsThrottledAndCarriesNoSessionID(t *testing.T) {
	var buf bytes.Buffer
	log := slog.New(slog.NewTextHandler(&buf, nil))
	h := NewHandler(nil, log, nil, nil, nil, nil, nil)
	t.Cleanup(h.Close)
	o, calls, _ := countingOwners(true, nil, log)
	for i := 0; i < 50; i++ {
		h.relayAgentSignaling(context.Background(), o, "host",
			SignalingEnvelope{SessionID: "agent-chosen-text", Msg: []byte(reportFrame)})
	}
	if n := strings.Count(buf.String(), "relay-report-without-attachment-dropped"); n != 1 {
		t.Fatalf("50 dropped reports logged %d lines, want 1", n)
	}
	if strings.Contains(buf.String(), "agent-chosen-text") {
		t.Fatalf("the unvalidated session id reached the log: %s", buf.String())
	}
	if *calls != 0 {
		t.Fatalf("R2 ran after %d placement lookups, want it first", *calls)
	}
}

// R1 across a control-plane restart: a session outlives the process, so each new process (a new
// RelayBus) must mint ids the previous one did not. A per-process counter would repeat them.
func TestR1AttachmentIDsDoNotRepeatAcrossRelayBuses(t *testing.T) {
	seen := map[string]bool{}
	for bus := 0; bus < 4; bus++ {
		b := quietBus()
		for i := 0; i < 4; i++ {
			id := b.Register("s", make(chan RelayFrame, 1)).AttachmentID
			if seen[id] {
				t.Fatalf("bus %d registration %d repeats attachment id %q of the same session", bus, i, id)
			}
			seen[id] = true
		}
	}
}

// R6's drop is logged at most once per window: a host can loop a stale attachment_id for a
// session it owns. The drop still fails nothing.
func TestR6DropLogIsThrottled(t *testing.T) {
	var buf bytes.Buffer
	log := slog.New(slog.NewTextHandler(&buf, nil))
	ev := &failureEvents{}
	h := NewHandler(nil, log, nil, ev, nil, nil, nil)
	t.Cleanup(h.Close)
	o, _, _ := countingOwners(true, nil, log)
	ch := make(chan RelayFrame, 4)
	h.relay.Register(canonicalSession, ch)
	stale := "an id no socket had"
	for i := 0; i < 50; i++ {
		h.relayAgentSignaling(context.Background(), o, "host",
			SignalingEnvelope{SessionID: canonicalSession, AttachmentID: &stale, Msg: []byte(reportFrame)})
	}
	if n := strings.Count(buf.String(), "relay-addressed-frame-dropped"); n != 1 {
		t.Fatalf("50 dropped frames logged %d lines, want 1", n)
	}
	empty(t, "a frame for a stale id", ch)
	if ev.failures != 0 {
		t.Fatalf("a dropped frame failed the session %d times", ev.failures)
	}
}

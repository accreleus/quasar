package agentws

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"strings"
	"sync"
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

// peekType reads `type` by its exact name, once, at the top level only.
func TestPeekTypeReadsTheExactMemberNameOnce(t *testing.T) {
	for _, tc := range []struct {
		raw            string
		want           string
		ambiguous, bad bool
	}{
		{raw: `{"type":"a"}`, want: "a"},
		{raw: `{"\u0074ype":"a"}`, want: "a"}, // an escaped name is the same name
		{raw: `{"typ":"x","types":"y","msg":{"Type":"n","type":"m","type":"o"}}`},
		{raw: `null`},
		{raw: `{"type":"a","type":"a"}`, ambiguous: true},
		{raw: `{"type":"a","Type":"b"}`, ambiguous: true},
		{raw: `{"TYPE":"a","type":"b"}`, ambiguous: true},
		{raw: `{"type":"a","\u0054ype":"b"}`, ambiguous: true},
		{raw: `{"TYPE":"a"}`, ambiguous: true},
		{raw: `{"type":"a"} x`, bad: true},
		{raw: `{"type":"a"}{"type":"b"}`, bad: true},
		{raw: `[{"type":"a"}]`, bad: true},
		{raw: `{"type":"a",}`, bad: true},
		{raw: `{"type":"a"`, bad: true},
		{raw: `{"type":7}`, bad: true},
		{raw: ``, bad: true},
	} {
		got, err := peekType([]byte(tc.raw))
		if errors.Is(err, errAmbiguousMember) != tc.ambiguous || (err != nil) != (tc.ambiguous || tc.bad) || got != tc.want {
			t.Errorf("peekType(%s) = %q, %v; want %q, ambiguous=%v, bad=%v", tc.raw, got, err, tc.want, tc.ambiguous, tc.bad)
		}
	}
}

// The relay reads `type`, `pc` and `code` as the decoder a frame is relayed to reads them: by
// exact name. A struct decode would also take a name in another letter case, and the last one.
func TestExactStringsMatchesMemberNamesExactly(t *testing.T) {
	for _, tc := range []struct {
		raw        string
		typ, code  string
		notStrings bool
	}{
		{raw: `{"type":"error","code":"c"}`, typ: "error", code: "c"},
		{raw: `{"\u0074ype":"error"}`, typ: "error"}, // an escaped name is the same name
		{raw: `{"Type":"error","CODE":"c"}`},
		{raw: `{"type":"error","code":"c","Type":"ice","Code":"d"}`, typ: "error", code: "c"},
		{raw: `{"type":"a","type":"b"}`, typ: "b"},
		{raw: `{"type":"error","code":null}`, typ: "error"},
		{raw: `null`},
		{raw: `{"type":"error","code":7}`, notStrings: true},
		{raw: `[{"type":"error"}]`, notStrings: true},
		{raw: `{"type":"error"`, notStrings: true},
	} {
		got, ok := ExactStrings([]byte(tc.raw), "type", "code")
		if ok == tc.notStrings || got["type"] != tc.typ || got["code"] != tc.code {
			t.Errorf("ExactStrings(%s) = %v, %v; want type %q, code %q, ok=%v", tc.raw, got, ok, tc.typ, tc.code, !tc.notStrings)
		}
	}
	// A coded error is dropped while no browser is attached; `Code` is not `code`.
	for frame, coded := range map[string]bool{
		`{"type":"error","code":"takeover_abandoned","message":"x"}`:                true,
		`{"type":"error","Code":"takeover_abandoned","message":"x"}`:                false,
		`{"type":"error","code":"takeover_abandoned","Code":"","message":"x"}`:      true,
		`{"type":"ice","Type":"error","code":"takeover_abandoned","candidate":"x"}`: false,
	} {
		if got := isCodedError([]byte(frame)); got != coded {
			t.Errorf("isCodedError(%s) = %v, want %v", frame, got, coded)
		}
	}
}

// R2: a frame that carries `type` or `attachment_id` twice, or in another case, is dropped.
// encoding/json keeps the last case-insensitive match, so it relayed a report with no valid id
// as an ordinary frame, and one with no `attachment_id` member as an addressed one.
func TestR2FrameWithAnAmbiguousRoutedMemberIsDropped(t *testing.T) {
	var buf bytes.Buffer
	log := slog.New(slog.NewTextHandler(&buf, nil))
	ev := &failureEvents{}
	h := NewHandler(nil, log, nil, ev, nil, nil, nil)
	t.Cleanup(h.Close)
	o, _, _ := countingOwners(true, nil, log)
	ch := make(chan RelayFrame, 4)
	id := `"` + h.relay.Register(canonicalSession, ch).AttachmentID + `"`
	sid := `"` + canonicalSession + `"`
	const ice = `{"type":"ice","pc":"video","candidate":"c"}`
	for _, tc := range []struct{ name, frame string }{
		// The report has no attachment_id; the last `type` would make it an ordinary frame.
		{"inner type, another case after it",
			`{"type":"signaling","session_id":` + sid + `,"msg":{"type":"transport_failed","Type":"ice","pc":"video","reason":"ice_failed"}}`},
		{"inner type, twice",
			`{"type":"signaling","session_id":` + sid + `,"msg":{"type":"transport_failed","type":"ice","pc":"video","reason":"ice_failed"}}`},
		{"inner type, another case before it",
			`{"type":"signaling","session_id":` + sid + `,"msg":{"Type":"ice","type":"transport_failed","pc":"video","reason":"ice_failed"}}`},
		// The report has no valid attachment_id member; the last match would address it.
		{"attachment_id, only in another case",
			`{"type":"signaling","session_id":` + sid + `,"Attachment_ID":` + id + `,"msg":` + reportFrame + `}`},
		{"attachment_id, another case after it",
			`{"type":"signaling","session_id":` + sid + `,"attachment_id":"","ATTACHMENT_ID":` + id + `,"msg":` + reportFrame + `}`},
		{"attachment_id, twice",
			`{"type":"signaling","session_id":` + sid + `,"attachment_id":"","attachment_id":` + id + `,"msg":` + reportFrame + `}`},
		{"attachment_id, another case before it",
			`{"type":"signaling","session_id":` + sid + `,"ATTACHMENT_ID":"","attachment_id":` + id + `,"msg":` + reportFrame + `}`},
		// The other envelope members are read the same way.
		{"envelope type, another case",
			`{"type":"signaling","Type":"signaling","session_id":` + sid + `,"attachment_id":` + id + `,"msg":` + reportFrame + `}`},
		{"session_id, another case",
			`{"type":"signaling","session_id":` + sid + `,"Session_ID":` + sid + `,"msg":` + ice + `}`},
		{"msg, another case",
			`{"type":"signaling","session_id":` + sid + `,"Msg":` + reportFrame + `,"msg":` + ice + `}`},
	} {
		h.relaySignalingFrame(context.Background(), o, "host", []byte(tc.frame))
		empty(t, tc.name, ch)
	}

	// A member inside a nested value is not the frame's own, and the frame still relays.
	nested := `{"type":"ice","pc":"video","candidate":{"Type":"host","type":"srflx","attachment_id":1,"Attachment_ID":2}}`
	h.relaySignalingFrame(context.Background(), o, "host",
		[]byte(`{"type":"signaling","session_id":`+sid+`,"msg":`+nested+`}`))
	select {
	case f := <-ch:
		if string(f.Msg) != nested || f.AttachmentID != "" {
			t.Fatalf("relayed %s for %q, want the frame verbatim and unaddressed", f.Msg, f.AttachmentID)
		}
	default:
		t.Fatal("a frame with a nested case-variant member was dropped")
	}

	if n := strings.Count(buf.String(), "agent-frame-ambiguous-member"); n != 1 {
		t.Fatalf("10 dropped frames logged %d lines, want 1", n)
	}
	if strings.Contains(buf.String(), canonicalSession) || strings.Contains(buf.String(), id[1:len(id)-1]) {
		t.Fatalf("an unvalidated id reached the log: %s", buf.String())
	}
	if ev.failures != 0 {
		t.Fatalf("a dropped frame failed the session %d times", ev.failures)
	}
}

// An explicit "attachment_id": null on a frame that is not a report reads as no attachment_id:
// the frame is buffered (R4) or relayed (R3) as an ordinary one. On a report it is R2's drop.
func TestExplicitNullAttachmentIDOnAFrameThatIsNotAReportReadsAsOmitted(t *testing.T) {
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	h := NewHandler(nil, log, nil, &failureEvents{}, nil, nil, nil)
	t.Cleanup(h.Close)
	o, _, _ := countingOwners(true, nil, log)
	const offer = `{"type":"offer","pc":"video","offer_seq":1,"sdp":"v=0"}`
	withNull := func(msg string) []byte {
		return []byte(`{"type":"signaling","session_id":"` + canonicalSession + `","attachment_id":null,"msg":` + msg + `}`)
	}

	h.relaySignalingFrame(context.Background(), o, "host", withNull(offer)) // R4: no socket current
	ch := make(chan RelayFrame, 4)
	h.relay.Register(canonicalSession, ch)
	h.relaySignalingFrame(context.Background(), o, "host", withNull(offer)) // R3
	for _, row := range []string{"R4, flushed at the attach", "R3"} {
		select {
		case f := <-ch:
			if string(f.Msg) != offer || f.AttachmentID != "" {
				t.Fatalf("%s: relayed %s for %q, want the offer verbatim and unaddressed", row, f.Msg, f.AttachmentID)
			}
		default:
			t.Fatalf("%s: the frame was not relayed", row)
		}
	}

	h.relaySignalingFrame(context.Background(), o, "host", withNull(reportFrame))
	empty(t, "a report with a null attachment_id", ch)
}

// R5, R6: a displacement cannot land between the current check and the write of an addressed
// frame. fn is that gap: it starts a displacement and gives it a bounded chance to finish.
// Without the admission in Register, the displacement finishes inside fn.
func TestR5AddressedWriteHoldsOffDisplacement(t *testing.T) {
	bus := quietBus()
	a := bus.Register("s", make(chan RelayFrame, 1))
	registered := make(chan BrowserSignals, 1)
	var landedInside, currentAtWrite bool
	ran := bus.WhileCurrent("s", a.AttachmentID, func() {
		go func() { registered <- bus.Register("s", make(chan RelayFrame, 1)) }()
		select {
		case b := <-registered:
			registered <- b
			landedInside = true
		case <-time.After(200 * time.Millisecond):
		}
		currentAtWrite = bus.Current("s", a.AttachmentID)
	})
	if !ran {
		t.Fatal("the current socket's addressed write was not admitted")
	}
	if landedInside || !currentAtWrite {
		t.Fatalf("a displacement landed between the current check and the write (landed=%v, current at the write=%v)",
			landedInside, currentAtWrite)
	}

	var b BrowserSignals
	select {
	case b = <-registered:
	case <-time.After(3 * time.Second):
		t.Fatal("the displacement never landed after the write returned")
	}
	select {
	case <-a.Displaced:
	default:
		t.Fatal("the previous socket was not told it was displaced")
	}
	if bus.WhileCurrent("s", a.AttachmentID, func() {}) {
		t.Fatal("an addressed write was admitted for a displaced socket")
	}
	if !bus.WhileCurrent("s", b.AttachmentID, func() {}) {
		t.Fatal("the new current socket's addressed write was not admitted")
	}
	bus.Forget("s")
	if bus.WhileCurrent("s", b.AttachmentID, func() {}) {
		t.Fatal("an addressed write was admitted after the session ended")
	}
}

// parkBehindAdmit gives goroutines that have started the time to park on the admitted
// socket's lock. Nothing signals that they have, so this is a hold, well under displaceWait.
const parkBehindAdmit = 100 * time.Millisecond

// Registrations that queue behind an admitted write all land once it returns: one is current
// and every other one was displaced, each exactly once. All but the first to get the lock
// find the registration changed and start again; without that recheck they would displace the
// first socket a second time.
func TestRegistrationsQueuedBehindAnAdmittedWriteAllLand(t *testing.T) {
	bus := quietBus()
	a := bus.Register("s", make(chan RelayFrame, 1))
	const n = 4
	started := make(chan struct{}, n)
	landed := make(chan BrowserSignals, n)
	bus.WhileCurrent("s", a.AttachmentID, func() {
		for i := 0; i < n; i++ {
			go func() {
				started <- struct{}{}
				landed <- bus.Register("s", make(chan RelayFrame, 1))
			}()
		}
		for i := 0; i < n; i++ {
			select {
			case <-started:
			case <-time.After(3 * time.Second):
				t.Error("a registration never started")
				return
			}
		}
		time.Sleep(parkBehindAdmit)
	})
	all := []BrowserSignals{a}
	for i := 0; i < n; i++ {
		select {
		case s := <-landed:
			all = append(all, s)
		case <-time.After(3 * time.Second):
			t.Fatalf("%d of %d registrations landed", i, n)
		}
	}
	current := 0
	for _, s := range all {
		if bus.Current("s", s.AttachmentID) {
			current++
			continue
		}
		select {
		case <-s.Displaced:
		default:
			t.Fatal("a registration is neither current nor displaced")
		}
	}
	if current != 1 {
		t.Fatalf("%d registrations are current, want 1", current)
	}
}

// R1 keeps its bound behind a stalled addressed write: a displacement waits displaceWait, then
// aborts the write and lands. fn is the blocked writer: it returns only once its socket is
// closed. Without the abort, the registration waits for the write itself.
func TestRegisterAbortsAStalledAddressedWriteAndLandsWithinItsBound(t *testing.T) {
	bus := quietBus()
	aborted := make(chan struct{})
	chA := make(chan RelayFrame, 1)
	a, _ := bus.RegisterSocket(context.Background(), "s", time.Time{}, chA, sync.OnceFunc(func() { close(aborted) }))
	parked := make(chan struct{})
	writeErr := make(chan error, 1)
	go func() {
		var err error
		bus.WhileCurrent("s", a.AttachmentID, func() {
			close(parked)
			select {
			case <-aborted:
				err = errors.New("write on a closed connection")
			case <-time.After(10 * time.Second):
			}
		})
		writeErr <- err
	}()
	select {
	case <-parked:
	case <-time.After(3 * time.Second):
		t.Fatal("the addressed write was never admitted")
	}

	chB := make(chan RelayFrame, 1)
	landed := make(chan BrowserSignals, 1)
	go func() { landed <- bus.Register("s", chB) }()
	var b BrowserSignals
	select {
	case b = <-landed:
	case <-time.After(displaceWait + 3*time.Second):
		t.Fatal("the registration did not land within its bound behind a stalled addressed write")
	}
	select {
	case err := <-writeErr:
		if err == nil {
			t.Fatal("the stalled write returned without an error: it was not aborted")
		}
	case <-time.After(3 * time.Second):
		t.Fatal("the stalled write never returned")
	}
	if b.AttachmentID == "" || b.AttachmentID == a.AttachmentID || !bus.Current("s", b.AttachmentID) {
		t.Fatalf("new socket's id %q (old %q) is not the session's current one", b.AttachmentID, a.AttachmentID)
	}
	select {
	case <-a.Displaced:
	default:
		t.Fatal("the previous socket was not told it was displaced")
	}
	empty(t, "the displaced socket", chA)
	empty(t, "the new socket", chB)
}

// A registration that waits behind an admitted write finds the socket it meant to displace
// gone, ended by Forget or closed by Unregister, and lands as the first socket would. The
// socket that left is not told it was displaced.
func TestRegisterWaitingBehindAnAdmittedWriteSurvivesForgetAndUnregister(t *testing.T) {
	for _, tc := range []struct {
		name   string
		remove func(bus *RelayBus, chA chan RelayFrame)
	}{
		{"Forget", func(bus *RelayBus, _ chan RelayFrame) { bus.Forget("s") }},
		{"Unregister", func(bus *RelayBus, chA chan RelayFrame) { bus.Unregister("s", chA) }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			bus := quietBus()
			chA := make(chan RelayFrame, 1)
			a := bus.Register("s", chA)
			started := make(chan struct{})
			landed := make(chan BrowserSignals, 1)
			bus.WhileCurrent("s", a.AttachmentID, func() {
				go func() {
					close(started)
					landed <- bus.Register("s", make(chan RelayFrame, 1))
				}()
				select {
				case <-started:
				case <-time.After(3 * time.Second):
					t.Error("the registration never started")
					return
				}
				time.Sleep(parkBehindAdmit)
				tc.remove(bus, chA)
			})
			var b BrowserSignals
			select {
			case b = <-landed:
			case <-time.After(3 * time.Second):
				t.Fatal("the registration never landed")
			}
			if !bus.Current("s", b.AttachmentID) || !bus.WhileCurrent("s", b.AttachmentID, func() {}) {
				t.Fatal("the new socket is not the session's current one")
			}
			select {
			case <-a.Displaced:
				t.Fatal("a socket that had already left was told it was displaced")
			default:
			}
			select {
			case <-b.Displaced:
				t.Fatal("the new socket was displaced")
			case <-b.Terminal:
				t.Fatal("the new socket was told its session ended")
			default:
			}
		})
	}
}

// R1b: a registration that is still behind a stalled addressed write when its bound passes
// registers nothing. The socket it would have displaced stays current, is not aborted, and its
// admitted write completes.
func TestR1bRegisterGivesUpAtItsBoundAndLeavesThePreviousSocketCurrent(t *testing.T) {
	bus := quietBus()
	bus.DisplaceWait = time.Minute // the bound passes first
	aborted := false
	a, _ := bus.RegisterSocket(context.Background(), "s", time.Time{}, make(chan RelayFrame, 1), func() { aborted = true })
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	type result struct {
		signals BrowserSignals
		err     error
	}
	done := make(chan result, 1)
	ran := bus.WhileCurrent("s", a.AttachmentID, func() {
		started := make(chan struct{})
		go func() {
			close(started)
			s, err := bus.RegisterSocket(ctx, "s", time.Time{}, make(chan RelayFrame, 1), nil)
			done <- result{s, err}
		}()
		select {
		case <-started:
		case <-time.After(3 * time.Second):
			t.Error("the registration never started")
			return
		}
		time.Sleep(parkBehindAdmit)
		cancel() // the bound passes while the write is still admitted
		select {
		case r := <-done:
			if !errors.Is(r.err, context.Canceled) || r.signals.AttachmentID != "" {
				t.Errorf("past its bound the registration returned %+v, %v; want nothing registered and its bound's error", r.signals, r.err)
			}
		case <-time.After(3 * time.Second):
			t.Error("the registration outlived its bound behind the admitted write")
		}
	})
	if !ran || aborted || !bus.Current("s", a.AttachmentID) {
		t.Fatalf("ran=%v aborted=%v current=%v; want the previous socket's write admitted, not aborted, and the socket still current",
			ran, aborted, bus.Current("s", a.AttachmentID))
	}
	select {
	case <-a.Displaced:
		t.Fatal("the previous socket was told it was displaced by a registration that gave up")
	default:
	}

	// A bound that has already passed does not refuse a registration that need not wait.
	if b, err := bus.RegisterSocket(ctx, "s", time.Time{}, make(chan RelayFrame, 1), nil); err != nil || !bus.Current("s", b.AttachmentID) {
		t.Fatal("a registration with nothing to wait for was refused because its bound had passed")
	}
}

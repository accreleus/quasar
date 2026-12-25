package agentws

import (
	"context"
	"crypto/rand"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"sync"
	"time"
)

// relayBufMax is the per-session frame buffer while no browser is registered.
// A dual-PC session can emit >64 frames before the browser connects (one video
// offer + one audio offer plus ICE candidates for every host/bridge address).
// Keep the queue bounded but large enough for the observed 68-frame normal burst.
const relayBufMax = 256

const relayDeliveryTimeout = time.Second

// displaceWait is how long a displacement waits for an addressed write on the socket it
// displaces before it aborts that write. The wait counts against R1's bound
// (protocol/signaling-transport-failed.md §2.2), so it stays short.
const displaceWait = time.Second

// RelayBus routes signaling frames from the agent to the right browser WebSocket
// client, buffering frames that arrive before the browser connects (the agent's
// offer is ready as soon as the pipeline is live — often before the browser WS
// is established). Thread-safe; shared between the agent WS handler (writes) and
// the browser signal handler (reads/registers).
// browserReg is one registered browser channel plus the two signals the bus
// raises against it. At most one is ever closed per registration: displacement
// hands off the old reg, Forget deletes the entry.
type browserReg struct {
	ch           chan<- RelayFrame
	attachmentID string
	mintedAt     time.Time // its token's place in the session's mint order
	displaced    chan struct{}
	terminal     chan struct{}
	// admit is a one-slot lock (send takes it, receive releases it) that serializes this
	// socket's addressed writes and client-frame forwards (WhileCurrent) with its displacement
	// (Register). Lock order: admit, then RelayBus.mu. A holder may be inside a socket write, so
	// nothing may wait for admit while it holds RelayBus.mu or another registration's admit.
	admit chan struct{}
	// abort fails a write in flight on this socket. It must be safe beside that write and
	// safe to call twice. nil: a displacement waits for the write.
	abort func()
}

// lockAdmit takes r.admit for a displacement, or reports false once ctx is done. An addressed
// write that holds it past wait is on a socket whose send buffer has stayed full that long, so
// it is aborted: its report is R6's to drop, and R1 must not wait out the write deadline. A
// client-frame forward holds it only across SendSignaling, which never waits on the host's
// connection.
//
// Accepted trade-off: the aborted socket cannot be written to, so it gets a bare drop (1006),
// not 4410. A live tab reads that as a network drop and may re-attach, the ping-pong 4410
// exists to stop.
func (r browserReg) lockAdmit(ctx context.Context, wait time.Duration) bool {
	select {
	case r.admit <- struct{}{}:
		return true
	default:
	}
	if r.abort != nil {
		t := time.NewTimer(wait)
		defer t.Stop()
		select {
		case r.admit <- struct{}{}:
			return true
		case <-ctx.Done():
			return false
		case <-t.C:
			r.abort()
		}
	}
	select {
	case r.admit <- struct{}{}:
		return true
	case <-ctx.Done():
		return false
	}
}

// RelayFrame is one agent frame queued for a browser socket. AttachmentID is set when the
// node addressed the frame to one socket: that socket must write it inside WhileCurrent.
// semantics: protocol/signaling-transport-failed.md R5, R6
type RelayFrame struct {
	Msg          []byte
	AttachmentID string
}

// BrowserSignals is why a registered signaling socket must tear itself down.
// The socket selects on both channels; each is closed at most once.
type BrowserSignals struct {
	// Displaced closes when a LATER Register call for the same session
	// supersedes this one (#415).
	Displaced <-chan struct{}
	// Terminal closes when Forget evicts this registration because the session
	// ended (#93). Without it the socket was silently deleted and left deaf, so
	// the client learned of the teardown only when its own transport died.
	Terminal <-chan struct{}
	// AttachmentID is this socket's amendment 111 id (R1), never reused within a session.
	AttachmentID string
}

// ErrLaterMintAttached refuses a registration: the session's current socket attached with a
// token minted later. semantics: protocol/signaling-transport-failed.md R1c
var ErrLaterMintAttached = errors.New("the current signaling socket's token was minted later")

type RelayBus struct {
	// DisplaceWait is displaceWait unless a test changes it, before the bus is used.
	DisplaceWait time.Duration

	mu       sync.Mutex
	log      *slog.Logger
	pending  map[string][][]byte   // session_id → buffered frames (no browser yet)
	dropped  map[string]int        // session_id → `ice` frames dropped from a full buffer
	browsers map[string]browserReg // session_id → live browser registration
}

// NewRelayBus builds an empty relay bus.
func NewRelayBus(log *slog.Logger) *RelayBus {
	return &RelayBus{
		DisplaceWait: displaceWait,

		log:      log,
		pending:  make(map[string][][]byte),
		dropped:  make(map[string]int),
		browsers: make(map[string]browserReg),
	}
}

// Register registers ch as the browser's receive channel for a session. Any
// frames buffered while the browser was absent are drained into ch immediately.
//
// It returns a "displaced" signal: closed once (if ever) a LATER Register call
// for the SAME session id supersedes this one — a client reconnect (WiFi→LTE,
// VPN flap) that mints a new signaling token and dials a new socket while the
// old one is still half-open.
//
// #415: before this, Unregister deleted by session id alone, so the OLD
// socket's deferred cleanup (firing up to browserReadTimeout later) deleted
// the NEW socket's channel — the live browser then received zero agent frames
// (no ICE, no renegotiation, no bye), silently, with the session still
// `running`. Mirrors agentws.Registry.add/remove's identity-checked
// displacement for agent connections: the caller (signal/handler.go) selects
// on the returned channel and tears its own connection down immediately on
// displacement, instead of waiting out a read deadline while deaf.
//
// It registers with the zero mint time: equal to every other Register, earlier than any token.
// To displace a socket that attached with a token, use RegisterSocket.
func (b *RelayBus) Register(sessionID string, ch chan<- RelayFrame) BrowserSignals {
	signals, _ := b.RegisterSocket(context.Background(), sessionID, time.Time{}, ch, nil)
	return signals
}

// RegisterSocket is Register with the socket's mint order and R1's bound. An error means it
// registered nothing and the current socket stays: ErrLaterMintAttached if that socket's token
// was minted after mintedAt (on equal times the later registration wins), or ctx's error if ctx
// is done while it still waits for an addressed write on the socket it would displace. abort is
// for this socket's own later displacement: it is called, at most once per displacement, if an
// addressed write here holds one up for DisplaceWait. It must be safe beside the write and safe
// to call twice.
func (b *RelayBus) RegisterSocket(ctx context.Context, sessionID string, mintedAt time.Time, ch chan<- RelayFrame, abort func()) (BrowserSignals, error) {
	// Random, not a counter: a session outlives a control-plane restart, and R1 forbids reuse.
	reg := browserReg{ch: ch, attachmentID: rand.Text(), mintedAt: mintedAt, displaced: make(chan struct{}), terminal: make(chan struct{}),
		admit: make(chan struct{}, 1), abort: abort}
	// R5, R6 (protocol/signaling-transport-failed.md): the displacement waits for an addressed
	// write the previous socket was admitted to, so that write never lands after it. The wait
	// is outside b.mu; if the registration changed meanwhile, start again with the new one.
	var old browserReg
	var hadOld bool
	for {
		b.mu.Lock()
		if old, hadOld = b.browsers[sessionID]; !hadOld {
			break
		}
		b.mu.Unlock()
		// R1c: before lockAdmit, which can abort the current socket's write, and again on every
		// pass, because a later token can register during the wait.
		if old.mintedAt.After(mintedAt) {
			return BrowserSignals{}, ErrLaterMintAttached
		}
		if !old.lockAdmit(ctx, b.DisplaceWait) {
			return BrowserSignals{}, ctx.Err()
		}
		b.mu.Lock()
		if cur, ok := b.browsers[sessionID]; ok && cur.attachmentID == old.attachmentID {
			break
		}
		b.mu.Unlock()
		<-old.admit
	}
	// b.mu is held, and old.admit if there is a previous socket. Its signal closes before the
	// new registration is visible, so a pump that can see the new one already reads displaced.
	if hadOld {
		close(old.displaced)
	}
	b.browsers[sessionID] = reg
	for _, frame := range b.pending[sessionID] {
		select {
		case ch <- RelayFrame{Msg: frame}:
		default:
		}
	}
	delete(b.pending, sessionID)
	dropped := b.takeDroppedLocked(sessionID)
	b.mu.Unlock()
	if hadOld {
		<-old.admit
	}
	b.logDropped(sessionID, dropped)
	return BrowserSignals{Displaced: reg.displaced, Terminal: reg.terminal, AttachmentID: reg.attachmentID}, nil
}

// Unregister drops ch's registration for sessionID iff it is still the
// CURRENT one — a stale connection's deferred Unregister must not evict a
// newer reconnect's channel (#415; mirrors agentws.Registry.remove's identity
// check). A call from an already-displaced connection is a no-op: the
// registration it would have removed is already gone.
func (b *RelayBus) Unregister(sessionID string, ch chan<- RelayFrame) {
	b.mu.Lock()
	dropped := 0
	if reg, ok := b.browsers[sessionID]; ok && reg.ch == ch {
		delete(b.browsers, sessionID)
		delete(b.pending, sessionID)
		dropped = b.takeDroppedLocked(sessionID)
	}
	b.mu.Unlock()
	b.logDropped(sessionID, dropped)
}

// Forget drops every trace of a session from the bus (#402). It is the
// SESSION-TERMINAL eviction path, and it is not the same thing as Unregister:
// Unregister is driven by a browser WebSocket closing, so a session whose
// browser never attached at all — every headless launch, every soak cycle —
// never reaches it, and any agent frame arriving after a browser detaches
// re-creates the pending entry that Unregister just deleted. Without this the
// buffered frames (up to relayBufMax each) are retained for the life of the
// process, one entry per session ever launched.
//
// It also closes the attached browser's BrowserSignals.Terminal, which is what
// turns a session ending into a WS close frame (4404) instead of a bare
// transport close (#93).
//
// Idempotent and safe to call for a session that never relayed anything, which
// is the common case: the coordinator fires it on every terminal transition.
// Takes only b.mu — callers must not hold another lock that could be taken
// under it (the channel close is outside it).
func (b *RelayBus) Forget(sessionID string) {
	b.mu.Lock()
	delete(b.pending, sessionID)
	dropped := b.takeDroppedLocked(sessionID)
	reg, hadBrowser := b.browsers[sessionID]
	delete(b.browsers, sessionID)
	b.mu.Unlock()
	b.logDropped(sessionID, dropped)
	if hadBrowser {
		// #93: tell the still-attached socket, outside the lock. Deleting its
		// registration silently left it deaf until its own transport failed.
		close(reg.terminal)
	}
}

// Deliver routes a raw inner-message frame (the Phase 0 signaling JSON) to the
// browser. If no browser is registered yet the frame is buffered up to
// relayBufMax, except a coded `error`, which is dropped.
//
// A full buffer sheds `ice` before anything else: an incoming `ice` is dropped,
// and any other frame evicts the oldest buffered `ice`. A WebTransport browser
// never attaches, and a host with many addresses trickles hundreds of fallback
// candidates; failing the session on them ended every such stream. Only a
// buffer with no `ice` left to shed rejects a frame with an error.
func (b *RelayBus) Deliver(sessionID string, frame []byte) error {
	b.mu.Lock()
	if reg, ok := b.browsers[sessionID]; ok {
		b.mu.Unlock()
		select {
		case reg.ch <- RelayFrame{Msg: frame}:
			return nil
		case <-time.After(relayDeliveryTimeout):
			return fmt.Errorf("relay browser queue blocked for session %s", sessionID)
		}
	}
	// No browser: a coded host error (amendment 42) is about the socket that was
	// answering, which is gone. Buffered, it would be flushed to the next attach, and
	// photon closes signaling on any error.
	if isCodedError(frame) {
		b.mu.Unlock()
		b.log.Info("relay-coded-error-dropped", "session_id", sessionID)
		return nil
	}
	// No browser yet — buffer.
	if p := b.pending[sessionID]; len(p) >= relayBufMax {
		if msgType, _ := peekType(frame); msgType == "ice" {
			b.dropped[sessionID]++
			b.mu.Unlock()
			return nil
		}
		i := oldestICE(p)
		if i < 0 {
			b.mu.Unlock()
			return fmt.Errorf("relay pending queue full for session %s", sessionID)
		}
		b.pending[sessionID] = append(p[:i], p[i+1:]...)
		b.dropped[sessionID]++
	}
	cp := make([]byte, len(frame))
	copy(cp, frame)
	b.pending[sessionID] = append(b.pending[sessionID], cp)
	b.mu.Unlock()
	return nil
}

// Current reports whether attachmentID names the session's current browser socket.
func (b *RelayBus) Current(sessionID, attachmentID string) bool {
	b.mu.Lock()
	defer b.mu.Unlock()
	reg, ok := b.browsers[sessionID]
	return ok && reg.attachmentID == attachmentID
}

// WhileCurrent runs fn while attachmentID names the session's current browser socket, and
// reports whether it ran. No later Register displaces that socket until fn returns, so fn is
// where an addressed frame is written and where a client frame is queued for the host. fn must
// be bounded and must return once the socket's abort has run: a displacement that has waited
// DisplaceWait aborts the write and then waits for fn, relying on the write's deadline. fn must
// not call Register for the session.
//
// Forget does not wait for fn: its callers must never block on a client's socket. A frame
// admitted before the session ended can therefore be written just after. The contract allows
// it: §2.2 has no row for a session ending, so the socket stays the session's current one until
// it is displaced or closed, and its pump writes the session-ended close only after fn returns.
// The client reads what it would read had the frame left a moment earlier.
// semantics: protocol/signaling-transport-failed.md R5, R6, R11
func (b *RelayBus) WhileCurrent(sessionID, attachmentID string, fn func()) bool {
	b.mu.Lock()
	reg, ok := b.browsers[sessionID]
	b.mu.Unlock()
	if !ok || reg.attachmentID != attachmentID {
		return false
	}
	reg.admit <- struct{}{}
	defer func() { <-reg.admit }()
	if !b.Current(sessionID, attachmentID) {
		return false
	}
	fn()
	return true
}

// CurrentAttachment is the attachment id of the session's current browser socket, "" for none.
func (b *RelayBus) CurrentAttachment(sessionID string) string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.browsers[sessionID].attachmentID
}

// DeliverTo queues a frame the node addressed to one attachment, for that socket only, and
// reports whether it did. It never buffers, never blocks and never fails: any other case drops
// the frame. semantics: protocol/signaling-transport-failed.md R5, R6
func (b *RelayBus) DeliverTo(sessionID, attachmentID string, frame []byte) bool {
	b.mu.Lock()
	defer b.mu.Unlock()
	reg, ok := b.browsers[sessionID]
	if !ok || reg.attachmentID != attachmentID {
		return false
	}
	select {
	case reg.ch <- RelayFrame{Msg: frame, AttachmentID: attachmentID}:
		return true
	default:
		return false
	}
}

// oldestICE is the index of the first buffered `ice` frame, or -1.
func oldestICE(frames [][]byte) int {
	for i, f := range frames {
		if t, _ := peekType(f); t == "ice" {
			return i
		}
	}
	return -1
}

// takeDroppedLocked returns and clears the session's dropped-`ice` count. b.mu held.
func (b *RelayBus) takeDroppedLocked(sessionID string) int {
	n := b.dropped[sessionID]
	delete(b.dropped, sessionID)
	return n
}

// logDropped logs a session's dropped-`ice` total once, when its buffer is discarded.
func (b *RelayBus) logDropped(sessionID string, n int) {
	if n > 0 {
		b.log.Info("relay-ice-dropped", "session_id", sessionID, "count", n)
	}
}

// isCodedError reports whether frame is a host `error` carrying a `code`; the relay
// reads nothing else of the message.
func isCodedError(frame []byte) bool {
	m, _ := ExactStrings(frame, "type", "code")
	return m["type"] == "error" && m["code"] != ""
}

// SendSignaling wraps innerMsg (raw Phase 0 JSON) in a signaling envelope and
// sends it to the agent for the given host. Called by the browser signal handler
// to forward answer/ICE to the node agent. A non-empty attachmentID goes on the envelope.
func (r *Registry) SendSignaling(hostID, sessionID, attachmentID string, innerMsg json.RawMessage) error {
	env := SignalingEnvelope{
		Type:      "signaling",
		SessionID: sessionID,
		Msg:       innerMsg,
	}
	if attachmentID != "" {
		env.AttachmentID = &attachmentID
	}
	frame, err := json.Marshal(env)
	if err != nil {
		return fmt.Errorf("marshal signaling envelope: %w", err)
	}
	c, ok := r.get(hostID)
	if !ok {
		return ErrAgentNotConnected
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.closed {
		return ErrAgentNotConnected
	}
	select {
	case c.out <- frame:
		return nil
	default:
		return ErrSendQueueFull
	}
}

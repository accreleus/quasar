// Package signal implements the P1-D authenticated WebRTC signaling endpoint.
//
// The browser connects to GET /v1/signal?token=<single-use>. The control plane
// validates and atomically consumes the token, then bridges Phase 0 signaling
// messages (offer/answer/ice/bye/error) between the browser WebSocket and the
// node agent via agentws.RelayBus / agentws.Registry. Neither end sees the relay.
//
// WS close codes (per signaling.md P1-D):
//
//	4401  token invalid / expired / already consumed
//	4404  session not found or terminal — at attach, and (#93) mid-session the
//	      moment the session reaches a terminal state
//	4409  session not yet assigned to a host (retry shortly)
//	4410  this attachment was taken over by a later attach, or refused because the
//	      current socket's token was minted later (#526)
//	4500  relay to agent unavailable (host offline, or its inbound queue is
//	      saturated — #93)
//
// 4410 is an additive application close code, not a row in signaling.md's
// frozen table — no shape or meaning changes, and an unaware client lands in
// the "unrecognised code" arm it already had. The signaling.md amendment is a
// sign-off-gated follow-up; 1000 could never express it, being
// indistinguishable from an ordinary hang-up (which is why the displaced tab
// treated it as recoverable and re-minted).
package signal

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net"
	"net/http"
	"sync/atomic"
	"time"
	"unicode/utf8"

	"github.com/gorilla/websocket"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
	"github.com/accreleus/quasar/control-plane/internal/origins"
	"github.com/accreleus/quasar/control-plane/internal/ratelimit"
	"github.com/accreleus/quasar/control-plane/internal/session"
)

const (
	wsCloseTokenInvalid = 4401
	wsCloseNotFound     = 4404
	wsCloseNotAssigned  = 4409
	// wsCloseTakenOver tells a browser that another attach owns this session's
	// signaling (#526). It is terminal by construction: the client
	// must render "taken over elsewhere" and must NOT mint a replacement token,
	// because minting is what makes two tabs evict each other forever.
	wsCloseTakenOver    = 4410
	wsCloseRelayUnavail = 4500

	browserWriteTimeout = 10 * time.Second
	browserReadTimeout  = 120 * time.Second
	browserPingPeriod   = 30 * time.Second
	closeLinger         = time.Second
	// Must be >= agentws relayBufMax so Register can drain every pre-browser
	// signaling frame without its nonblocking send dropping the tail.
	relayBufSize            = 256
	browserReadLimit        = 256 << 10
	closeAnswerWait         = 2 * time.Second
	signalFailureLimit      = 10
	signalFailureTTL        = time.Minute
	signalFailureMaxIPs     = 4096
	signalMaxInFlightIP     = 10
	signalMaxInFlight       = 256
	signalValidationTimeout = 15 * time.Second
)

// The frame-validation rejections, as sentinels: logSafeErr renders the text of
// an error only when this package authored it (see safeErrTexts).
var (
	errNonTextFrame  = errors.New("non-text WebSocket message rejected")
	errFrameTooLarge = errors.New("WebSocket message exceeds browser read limit")
	errFrameNotUTF8  = errors.New("invalid UTF-8 WebSocket text rejected")
	errFrameNotJSON  = errors.New("invalid JSON WebSocket message rejected")
)

// validateBrowserFrame is deliberately small and side-effect free: it is used
// by the socket reader before any relay work and is also the boundary exercised
// by the deterministic fuzz regression. Gorilla enforces browserReadLimit while
// reading, but retain the length check here so callers of this boundary cannot
// accidentally bypass the cap later.
func validateBrowserFrame(messageType int, frame []byte) (int, string, error) {
	if messageType != websocket.TextMessage {
		return websocket.CloseUnsupportedData, "text JSON messages required", errNonTextFrame
	}
	if len(frame) > browserReadLimit {
		return websocket.CloseMessageTooBig, "message too large", errFrameTooLarge
	}
	if !utf8.Valid(frame) {
		return websocket.CloseUnsupportedData, "UTF-8 text required", errFrameNotUTF8
	}
	if !json.Valid(frame) {
		return websocket.CloseUnsupportedData, "valid JSON required", errFrameNotJSON
	}
	if err := inspectClientFrame(frame); err != nil {
		return websocket.CloseUnsupportedData, err.Error(), err
	}
	return 0, "", nil
}

// agentSender is the browser→agent half of the relay: everything this handler
// needs from agentws.Registry. Narrow on purpose — it is also the seam the
// tests use to observe exactly which browser frames reach an agent (the #505
// suppression is invisible from the browser side by construction).
type agentSender interface {
	SendSignaling(hostID, sessionID, attachmentID string, innerMsg json.RawMessage) error
}

// Handler serves GET /v1/signal.
type Handler struct {
	store       *session.Store
	registry    agentSender
	relay       *agentws.RelayBus
	log         *slog.Logger
	failures    *ratelimit.FailureLimiter
	upgrader    websocket.Upgrader
	readTimeout time.Duration
	pingPeriod  time.Duration
	// validationTimeout is the token-consume bound of signaling-transport-failed.md R1b.
	validationTimeout time.Duration

	// resolver owns the allow-list (internal/origins); this handler only
	// enforces. internal/access presents the same instance's Decision, so the
	// diagnostic panel and the socket cannot disagree — they previously did,
	// over whether same-origin comparison includes the port. Never nil:
	// NewHandler panics otherwise.
	resolver *origins.Resolver

	// Test hook (#422): fires best-effort once one handshake's limiter
	// bookkeeping has been applied — the WS upgrade is observable before that
	// bookkeeping runs, so tests cannot infer settled state from Dial
	// returning. nil in production; the send is skipped.
	authSettled chan string

	// Test hook: runs after an addressed frame is admitted and before it is written, inside
	// RelayBus.WhileCurrent. nil in production.
	addressedWriteGate func()

	// Test hook: runs at the top of every pump iteration, where the pump holds no admission.
	// nil in production.
	pumpGate func()

	// trustedProxies is the #438 trusted-proxy policy; nil means "key on the
	// direct peer" (today's behaviour, correct for a direct-LAN deployment).
	trustedProxies []*net.IPNet

	// attach is told which socket is a session's attached client; nil in tests that do not serve it.
	attach attachments
}

// attachments is the session read's view of the relay. semantics: control-api.md §attachment
type attachments interface {
	ClientAttached(sessionID, attachmentID, deviceID string, holder func() string) (detach func())
}

func (h *Handler) WithAttachments(a attachments) *Handler {
	h.attach = a
	return h
}

// WithTrustedProxies configures which direct peers are reverse proxies whose
// X-Forwarded-For may be believed when keying the handshake failure limiter
// (#438). Unset, every browser behind the hardened Caddy overlay shares one
// signaling budget.
func (h *Handler) WithTrustedProxies(nets []*net.IPNet) *Handler {
	h.trustedProxies = nets
	return h
}

// NewHandler builds the signaling handler. The resolver is a required
// parameter, not an option: an optional wiring call was once forgotten and the
// socket silently enforced a different allow-list from the one internal/access
// reported. A nil resolver panics rather than defaulting to anything — a
// private fallback resolver would reintroduce the divergence, and an error
// here would be ignored into the same outcome. Fail loudly, at boot.
func NewHandler(store *session.Store, registry *agentws.Registry, relay *agentws.RelayBus,
	log *slog.Logger, resolver *origins.Resolver) *Handler {
	if resolver == nil {
		panic("signal.NewHandler: a shared *origins.Resolver is required — " +
			"internal/access must present decisions from the SAME instance this handler enforces with")
	}
	h := &Handler{store: store, registry: registry, relay: relay, log: log,
		failures:          ratelimit.NewFailureLimiter(signalFailureLimit, signalFailureTTL, signalFailureMaxIPs),
		readTimeout:       browserReadTimeout,
		pingPeriod:        browserPingPeriod,
		validationTimeout: signalValidationTimeout,
		resolver:          resolver}
	h.upgrader.CheckOrigin = h.originAllowed
	return h
}

// Register wires GET /v1/signal onto mux.
func (h *Handler) Register(mux httpx.Router) {
	mux.HandleFunc("GET /v1/signal", h.ServeHTTP)
}

// notifyAuthSettled is a best-effort, non-blocking test hook — see the
// authSettled field doc. It is a no-op unless a test has set authSettled.
func (h *Handler) notifyAuthSettled(clientIP string) {
	if h.authSettled == nil {
		return
	}
	select {
	case h.authSettled <- clientIP:
	default:
	}
}

func (h *Handler) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if !h.originAllowed(r) {
		http.Error(w, "signaling origin not allowed", http.StatusForbidden)
		return
	}
	clientIP := ratelimit.ClientIP(r, h.trustedProxies)
	if !h.failures.Reserve(clientIP, signalMaxInFlightIP, signalMaxInFlight) {
		http.Error(w, "too many failed signaling handshakes; try again later", http.StatusTooManyRequests)
		return
	}
	token := r.URL.Query().Get("token")
	if token == "" {
		h.failures.Release(clientIP)
		h.failures.Failure(clientIP)
		http.Error(w, "token query parameter required", http.StatusBadRequest)
		return
	}
	conn, err := h.upgrader.Upgrade(w, r, nil)
	if err != nil {
		h.failures.Release(clientIP)
		return
	}
	defer closeAfterPeer(conn, closeLinger)
	conn.SetReadLimit(browserReadLimit)
	// Long-lived WS connections outlive the HTTP request context.
	h.handle(context.Background(), conn, token, clientIP)
}

// closeAfterPeer closes conn without losing the close frame just written. A TCP
// socket closed with unread data answers with a reset, and some systems then
// drop what the client had received but not read: the browser reports 1006, a
// network fault it retries, instead of the code that told it to stop (#1879).
// So stop sending, read what is still coming, and close when the client has
// closed or linger is over. A peer already past its read deadline gets no wait.
// After a close frame, awaitCloseAnswer comes first.
func closeAfterPeer(conn *websocket.Conn, linger time.Duration) {
	defer conn.Close()
	nc := conn.NetConn()
	// *net.TCPConn, or *tls.Conn on the default listener.
	half, ok := nc.(interface{ CloseWrite() error })
	if !ok || half.CloseWrite() != nil {
		return
	}
	// A timer, not a read deadline: the reader goroutine may still move the deadline.
	timer := time.AfterFunc(linger, func() { _ = conn.Close() })
	defer timer.Stop()
	_, _ = io.Copy(io.Discard, nc)
}

// awaitCloseAnswer returns once the client has answered the close frame, its
// connection has failed, or closeAnswerWait is over. Some proxies end the whole
// tunnel on the server's FIN and reset the client's next frame, which can lose
// the close code (#1909), so the FIN must wait for this. The connection allows
// one reader: readEnded says when the socket's reader goroutine has ended. With
// none started it is nil, and the frames are discarded here.
func awaitCloseAnswer(conn *websocket.Conn, readEnded <-chan struct{}) {
	if readEnded == nil {
		ended := make(chan struct{})
		readEnded = ended
		go func() {
			defer close(ended)
			for {
				if _, _, err := conn.NextReader(); err != nil {
					return
				}
			}
		}()
	}
	// A timer, not a read deadline: a pong or the reader goroutine would move the deadline.
	select {
	case <-readEnded:
	case <-time.After(closeAnswerWait):
	}
}

// originAllowed is pure ENFORCEMENT: it asks the shared resolver and acts on
// the verdict. Every rule behind that verdict — precedence, normalization, the
// same-origin exemption, the no-Origin allowance — lives in internal/origins.
func (h *Handler) originAllowed(r *http.Request) bool {
	return h.resolver.Decide(r.Context(), r.Header.Get("Origin"), r.Host).Allowed
}

func (h *Handler) handle(ctx context.Context, conn *websocket.Conn, token, clientIP string) {
	// Closed over by both close paths, so a close line always names its session.
	// Empty until the token resolves.
	var sessionID string
	// Whether this handler sent a close frame, here or in the reader goroutine. Not
	// gorilla's own 1009 and 1002: its reader has ended, and no client acts on them.
	var closeSent atomic.Bool
	// Closed when the reader goroutine ends; nil until it starts.
	var readEnded chan struct{}
	// Deferred first, so it runs last: the relay registration and the attachment are
	// released before the wait.
	defer func() {
		if closeSent.Load() {
			awaitCloseAnswer(conn, readEnded)
		}
	}()
	// #93: every teardown logs at Info with a `reason` naming who closed and why.
	// The failure exits used to log at Debug — invisible under the default
	// LOG_LEVEL=info, which is why the issue had no host-side evidence.
	wsClose := func(code int, msg, reason string) {
		_ = conn.SetWriteDeadline(time.Now().Add(browserWriteTimeout))
		if conn.WriteMessage(websocket.CloseMessage, websocket.FormatCloseMessage(code, msg)) == nil {
			closeSent.Store(true)
		}
		h.log.Info("signaling WS closed by control plane",
			"token", "signal-ws-closed", "reason", reason,
			"session_id", sessionID, "code", code, "detail", msg)
	}
	// The other kind of exit: the transport already failed, so no close frame can
	// reach the client. Same level as wsClose — telling the two apart from the
	// host side is the point. `err` is rendered through logSafeErr because a raw
	// net.OpError string carries the client's address and this line is visible at
	// the default LOG_LEVEL; the raw error stays at Debug.
	// Set by the abort a later attach runs to fail an addressed write stalled on this socket.
	var writeAborted atomic.Bool
	closedNoFrame := func(reason string, err error) {
		if writeAborted.Load() {
			h.log.Info("signaling WS taken over by a later attach, which aborted its stalled write",
				"token", "signal-taken-over", "session_id", sessionID)
		}
		h.log.Info("signaling WS dropped without a close frame",
			"token", "signal-ws-dropped", "reason", reason,
			"session_id", sessionID, "err", logSafeErr(err))
		h.log.Debug("signaling WS drop detail",
			"token", "signal-ws-dropped", "reason", reason,
			"session_id", sessionID, "err", err)
	}

	// --- 1. Validate + atomically consume the token ---
	// R1b (protocol/signaling-transport-failed.md): one bound covers the consume and the
	// registration; past it the socket is closed.
	attachCtx, cancelAttach := context.WithTimeout(ctx, h.validationTimeout)
	defer cancelAttach()
	sess, deviceID, mintedAt, err := h.store.ConsumeSignalingToken(attachCtx, token)
	h.failures.Release(clientIP)
	if errors.Is(err, session.ErrTokenInvalid) {
		// The only outcome that is actual evidence of a bad/guessed
		// credential — count it against the limiter.
		h.failures.Failure(clientIP)
		h.notifyAuthSettled(clientIP)
		wsClose(wsCloseTokenInvalid, "token invalid, expired, or already used", "token-invalid")
		return
	}
	// Every other outcome means the token was not proven invalid — not
	// brute-force evidence. Forget prior failures so a legitimate client is
	// never left rate-limited by an unrelated earlier guess or an infra
	// hiccup (#422: skipping Forget on a generic error left a stale count).
	h.failures.Forget(clientIP)
	h.notifyAuthSettled(clientIP)
	switch {
	case errors.Is(err, session.ErrSessionTerminal):
		wsClose(wsCloseNotFound, "session is terminal", "terminal-at-attach")
		return
	case errors.Is(err, session.ErrSessionNotReady):
		wsClose(wsCloseNotAssigned, "session not yet assigned to a host", "not-assigned")
		return
	case err != nil:
		h.log.Error("consume signaling token", "err", err)
		wsClose(wsCloseNotFound, "internal error", "token-lookup-failed")
		return
	}

	if sess.HostID == nil {
		wsClose(wsCloseNotAssigned, "session has no host", "no-host")
		return
	}
	hostID := *sess.HostID
	sessionID = sess.ID
	h.log.Info("signaling WS established", "session_id", sess.ID, "host_id", hostID)

	// A healthy established session can be completely quiet on the signaling
	// socket after SDP/ICE exchange: media and input flow peer-to-peer. Keep the
	// relay alive with protocol-level Ping/Pong frames so the read deadline is a
	// dead-peer detector, not an unconditional two-minute session lifetime.
	_ = conn.SetReadDeadline(time.Now().Add(h.readTimeout))
	conn.SetPongHandler(func(string) error {
		return conn.SetReadDeadline(time.Now().Add(h.readTimeout))
	})
	ping := time.NewTicker(h.pingPeriod)
	defer ping.Stop()

	// --- 2. Register on relay bus; any buffered agent frames are drained on
	//        register (the offer may already be waiting from pipeline start) ---
	// Twice the buffer: Register can fill one, and a host frame that finds no room while the
	// session is re-read below waits 1 s in Deliver on the host's read loop, then fails the session.
	fromAgent := make(chan agentws.RelayFrame, 2*relayBufSize)
	// The abort lets a later attach fail an addressed write stalled on this socket instead of
	// waiting out browserWriteTimeout; the pump then exits on the failed write.
	signals, err := h.relay.RegisterSocket(attachCtx, sess.ID, mintedAt, fromAgent, func() {
		writeAborted.Store(true)
		_ = conn.Close()
	})
	if errors.Is(err, agentws.ErrLaterMintAttached) {
		// R1c: 4410, not 4404, which would make the client mint again and take the session back.
		wsClose(wsCloseTakenOver, "session attached from another client", "later-mint-attached")
		return
	}
	if err != nil {
		// The token is spent and the previous socket stays current; the client attaches again.
		wsClose(wsCloseNotFound, "internal error", "register-timed-out")
		return
	}
	if h.attach != nil {
		// Off this goroutine: each record waits on a database write, which must hold neither
		// the first offer nor the socket's place in the relay.
		closed := make(chan struct{})
		defer close(closed)
		go func() {
			detach := h.attach.ClientAttached(sess.ID, signals.AttachmentID, deviceID, func() string {
				return h.relay.CurrentAttachment(sess.ID)
			})
			<-closed
			detach()
		}()
	}
	// Deferred last, so it runs before the detach is recorded.
	defer h.relay.Unregister(sess.ID, fromAgent)

	// #505: which PCs have an offer outstanding on THIS socket. See
	// negotiation.go for why the relay tracks it.
	negotiations := newNegotiationState()
	writeToBrowser := func(frame []byte) error {
		negotiations.noteAgentFrame(frame)
		_ = conn.SetWriteDeadline(time.Now().Add(browserWriteTimeout))
		return conn.WriteMessage(websocket.TextMessage, frame)
	}
	// R5, R6 (protocol/signaling-transport-failed.md): an addressed frame is written only while
	// this socket is the session's current one, and the bus holds a displacement off until the
	// write returns. Otherwise the frame is dropped, and wrote is false.
	writeAgentFrame := func(f agentws.RelayFrame) (wrote bool, err error) {
		if f.AttachmentID == "" {
			return true, writeToBrowser(f.Msg)
		}
		wrote = h.relay.WhileCurrent(sess.ID, f.AttachmentID, func() {
			if h.addressedWriteGate != nil {
				h.addressedWriteGate()
			}
			err = writeToBrowser(f.Msg)
		})
		if !wrote {
			h.log.Info("dropped a frame addressed to a socket that is no longer current",
				"token", "signal-addressed-frame-dropped", "session_id", sess.ID)
		}
		return wrote, err
	}

	// #415: a later attach owns this session's signaling — this connection is
	// deaf to agent frames and must tear down now.
	// #526: close with a code the client can act on; 1000 looked like an
	// ordinary hang-up, so the displaced tab re-minted and displaced the
	// displacer, ping-pong forever. The last mint wins and the loser is told it
	// lost. A client's own reconnect also lands here, harmlessly: its old
	// transport is already torn down, so only a still-live socket — a
	// different tab — observes this frame.
	takenOver := func() {
		h.log.Info("signaling WS taken over by a later attach",
			"token", "signal-taken-over", "session_id", sess.ID)
		wsClose(wsCloseTakenOver, "session attached from another client", "taken-over")
	}

	// drainAgentFrames writes every frame the bus has already handed us and
	// returns once the queue is momentarily empty. It stops right after a
	// taken_over error, as the pump does, and reports it: the caller owns the
	// close, because the pump is not the only place such a frame can be written.
	drainAgentFrames := func() (bool, error) {
		for {
			select {
			case f := <-fromAgent:
				wrote, err := writeAgentFrame(f)
				if err != nil {
					return false, err
				}
				if wrote && isTakenOverError(f.Msg) {
					return true, nil
				}
			default:
				return false, nil
			}
		}
	}

	// A session that ended between the consume and the registration was forgotten by the bus
	// before this socket was there to be told. The bus forgets a session only after its
	// terminal state is stored, so a read from here on sees every end the bus will not signal.
	// It must stay ahead of the flush: a client that has read a frame takes a 4404 differently.
	switch cur, err := h.store.Get(attachCtx, sess.ID); {
	case errors.Is(err, session.ErrNotFound) || (err == nil && cur.State.IsTerminal()):
		// R1 sends the frames buffered for the session, and the agent's `bye` is among them.
		if _, err := drainAgentFrames(); err != nil {
			closedNoFrame("buffered-write-failed", err)
			return
		}
		wsClose(wsCloseNotFound, "session is terminal", "terminal-at-register")
		return
	case err != nil:
		// Not evidence that the session ended, and the previous socket is already displaced:
		// the socket stays. R1 was complete at the registration, so its bound does not close
		// this socket even when the read is what ran past it.
		h.log.Error("read session after registering; keeping the socket", "session_id", sess.ID, "err", err)
	}
	cancelAttach()

	// --- 2a. Flush the frames Register just drained, before the browser
	// reader exists (#505 ordering): this makes "was an offer outstanding when
	// the browser's first frame arrived?" a fact rather than Go's uniform
	// select choice between two ready cases — precisely the coin-flip #505 is
	// about.
	taken, err := drainAgentFrames()
	if err != nil {
		closedNoFrame("buffered-write-failed", err)
		return
	}
	// A takeover that lands while the flush is still draining never reaches the
	// pump, which would otherwise leave this socket open.
	if taken {
		takenOver()
		return
	}

	// --- 3. Goroutine: read from browser, validate JSON, forward to agent ---
	type readResult struct {
		frame []byte
		err   error
	}
	browserIn := make(chan readResult, 1)
	// done unblocks the reader if the pump loop exits while the reader is
	// parked on the channel send (#148). The reader then reads on, and every
	// frame is dropped (R11), until the client answers the close or the
	// connection is closed.
	done := make(chan struct{})
	defer close(done)
	readEnded = make(chan struct{})
	go func() {
		defer close(readEnded)
		for {
			conn.SetReadDeadline(time.Now().Add(h.readTimeout))
			messageType, frame, readErr := conn.ReadMessage()
			err := readErr
			if err == nil {
				closeCode, closeMessage, validationErr := validateBrowserFrame(messageType, frame)
				if validationErr != nil {
					// Before the write: the pump can fail on the sent close, and exit, at once.
					closeSent.Store(true)
					_ = conn.WriteControl(websocket.CloseMessage,
						websocket.FormatCloseMessage(closeCode, closeMessage),
						time.Now().Add(browserWriteTimeout))
					err = validationErr
				}
			}
			select {
			case browserIn <- readResult{frame, err}:
			case <-done:
			}
			// Not after a refused frame: the client's close answer is still to come.
			if readErr != nil {
				return
			}
		}
	}()

	// --- 4. Pump: agent→browser and browser→agent ---
	for {
		if h.pumpGate != nil {
			h.pumpGate()
		}
		select {
		case f := <-fromAgent:
			// Agent → browser: raw inner Phase 0 JSON (offer/ice/…).
			wrote, err := writeAgentFrame(f)
			if err != nil {
				closedNoFrame("browser-write-failed", err)
				return
			}
			// A WebTransport client took the session over: relay the agent's error, then tell
			// this socket it lost, exactly as for a later signaling attach. semantics: agent-api.md §Signaling relay
			if wrote && isTakenOverError(f.Msg) {
				takenOver()
				return
			}
		case res := <-browserIn:
			if res.err != nil {
				// The reader already sent the close frame, and the frame goes nowhere.
				var refusal *frameRefusal
				if errors.As(res.err, &refusal) {
					h.log.Warn("refused a client signaling frame",
						"token", "signal-frame-refused", "reason", refusal.reason,
						"session_id", sess.ID, "user_id", sess.UserID)
					return
				}
				reason := "client-hung-up"
				if !websocket.IsCloseError(res.err, websocket.CloseNormalClosure, websocket.CloseGoingAway) {
					reason = "browser-read-failed"
				}
				closedNoFrame(reason, res.err)
				return
			}
			// #505: an ICE restart for a PC whose offer is still outstanding is
			// the redundant request that made the client answer two offers and
			// lose the restart. signaling.md already calls duplicate requests
			// idempotent while negotiation is in progress — this is where that
			// becomes true.
			if allow, pc := negotiations.allowBrowserFrame(res.frame); !allow {
				h.log.Info("dropped redundant ICE restart (offer already outstanding)",
					"token", "signal-restart-ice-redundant",
					"session_id", sess.ID, "pc", pc)
				continue
			}
			// R7 (protocol/signaling-transport-failed.md): every answer carries this socket's id.
			attachmentID := ""
			if kind, _ := classifySignalFrame(res.frame); kind == "answer" {
				attachmentID = signals.AttachmentID
			}
			// R11 (protocol/signaling-transport-failed.md), #535: a frame from a displaced socket
			// must not reach the agent, where a stale answer costs the new client a transport.
			// select picks at random when this frame and the takeover are both ready, so the bus
			// decides: it holds a displacement off from the current check until the frame is
			// queued for the agent. SendSignaling never waits on the agent's connection.
			var err error
			if !h.relay.WhileCurrent(sess.ID, signals.AttachmentID, func() {
				// Browser → agent: wrap in signaling envelope and send.
				err = h.registry.SendSignaling(hostID, sess.ID, attachmentID, res.frame)
			}) {
				if displaced(signals) {
					takenOver()
					return
				}
				// The session ended: the frame is dropped, and Terminal closes this socket.
				continue
			}
			if err != nil {
				if errors.Is(err, agentws.ErrAgentNotConnected) {
					wsClose(wsCloseRelayUnavail, "agent unavailable", "agent-not-connected")
					return
				}
				// A saturated agent queue is signaling.md's 4500 "relay to node
				// agent unavailable" — no new code, no shape change. Returning
				// here without one gave the client a bare transport close one
				// frame after its own write, indistinguishable from a reset.
				h.log.Warn("relay to agent failed",
					"token", "signal-relay-send-failed", "session_id", sess.ID,
					"err", logSafeErr(err))
				wsClose(wsCloseRelayUnavail, "relay to agent failed", "relay-send-failed")
				return
			}
		case <-ping.C:
			if err := conn.WriteControl(websocket.PingMessage, nil,
				time.Now().Add(browserWriteTimeout)); err != nil {
				closedNoFrame("ping-failed", err)
				return
			}
		case <-signals.Terminal:
			// The session is terminal: the bus dropped this registration and
			// will never deliver another agent frame, so a socket that stayed
			// open would be deaf until its own transport died. Drain first —
			// the agent's `bye` is typically the last frame in flight.
			if _, err := drainAgentFrames(); err != nil {
				closedNoFrame("browser-write-failed", err)
				return
			}
			wsClose(wsCloseNotFound, "session is terminal", "session-ended")
			return
		case <-signals.Displaced:
			takenOver()
			return
		case <-ctx.Done():
			closedNoFrame("context-cancelled", ctx.Err())
			return
		}
	}
}

// isTakenOverError reports whether an agent frame is {"type":"error","code":"taken_over"}.
func isTakenOverError(frame []byte) bool {
	m, _ := agentws.ExactStrings(frame, "type", "code")
	return m["type"] == "error" && m["code"] == "taken_over"
}

// displaced reports, without blocking, whether a later attach has taken this
// socket's session.
func displaced(signals agentws.BrowserSignals) bool {
	select {
	case <-signals.Displaced:
		return true
	default:
		return false
	}
}

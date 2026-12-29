package session

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

// semantics: control-api.md §GET /v1/sessions/{id}/events (amendment 108).

// eventTimings are the stream's clocks; tests shorten them.
type eventTimings struct {
	heartbeat     time.Duration // comment line + auth re-check
	safety        time.Duration // re-derive even with no detected change
	detect        time.Duration // revision check over every watched session
	writeDeadline time.Duration // per write; a reader slower than this is dropped
	holdMax       time.Duration // longest a terminal event waits for its log-tail write
	perUser       int
}

var defaultEventTimings = eventTimings{
	heartbeat:     25 * time.Second,
	safety:        5 * time.Second,
	detect:        time.Second,
	writeDeadline: httpx.WriteTimeout,
	holdMax:       30 * time.Second,
	perUser:       10,
}

// eventHub wakes each stream when its session changes. Writers in this process
// wake the hub directly for immediate delivery; a 1 s batched revision poll
// stays as a backstop so any unhooked writer still delivers promptly.
// Nothing is queued per subscriber: a stream derives the latest envelope when
// woken, so a slow reader costs one blocked write, never a growing buffer.
type eventHub struct {
	store *Store
	log   *slog.Logger
	t     eventTimings

	mu      sync.Mutex
	subs    map[string]map[chan struct{}]string // session -> wake chan -> user
	users   map[string]int
	revs    map[string]int64 // last revision the detector saw
	held    map[string]*terminalHold
	running bool
	done    chan struct{}
	closed  sync.Once
}

func newEventHub(store *Store, log *slog.Logger) *eventHub {
	return &eventHub{
		store: store, log: log, t: defaultEventTimings,
		subs: map[string]map[chan struct{}]string{}, users: map[string]int{},
		revs: map[string]int64{}, held: map[string]*terminalHold{}, done: make(chan struct{}),
	}
}

// terminalHold counts the agent reports in flight for a session, each of which
// may still write the failure detail; one host's release never ends another's.
type terminalHold struct {
	n     int
	until time.Time
}

// subscribe registers a stream; false when the user is at the cap or the hub is closed.
// sessionID must be the canonical (lowercase) id.
func (h *eventHub) subscribe(sessionID, userID string) (chan struct{}, func(), bool) {
	h.mu.Lock()
	defer h.mu.Unlock()
	select {
	case <-h.done:
		return nil, nil, false
	default:
	}
	if h.users[userID] >= h.t.perUser {
		return nil, nil, false
	}
	wake := make(chan struct{}, 1)
	// One wake up front: a change the detector recorded for an earlier stream,
	// after this one's first derive, would otherwise wait for the safety tick.
	wake <- struct{}{}
	if h.subs[sessionID] == nil {
		h.subs[sessionID] = map[chan struct{}]string{}
	}
	h.subs[sessionID][wake] = userID
	h.users[userID]++
	if !h.running && h.store != nil {
		h.running = true
		go h.detect()
	}
	return wake, func() {
		h.mu.Lock()
		defer h.mu.Unlock()
		delete(h.subs[sessionID], wake)
		if len(h.subs[sessionID]) == 0 {
			delete(h.subs, sessionID)
			delete(h.revs, sessionID)
		}
		if h.users[userID]--; h.users[userID] <= 0 {
			delete(h.users, userID)
		}
	}, true
}

func (h *eventHub) wake(sessionID string) {
	if h == nil || sessionID == "" {
		return
	}
	sessionID = strings.ToLower(sessionID)
	h.mu.Lock()
	defer h.mu.Unlock()
	h.wakeLocked(sessionID)
}

func (h *eventHub) wakeLocked(sessionID string) {
	for ch := range h.subs[sessionID] {
		select {
		case ch <- struct{}{}:
		default: // already pending; the stream reads the latest envelope anyway
		}
	}
}

// holdTerminal defers a terminal event until release, so it carries the failure
// detail and log tail written after the transition. Bounded by holdMax.
func (h *eventHub) holdTerminal(sessionID string) {
	sessionID = strings.ToLower(sessionID)
	h.mu.Lock()
	defer h.mu.Unlock()
	hd := h.held[sessionID]
	if hd == nil {
		hd = &terminalHold{}
		h.held[sessionID] = hd
	}
	hd.n++
	hd.until = time.Now().Add(h.t.holdMax)
}

func (h *eventHub) release(sessionID string) {
	sessionID = strings.ToLower(sessionID)
	h.mu.Lock()
	defer h.mu.Unlock()
	if hd := h.held[sessionID]; hd != nil {
		if hd.n--; hd.n <= 0 {
			delete(h.held, sessionID)
		}
	}
	h.wakeLocked(sessionID)
}

func (h *eventHub) isHeld(sessionID string) bool {
	h.mu.Lock()
	defer h.mu.Unlock()
	hd := h.held[sessionID]
	if hd != nil && time.Now().After(hd.until) {
		delete(h.held, sessionID)
		return false
	}
	return hd != nil
}

// Close ends every stream. Idempotent.
func (h *eventHub) Close() { h.closed.Do(func() { close(h.done) }) }

// detect runs while any stream is open.
func (h *eventHub) detect() {
	tick := time.NewTicker(h.t.detect)
	defer tick.Stop()
	for {
		select {
		case <-h.done:
			h.mu.Lock()
			h.running = false
			h.mu.Unlock()
			return
		case <-tick.C:
		}
		h.mu.Lock()
		ids := make([]string, 0, len(h.subs))
		for id := range h.subs {
			ids = append(ids, id)
		}
		if len(ids) == 0 {
			h.running = false
			h.mu.Unlock()
			return
		}
		h.mu.Unlock()

		ctx, cancel := context.WithTimeout(context.Background(), h.t.detect*4)
		revs, err := h.store.revisions(ctx, ids)
		cancel()
		if err != nil {
			h.log.Warn("session events: revision check failed", "err", err)
			continue
		}
		h.mu.Lock()
		for _, id := range ids {
			rev, ok := revs[id] // a missing row wakes too: the stream reports not_found
			// First sight wakes too: a change between the stream's first derive and
			// this read would otherwise wait for the safety tick.
			if old, seen := h.revs[id]; !seen || old != rev || !ok {
				if _, live := h.subs[id]; live {
					h.revs[id] = rev
					h.wakeLocked(id)
				}
			}
		}
		h.mu.Unlock()
	}
}

func (s *Store) revisions(ctx context.Context, ids []string) (map[string]int64, error) {
	valid := ids[:0:0]
	for _, id := range ids {
		if isValidUUID(id) {
			valid = append(valid, id)
		}
	}
	rows, err := s.pool.Query(ctx, `SELECT id::text, revision FROM sessions WHERE id = ANY($1::uuid[])`, valid)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make(map[string]int64, len(valid))
	for rows.Next() {
		var id string
		var rev int64
		if err := rows.Scan(&id, &rev); err != nil {
			return nil, err
		}
		out[id] = rev
	}
	return out, rows.Err()
}

// CloseEventStreams ends every open session event stream; call it when the
// HTTP server starts shutting down, or Shutdown waits on them until it times out.
func (c *Coordinator) CloseEventStreams() { c.events.Close() }

// --- handler -------------------------------------------------------------------

// ssePad is the first write: proxies that buffer small responses flush it at once.
var ssePad = ":" + strings.Repeat(" ", 2048) + "\n\n"

type sseWriter struct {
	w        http.ResponseWriter
	rc       *http.ResponseController
	deadline time.Duration
}

// write arms a deadline for this write alone and clears it after the flush, so
// the server-wide WriteTimeout is not armed across the idle gap to the next one.
func (s sseWriter) write(p string) error {
	_ = s.rc.SetWriteDeadline(time.Now().Add(s.deadline))
	if _, err := io.WriteString(s.w, p); err != nil {
		return err
	}
	if err := s.rc.Flush(); err != nil {
		return err
	}
	_ = s.rc.SetWriteDeadline(time.Time{})
	return nil
}

func sseStreamError(code, msg string) string {
	b, _ := json.Marshal(map[string]any{"error": map[string]string{"code": code, "message": msg}})
	return "event: stream_error\ndata: " + string(b) + "\n\n"
}

func (h *Handler) handleEvents(w http.ResponseWriter, r *http.Request) {
	if h.coord == nil || h.coord.events == nil {
		httpx.WriteError(w, http.StatusNotImplemented, httpx.CodeInternal, "session events are not served")
		return
	}
	// A body would be drained before the headers flush, past any write deadline.
	if r.ContentLength != 0 || len(r.TransferEncoding) > 0 {
		w.Header().Set("Connection", "close")
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, "the events stream takes no request body")
		return
	}
	hub := h.coord.events
	// Every read below stops with the hub, so shutdown is not held by a slow query.
	ctx, cancel := context.WithCancel(r.Context())
	defer cancel()
	go func() {
		select {
		case <-hub.done:
			cancel()
		case <-ctx.Done():
		}
	}()
	r = r.WithContext(ctx)
	user, _ := auth.UserFromContext(ctx)
	sess, resp, err := h.lockedSessionResp(ctx, r.PathValue("id"))
	if errors.Is(err, ErrNotFound) || (err == nil && parkedHidden(user, sess, true)) {
		httpx.WriteError(w, http.StatusNotFound, httpx.CodeNotFound, "session not found")
		return
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not get session")
		return
	}
	if !canAccess(user, sess) {
		httpx.WriteError(w, http.StatusForbidden, httpx.CodeForbidden, "not your session")
		return
	}
	id := sess.ID // canonical: the hub's keys match the agent's and the detector's
	wake, unsubscribe, ok := hub.subscribe(id, user.ID)
	if !ok {
		httpx.WriteError(w, http.StatusTooManyRequests, httpx.CodeRateLimited, "too many open session event streams")
		return
	}
	defer unsubscribe()

	rc := http.NewResponseController(w)
	// The server's ReadTimeout would otherwise end the request's background read,
	// and with it the request context, mid-stream.
	_ = rc.SetReadDeadline(time.Time{})
	hdr := w.Header()
	hdr.Set("Content-Type", "text/event-stream")
	hdr.Set("Cache-Control", "no-cache")
	hdr.Set("X-Accel-Buffering", "no")
	w.WriteHeader(http.StatusOK)
	out := sseWriter{w: w, rc: rc, deadline: hub.t.writeDeadline}
	if out.write(ssePad) != nil {
		return
	}

	heartbeat := time.NewTicker(hub.t.heartbeat)
	defer heartbeat.Stop()
	safety := time.NewTicker(hub.t.safety)
	defer safety.Stop()
	var deadlineTimer *time.Timer
	var deadlineFor time.Time
	defer func() {
		if deadlineTimer != nil {
			deadlineTimer.Stop()
		}
	}()
	var sent int64
	for {
		send := resp.Revision > sent
		if send && sess.State.IsTerminal() {
			// One hold decision: held waits for the release's wake; clear re-derives,
			// since the envelope in hand may predate the failure-detail write.
			if send = !hub.isHeld(id); send {
				s, rs, err := h.lockedSessionResp(ctx, id)
				switch {
				case errors.Is(err, ErrNotFound):
					_ = out.write(sseStreamError(httpx.CodeNotFound, "session not found"))
					return
				case ctx.Err() != nil:
					return
				case err != nil:
					send = false // transient; the safety tick retries
				default:
					sess, resp = s, rs
				}
			}
		}
		terminal := sess.State.IsTerminal()
		if send {
			first := sent == 0
			b, err := json.Marshal(map[string]any{"session": resp})
			if err != nil {
				h.coord.log.Warn("session events: encode failed", "session_id", id, "err", err)
				return
			}
			if out.write(fmt.Sprintf("id: %d\nevent: session\ndata: %s\n\n", resp.Revision, b)) != nil {
				return // includes a reader slower than writeDeadline: dropped
			}
			sent = resp.Revision
			if terminal {
				return
			}
			if first {
				// One immediate heartbeat after the first non-terminal event so
				// clients can mark the stream live and stop polling at once.
				if out.write(":\n\n") != nil {
					return
				}
			}
		}
		// The reveal deadline passing is a change only a read latches.
		// Reuse one timer across iterations and skip it once revealed or past.
		var deadline <-chan time.Time
		if sess.State == StateRunning && sess.Kind != KindParked && !resp.ReadyToReveal &&
			sess.RevealReason == nil && sess.RevealDeadlineAt != nil {
			if d := time.Until(*sess.RevealDeadlineAt); d > 0 {
				if deadlineTimer == nil {
					deadlineTimer = time.NewTimer(d + 10*time.Millisecond)
					deadlineFor = *sess.RevealDeadlineAt
				} else if !deadlineFor.Equal(*sess.RevealDeadlineAt) {
					deadlineTimer.Stop()
					deadlineTimer.Reset(d + 10*time.Millisecond)
					deadlineFor = *sess.RevealDeadlineAt
				}
				deadline = deadlineTimer.C
			} else if deadlineTimer != nil {
				deadlineTimer.Stop()
				deadlineFor = time.Time{}
			}
		} else if deadlineTimer != nil {
			deadlineTimer.Stop()
			deadlineFor = time.Time{}
		}
		select {
		case <-ctx.Done():
			return
		case <-hub.done:
			return
		case <-heartbeat.C:
			if code, msg := h.recheckEventsAuth(r, id); code != "" {
				_ = out.write(sseStreamError(code, msg))
				return
			}
			if out.write(":\n\n") != nil {
				return
			}
			continue
		case <-wake:
		case <-safety.C:
		case <-deadline:
			deadlineFor = time.Time{}
		}
		s, rs, err := h.lockedSessionResp(ctx, id)
		if errors.Is(err, ErrNotFound) || (err == nil && parkedHidden(user, s, true)) {
			_ = out.write(sseStreamError(httpx.CodeNotFound, "session not found"))
			return
		}
		if err != nil {
			continue // transient; the safety tick retries
		}
		sess, resp = s, rs
	}
}

// recheckEventsAuth runs the request's own auth middleware again (token, user,
// client-version floor) and then the GET's access check; "" when still allowed.
// A transient failure on either check (503 from the auth middleware or a
// non-ErrNotFound session read error) keeps the stream open rather than telling
// the client its sign-in ended.
func (h *Handler) recheckEventsAuth(r *http.Request, id string) (code, msg string) {
	var user auth.User
	var authed bool
	rec := &statusOnly{header: http.Header{}, status: http.StatusOK}
	h.requireAuth(http.HandlerFunc(func(_ http.ResponseWriter, r2 *http.Request) {
		user, authed = auth.UserFromContext(r2.Context())
	})).ServeHTTP(rec, r)
	if !authed {
		if rec.status == http.StatusServiceUnavailable {
			return "", ""
		}
		if rec.status == http.StatusUpgradeRequired {
			return httpx.CodeClientTooOld, "client version is below the minimum supported version"
		}
		return httpx.CodeUnauthorized, "invalid or expired token"
	}
	sess, err := h.store.Get(r.Context(), id)
	if errors.Is(err, ErrNotFound) || (err == nil && parkedHidden(user, sess, true)) {
		return httpx.CodeNotFound, "session not found"
	}
	if err != nil {
		return "", ""
	}
	if !canAccess(user, sess) {
		return httpx.CodeForbidden, "not your session"
	}
	return "", ""
}

// statusOnly records the status a middleware wrote and discards the body.
type statusOnly struct {
	header http.Header
	status int
}

func (s *statusOnly) Header() http.Header         { return s.header }
func (s *statusOnly) Write(p []byte) (int, error) { return len(p), nil }
func (s *statusOnly) WriteHeader(code int)        { s.status = code }

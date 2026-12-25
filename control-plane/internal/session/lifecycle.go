// lifecycle.go — the typed lifecycle fields of the session resource (#1760).
// deriveLifecycle is the one place they are computed; GET and (later) SSE share it.
package session

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"reflect"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/jackc/pgx/v5"
)

// revealDeadline opens the reveal of a generation nobody else opened once the
// session reaches running (or after a swap commits).
const revealDeadline = 180 * time.Second

// end_reason vocabulary. semantics: control-api.md §Session lifecycle
const (
	EndReasonUserStopped         = "user_stopped"
	EndReasonGameExited          = "game_exited"
	EndReasonAppExited           = "app_exited"
	EndReasonIdleTimeout         = "idle_timeout"
	EndReasonHostLost            = "host_lost"
	EndReasonHostDraining        = "host_draining"
	EndReasonStartTimedOut       = "start_timed_out"
	EndReasonLaunchFailed        = "launch_failed"
	EndReasonEntitlementRevoked  = "entitlement_revoked"
	EndReasonAdminStopped        = "admin_stopped"
	EndReasonSignalingFailed     = "signaling_failed"
	EndReasonStreamUnsustainable = "stream_unsustainable"
	EndReasonAgentRestarted      = "agent_restarted"
	EndReasonClientDisconnected  = "client_disconnected"
	EndReasonSessionLost         = "session_lost"
	EndReasonOther               = "other"
)

var endReasons = map[string]bool{
	EndReasonUserStopped: true, EndReasonGameExited: true, EndReasonAppExited: true,
	EndReasonIdleTimeout: true, EndReasonHostLost: true, EndReasonHostDraining: true,
	EndReasonStartTimedOut: true, EndReasonLaunchFailed: true, EndReasonEntitlementRevoked: true,
	EndReasonAdminStopped: true, EndReasonSignalingFailed: true, EndReasonStreamUnsustainable: true,
	EndReasonAgentRestarted: true, EndReasonClientDisconnected: true, EndReasonSessionLost: true,
	EndReasonOther: true,
}

// agentEndReasons is the subset an agent may report (amendment 108).
var agentEndReasons = map[string]bool{
	EndReasonLaunchFailed: true, EndReasonSignalingFailed: true, EndReasonStreamUnsustainable: true,
	EndReasonGameExited: true, EndReasonAppExited: true, EndReasonIdleTimeout: true,
	EndReasonClientDisconnected: true, EndReasonAgentRestarted: true, EndReasonOther: true,
}

// agentEndReason folds an agent-reported end_reason into its subset; nil stays nil.
func agentEndReason(r *string) *string {
	if r == nil || *r == "" {
		return nil
	}
	if agentEndReasons[*r] {
		return r
	}
	return strptr(EndReasonOther)
}

// closedEnum reads an unknown value of a closed enum as "other".
func closedEnum(v *string, known ...string) *string {
	if v == nil {
		return nil
	}
	for _, k := range known {
		if *v == k {
			return v
		}
	}
	return strptr("other")
}

// endReasonForStop maps a session_stop reason (agent-api.md §session_stop) to the
// end_reason the control plane records with the move to stopping.
func endReasonForStop(stopReason string) string {
	switch stopReason {
	case stopReasonUserRequested:
		return EndReasonUserStopped
	case "idle_timeout":
		return EndReasonIdleTimeout
	case "host_draining":
		return EndReasonHostDraining
	case "admin":
		return EndReasonAdminStopped
	case StopReasonEntitlementRevoked:
		return EndReasonEntitlementRevoked
	}
	return EndReasonOther
}

type reconnectableResp struct {
	Signaling bool `json:"signaling"`
	Transport bool `json:"transport"`
}

type budgetsResp struct {
	StartTimeoutS     int  `json:"start_timeout_s"`
	SwapReadyTimeoutS int  `json:"swap_ready_timeout_s"`
	AppBootTimeoutS   *int `json:"app_boot_timeout_s"`
	RevealCapS        *int `json:"reveal_cap_s"`
	AssignTimeoutS    *int `json:"assign_timeout_s"`
}

// lifecycleResp is embedded in sessionResp. semantics: control-api.md §Session lifecycle
type lifecycleResp struct {
	Revision       int64             `json:"revision"`
	LaunchPhase    *string           `json:"launch_phase"`
	ReadyToReveal  bool              `json:"ready_to_reveal"`
	RevealReason   *string           `json:"reveal_reason"`
	NeedsUser      json.RawMessage   `json:"needs_user"`
	AppLaunchState *string           `json:"app_launch_state,omitempty"`
	EndReason      *string           `json:"end_reason"`
	Reconnectable  reconnectableResp `json:"reconnectable"`
	Budgets        budgetsResp       `json:"budgets"`
	Generation     int32             `json:"generation"`
	LastSwap       json.RawMessage   `json:"last_swap"`
	Attachment     attachmentResp    `json:"attachment"`
}

// attachmentResp. semantics: control-api.md §attachment
type attachmentResp struct {
	Attached   *bool `json:"attached"`
	ThisDevice *bool `json:"this_device"`
	// device is the attached client's user_devices id. It must never be serialized:
	// guarded by TestAttachmentNeverServesADeviceIdentity.
	device string
}

// forCaller fills this_device for a caller and the user_devices id its token is bound to.
func (a *attachmentResp) forCaller(callerID, callerDevice, ownerID string) {
	if a.Attached == nil || !*a.Attached || a.device == "" || callerDevice == "" || callerID != ownerID {
		return
	}
	same := strings.EqualFold(a.device, callerDevice)
	a.ThisDevice = &same
}

func deriveAttachment(s Session, local lifecycleLocal) attachmentResp {
	no := false
	live := s.State == StateAssigned || s.State == StateStarting || s.State == StateRunning
	switch {
	case !live || s.Kind == "parked":
		return attachmentResp{Attached: &no}
	case local.Attached:
		yes := true
		return attachmentResp{Attached: &yes, device: local.AttachedDevice}
	case s.Transport == transportWebTransport && !local.ClientKnown:
		// The host has not reported on this session over its current connection: unknown, not false.
		return attachmentResp{}
	}
	return attachmentResp{Attached: &no}
}

// agentSnapshot is the stored session_lifecycle snapshot (sessions.agent_lifecycle):
// the message's fields plus Conn, the agent connection that wrote it.
type agentSnapshot struct {
	agentws.SessionLifecycleMsg
	Conn string `json:"conn"`
}

// validSnapshot is the stored snapshot while its stamp is the committed swap_id and
// the connection that wrote it is still the host's; otherwise there is none.
func validSnapshot(s Session, conn string) *agentSnapshot {
	snap := generationSnapshot(s)
	if snap == nil || conn == "" || snap.Conn != conn {
		return nil
	}
	return snap
}

// generationSnapshot is the stored snapshot while its stamp is the committed
// swap_id, whichever connection wrote it: it carries the generation's reveal
// latch, which outlives that connection (§Session lifecycle fields).
func generationSnapshot(s Session) *agentSnapshot {
	if len(s.AgentLifecycle) == 0 {
		return nil
	}
	var snap agentSnapshot
	if json.Unmarshal(s.AgentLifecycle, &snap) != nil {
		return nil
	}
	if (snap.SwapID == nil) != (s.SwapID == nil) || snap.SwapID != nil && *snap.SwapID != *s.SwapID {
		return nil
	}
	return &snap
}

// lifecycleLocal is the process-local input to deriveLifecycle, read under
// lifecycleLock after the row.
type lifecycleLocal struct {
	// AgentConn is this process's id for the host's current agent connection, ""
	// while none is connected.
	AgentConn    string
	StartTimeout time.Duration
	// AssignTimeout is the sum of the waits this process began for the session's
	// assign and start; 0 when it began none (a restart loses them).
	AssignTimeout time.Duration
	// AppLaunchState is the last metrics sample's, the fallback with no valid snapshot.
	AppLaunchState *string
	// Attached: a client holds the session, by a signaling socket or as the WebTransport
	// client its host reported; AttachedDevice is the user_devices id its token was minted
	// under, "" for none.
	Attached       bool
	AttachedDevice string
	// ClientKnown: the host sent a media_client for the session on its current connection.
	ClientKnown bool
}

func deriveLifecycle(s Session, local lifecycleLocal) lifecycleResp {
	out := lifecycleResp{
		Revision:   s.Revision,
		Generation: s.Generation,
		LastSwap:   s.LastSwap,
		NeedsUser:  json.RawMessage("null"),
		Budgets: budgetsResp{
			StartTimeoutS:     max(1, int(local.StartTimeout/time.Second)),
			SwapReadyTimeoutS: max(1, int(swapUnresolvedAfter/time.Second)),
		},
	}
	if s.State == StateAssigned && local.AssignTimeout > 0 {
		// Rounded up: the served value must never be shorter than the waits.
		n := int((local.AssignTimeout + time.Second - 1) / time.Second)
		out.Budgets.AssignTimeoutS = &n
	}
	if out.LastSwap == nil {
		out.LastSwap = json.RawMessage("null")
	} else if s.State.IsTerminal() {
		// A swap a session ended in the middle of has no outcome of its own.
		var ls map[string]any
		if json.Unmarshal(s.LastSwap, &ls) == nil && ls["outcome"] == "in_progress" {
			ls["outcome"] = "other"
			out.LastSwap, _ = json.Marshal(ls)
		}
	}
	if !s.State.IsTerminal() {
		snap := validSnapshot(s, local.AgentConn)
		if snap != nil {
			if snap.NeedsUser != nil {
				out.NeedsUser, _ = json.Marshal(map[string]*string{"reason": closedEnum(&snap.NeedsUser.Reason,
					"sign_in", "steam_guard", "cloud_conflict", "eula", "install", "other")})
			}
			out.AppLaunchState = appLaunchState(snap.AppLaunchState)
			out.Budgets.AppBootTimeoutS, out.Budgets.RevealCapS = budgetOrNull(snap.AppBootTimeoutS), budgetOrNull(snap.RevealCapS)
		} else {
			out.AppLaunchState = local.AppLaunchState
		}
		if s.State == StateRunning && s.Kind != "parked" {
			latch := snap
			if latch == nil {
				// No agent on this connection yet (a control-plane restart, a reconnect
				// before its snapshot): the generation's latch keeps its prior value.
				latch = generationSnapshot(s)
			}
			switch {
			case latch != nil && latch.Revealed:
				out.ReadyToReveal = true
				out.RevealReason = closedEnum(latch.RevealReason, "app_drawn", "needs_user", "reveal_cap", "swap_budget", "no_launch_helper", "other")
				if out.RevealReason == nil {
					out.RevealReason = strptr("other")
				}
			case s.RevealReason != nil:
				out.ReadyToReveal, out.RevealReason = true, s.RevealReason
			}
		}
	}
	live := slices.Contains(tokenMintStates, s.State) && local.AgentConn != ""
	out.Reconnectable = reconnectableResp{Signaling: live, Transport: live && s.transportUsable}
	switch s.State {
	case StateStopping, StateStopped, StateFailed:
		out.EndReason = s.EndReason
		if out.EndReason == nil {
			out.EndReason = strptr(EndReasonOther)
			if s.State == StateFailed && s.StartedAt == nil {
				out.EndReason = strptr(EndReasonLaunchFailed)
			}
		}
	}
	out.Attachment = deriveAttachment(s, local)
	out.LaunchPhase = launchPhase(s, out.ReadyToReveal)
	if out.LaunchPhase == nil {
		out.NeedsUser = json.RawMessage("null")
	}
	return out
}

// budgetOrNull serves an agent's budget below 1 as null ("off"): every budget is
// an integer of at least 1 or null (openapi.yaml SessionBudgets), and a strict
// client fails its whole session decode on anything else.
func budgetOrNull(v *int) *int {
	if v == nil || *v < 1 {
		return nil
	}
	return v
}

// launchPhase is null once the session is ending or ended, and for a parked row.
func launchPhase(s Session, ready bool) *string {
	if s.Kind == "parked" {
		return nil
	}
	var phase string
	switch s.State {
	case StatePending:
		phase = "queued"
		if s.HostID != nil {
			phase = "assigned"
		}
	case StateAssigned:
		phase = "assigned"
	case StateStarting:
		phase = "preparing"
	case StateRunning:
		phase = "booting"
		if ready {
			phase = "ready"
		}
	case StateStopping, StateStopped, StateFailed:
		return nil
	default:
		phase = "other"
	}
	return &phase
}

type refRWMutex struct {
	mu   sync.RWMutex
	refs int
}

// keyedRWMutex hands out one RWMutex per key and evicts entries once their
// refcount drops to zero, so per-session locks never leak over process life.
type keyedRWMutex struct {
	mu      sync.Mutex
	entries map[string]*refRWMutex
}

func newKeyedRWMutex() *keyedRWMutex {
	return &keyedRWMutex{entries: map[string]*refRWMutex{}}
}

func (k *keyedRWMutex) rlock(key string) func() {
	e := k.acquire(key)
	e.mu.RLock()
	return func() {
		e.mu.RUnlock()
		k.release(key, e)
	}
}

func (k *keyedRWMutex) lock(key string) func() {
	e := k.acquire(key)
	e.mu.Lock()
	return func() {
		e.mu.Unlock()
		k.release(key, e)
	}
}

func (k *keyedRWMutex) acquire(key string) *refRWMutex {
	k.mu.Lock()
	e := k.entries[key]
	if e == nil {
		e = &refRWMutex{}
		k.entries[key] = e
	}
	e.refs++
	k.mu.Unlock()
	return e
}

func (k *keyedRWMutex) release(key string, e *refRWMutex) {
	k.mu.Lock()
	e.refs--
	if e.refs == 0 && k.entries[key] == e {
		delete(k.entries, key)
	}
	k.mu.Unlock()
}

// lifecycleLock preserves the revision invariant (one revision never serves two
// different envelopes) with per-session and per-host locking instead of a
// process-wide bottleneck:
//
//   - Per-session writers (changeDisplay, noteAppLaunchState, startAssignClock,
//     changeAttachment) hold sessLocks(S).Lock() across the in-memory mutation and
//     bumpRevision(S) in Postgres, so no reader of S can observe (old revision, new local
//     state) or (new revision, old local state). Other sessions never block on S's DB write.
//   - changeAttachment's callers are ClientAttached (a signaling socket) and AgentMediaClient.
//     The latter reads hostConn[H] with no hostLock: agentws runs it and setHostUp's callers
//     under one per-host gate (Registry.withCurrent), so the connection cannot change under it.
//   - Per-host writers (setHostUp) hold hostLocks(H).Lock() across updating hostConn[H]
//     and bumpHostRevisions(H) in Postgres, and AgentLifecycle holds hostLocks(H).RLock()
//     across reading hostConn[H] and acceptLifecycleSnapshot, so no reader of a live
//     session on H observes (old revision, new connection) or a stale connection write.
//     Sessions on other hosts never block on H's DB write.
//   - Readers of a live session S on host H hold hostLocks(H).RLock() then
//     sessLocks(S).RLock() across reading the row and reading process-local state.
//   - The host's WebTransport endpoint has no writer here: many statements move it, and so does
//     a certificate's expiry. The read that finds it changed bumps the revision
//     (fenceTransportUsable), as one does for a passed reveal deadline.
//   - Terminal envelopes are pure-row (ignore all process-local state), so terminal
//     reads and terminal cleanup (forgetAppLaunchState) need no lock across DB I/O.
//
// Global lock order (strict, deadlock-free):
//
//	hostLocks(H) -> sessLocks(S) -> stateMu / keyedRWMutex.mu (leaf locks, no I/O).
//
// No writer holds both a hostLock and a sessLock simultaneously.
type lifecycleLock struct {
	hostLocks *keyedRWMutex
	sessLocks *keyedRWMutex

	stateMu   sync.RWMutex              // leaf lock protecting the maps below; never held across I/O
	hostConn  map[string]string         // canonical host id -> this process's id for its current agent connection
	appLaunch map[string]string         // canonical session id -> last session_metrics.app_launch_state
	sessHost  map[string]string         // canonical session id -> immutable host id (hint for lock order)
	assigning map[string]bool           // canonical session id -> this process began its assign and start waits
	attached  map[string]attachedClient // canonical session id -> its current client signaling socket
	wtClients map[string]wtClient       // canonical session id -> what its host's last media_client said
	attachSeq uint64                    // orders attaches across attached and wtClients

	// dropped counts session_lifecycle snapshots refused by the swap_id fence.
	dropped atomic.Int64

	// transportServed is the transportUsable last served per canonical session id, under stateMu.
	transportServed map[string]servedTransport
}

func newLifecycleLock() *lifecycleLock {
	return &lifecycleLock{
		transportServed: map[string]servedTransport{},

		hostLocks: newKeyedRWMutex(),
		sessLocks: newKeyedRWMutex(),
		hostConn:  map[string]string{},
		appLaunch: map[string]string{},
		sessHost:  map[string]string{},
		assigning: map[string]bool{},
		attached:  map[string]attachedClient{},
		wtClients: map[string]wtClient{},
	}
}

func (l *lifecycleLock) cachedHost(sessionID string) (string, bool) {
	l.stateMu.RLock()
	h, ok := l.sessHost[sessionID]
	l.stateMu.RUnlock()
	return h, ok
}

func (l *lifecycleLock) setCachedHost(sessionID, hostID string) {
	l.stateMu.Lock()
	l.sessHost[sessionID] = hostID
	l.stateMu.Unlock()
}

// readSessionLifecycle reads a single session and builds its response under the
// required per-host and per-session read locks (hostLock -> sessLock). A cold
// session with an assigned host does one extra read to learn its immutable host
// id and caches it for all subsequent reads.
func (c *Coordinator) readSessionLifecycle(ctx context.Context, id string, build func(Session) sessionResp) (Session, sessionResp, error) {
	key := strings.ToLower(id)
	for attempt := 0; attempt < 2; attempt++ {
		if hostKey, ok := c.life.cachedHost(key); ok {
			unlockHost := c.life.hostLocks.rlock(hostKey)
			unlockSess := c.life.sessLocks.rlock(key)
			sess, err := c.store.getServed(ctx, id)
			if err != nil {
				unlockSess()
				unlockHost()
				return Session{}, sessionResp{}, err
			}
			if !sess.State.IsTerminal() && sess.HostID != nil && strings.ToLower(*sess.HostID) != hostKey {
				newHost := strings.ToLower(*sess.HostID)
				c.life.setCachedHost(key, newHost)
				unlockSess()
				unlockHost()
				continue
			}
			sess, bumped, err := c.settleServed(ctx, sess)
			if err != nil {
				unlockSess()
				unlockHost()
				return Session{}, sessionResp{}, err
			}
			resp := build(sess)
			unlockSess()
			unlockHost()
			if bumped {
				c.wakeSession(sess.ID)
			}
			return sess, resp, nil
		}

		unlockSess := c.life.sessLocks.rlock(key)
		sess, err := c.store.getServed(ctx, id)
		if err != nil {
			unlockSess()
			return Session{}, sessionResp{}, err
		}
		if sess.State.IsTerminal() || sess.HostID == nil {
			sess, bumped, err := c.settleServed(ctx, sess)
			if err != nil {
				unlockSess()
				return Session{}, sessionResp{}, err
			}
			resp := build(sess)
			unlockSess()
			if bumped {
				c.wakeSession(sess.ID)
			}
			return sess, resp, nil
		}
		hostKey := strings.ToLower(*sess.HostID)
		c.life.setCachedHost(key, hostKey)
		unlockSess()
	}
	// Unreachable unless HostID mutated twice during two reads; fall back cleanly.
	unlockSess := c.life.sessLocks.rlock(key)
	sess, err := c.store.getServed(ctx, id)
	if err != nil {
		unlockSess()
		return Session{}, sessionResp{}, err
	}
	sess, bumped, err := c.settleServed(ctx, sess)
	if err != nil {
		unlockSess()
		return Session{}, sessionResp{}, err
	}
	resp := build(sess)
	unlockSess()
	if bumped {
		c.wakeSession(sess.ID)
	}
	return sess, resp, nil
}

// lifecycleLocal snapshots the process-local inputs for deriveLifecycle.
func (c *Coordinator) lifecycleLocal(s Session) lifecycleLocal {
	local := lifecycleLocal{StartTimeout: c.startToRunningTimeout}
	if s.State.IsTerminal() {
		return local
	}
	c.life.stateMu.RLock()
	if s.HostID != nil {
		local.AgentConn = c.life.hostConn[strings.ToLower(*s.HostID)]
	}
	if v, ok := c.life.appLaunch[strings.ToLower(s.ID)]; ok {
		local.AppLaunchState = &v
	}
	if c.life.assigning[strings.ToLower(s.ID)] {
		local.AssignTimeout = c.assignTimeout()
	}
	a, ok := c.life.attached[strings.ToLower(s.ID)]
	if ok {
		local.Attached, local.AttachedDevice = true, a.deviceID
	}
	// A report from a connection that has ended is forgotten; the later attach wins.
	if w, wt := c.life.wtClients[strings.ToLower(s.ID)]; wt && w.conn == local.AgentConn {
		local.ClientKnown = true
		if w.tokenHash != "" && w.seq > a.seq {
			local.Attached, local.AttachedDevice = true, w.deviceID
		}
	}
	c.life.stateMu.RUnlock()
	return local
}

// startAssignClock makes budgets.assign_timeout_s served from here on
// (control-api.md §Session lifecycle fields). Call it last before the first of
// the waits assignTimeout sums: the bound counts from a read, so work between a
// read that served it and that wait is time the bound does not cover.
// forgetAppLaunchState drops the entry at every end of a session but one: a
// session that ends between the dispatch bind and this call keeps it until
// restart. A stale entry is never served: deriveLifecycle gates on the state.
func (c *Coordinator) startAssignClock(sessionID string) {
	key := strings.ToLower(sessionID)
	unlock := c.life.sessLocks.lock(key)
	c.life.stateMu.Lock()
	began := c.life.assigning[key]
	c.life.assigning[key] = true
	c.life.stateMu.Unlock()
	if began {
		unlock()
		return
	}
	ctx, cancel := context.WithTimeout(c.ctx, 5*time.Second)
	err := c.store.bumpRevision(ctx, sessionID)
	cancel()
	if err != nil {
		// Serve null rather than the number under the revision that served null.
		c.life.stateMu.Lock()
		delete(c.life.assigning, key)
		c.life.stateMu.Unlock()
	}
	unlock()
	if err != nil {
		c.log.Warn("bump revision for assign_timeout_s failed", "session_id", sessionID, "err", err)
		return
	}
	c.wakeSession(sessionID)
}

// noteAppLaunchState keeps a metrics sample's app_launch_state (an unknown value
// is absent) and bumps the revision when it changed.
func (c *Coordinator) noteAppLaunchState(ctx context.Context, sessionID string, v *string) {
	v = appLaunchState(v)
	key := strings.ToLower(sessionID)
	unlock := c.life.sessLocks.lock(key)
	c.life.stateMu.Lock()
	old, had := c.life.appLaunch[key]
	changed := !(v == nil && !had || v != nil && had && old == *v)
	if changed {
		if v == nil {
			delete(c.life.appLaunch, key)
		} else {
			c.life.appLaunch[key] = *v
		}
	}
	c.life.stateMu.Unlock()
	var err error
	if changed {
		err = c.store.bumpRevision(ctx, sessionID)
	}
	unlock()
	if err != nil {
		c.log.Warn("bump revision for app_launch_state failed", "session_id", sessionID, "err", err)
		return
	}
	if changed {
		c.wakeSession(sessionID)
	}
}

func (c *Coordinator) forgetAppLaunchState(sessionID string) {
	key := strings.ToLower(sessionID)
	// Serialize against readSessionLifecycle caching sessHost under sessLocks
	// so a concurrent reader that saw a pre-terminal row cannot repopulate
	// sessHost after terminal cleanup deletes it. No DB I/O happens here.
	unlock := c.life.sessLocks.lock(key)
	c.life.stateMu.Lock()
	delete(c.life.transportServed, key)
	delete(c.life.appLaunch, key)
	delete(c.life.sessHost, key)
	delete(c.life.assigning, key)
	// Before the relay closes the socket, so its detach finds nothing and bumps nothing.
	delete(c.life.attached, key)
	delete(c.life.wtClients, key)
	c.life.stateMu.Unlock()
	unlock()
}

type attachedClient struct {
	id       string // the relay's attachment id
	deviceID string
	seq      uint64
}

// wtClient is what a host's last media_client said of a session: its client's tokenHash, ""
// for no client. tokenHash must never be serialized; conn is the agent connection that said it.
type wtClient struct {
	tokenHash, deviceID, conn string
	seq                       uint64
}

// AgentMediaClient records what a host's media_client says of a session's WebTransport
// client, and bumps the revision when that changes the read. The agentws handler calls it
// only on the host's current connection that negotiated media_client_v1, for a session
// placed on that host. semantics: agent-api.md §media_client
func (c *Coordinator) AgentMediaClient(ctx context.Context, hostID string, m agentws.MediaClientMsg) {
	attach := m.State == "attached"
	if m.Transport != transportWebTransport || !attach && m.State != "detached" ||
		!isTokenHash(m.TokenHash) && (attach || m.TokenHash != "") {
		c.log.Info("media_client dropped", "session_id", m.SessionID, "host_id", hostID, "why", "malformed")
		return
	}
	key, hostKey := strings.ToLower(m.SessionID), strings.ToLower(hostID)
	c.changeAttachment(m.SessionID, func() (undo func()) {
		// Read under the session lock: terminal cleanup takes it too, so a session that
		// ended cannot gain an entry nothing would delete.
		device, live, err := c.store.mediaClientDevice(ctx, m.SessionID, hostID, m.TokenHash)
		if err != nil {
			c.log.Warn("media_client read failed", "session_id", m.SessionID, "err", err)
		} else if !live {
			c.log.Info("media_client dropped", "session_id", m.SessionID, "host_id", hostID, "why", "not this host's live WebTransport session")
			return nil
		}
		c.life.stateMu.Lock()
		defer c.life.stateMu.Unlock()
		conn := c.life.hostConn[hostKey]
		if conn == "" {
			return nil
		}
		was, had := c.life.wtClients[key]
		known := had && was.conn == conn
		next := wtClient{conn: conn}
		switch {
		case !attach && m.TokenHash != "":
			// Keyed by token: a displaced connection's detach must not clear its successor.
			if !known || was.tokenHash != m.TokenHash {
				return nil
			}
		case known && was.tokenHash == m.TokenHash:
			return nil
		case err != nil && !attach:
			return nil
		case err != nil:
			// Unknown: what was kept is no longer true. Never undone, for the same reason.
			delete(c.life.wtClients, key)
			if !known {
				return nil
			}
			return func() {}
		default:
			c.life.attachSeq++
			next = wtClient{tokenHash: m.TokenHash, deviceID: device, conn: conn, seq: c.life.attachSeq}
		}
		c.life.wtClients[key] = next
		return restore(c.life.wtClients, key, was, had)
	})
}

// restore returns the undo of a change to m[key], which held was if had.
func restore[V any](m map[string]V, key string, was V, had bool) func() {
	return func() {
		if had {
			m[key] = was
		} else {
			delete(m, key)
		}
	}
}

func isTokenHash(h string) bool {
	return len(h) == 64 && strings.Trim(h, "0123456789abcdef") == ""
}

// mediaClientDevice reads the device the transport token tokenHash was minted under ("" for
// none or for a hash that is no transport token of the session). live is false unless the
// session is hostID's live, unparked WebTransport session.
func (s *Store) mediaClientDevice(ctx context.Context, sessionID, hostID, tokenHash string) (device string, live bool, err error) {
	if !isValidUUID(sessionID) || !isValidUUID(hostID) {
		return "", false, nil
	}
	err = s.pool.QueryRow(ctx, `
		SELECT COALESCE((SELECT t.device_id::text FROM session_tokens t
			WHERE t.session_id = s.id AND t.token_hash = $3 AND t.kind = 'transport'), '')
		FROM sessions s
		WHERE s.id = $1::uuid AND s.host_id = $2::uuid AND s.kind <> 'parked'
			AND s.state IN ('assigned', 'starting', 'running') AND s.transport = 'webtransport'
	`, sessionID, hostID, tokenHash).Scan(&device)
	if errors.Is(err, pgx.ErrNoRows) {
		return "", false, nil
	}
	return device, err == nil, err
}

// ClientAttached records the signaling socket attachmentID as the session's attached client
// and bumps the revision; call the returned func once the relay no longer holds the socket.
// deviceID is the user_devices id its token was minted under, "" for none. holder is the
// attachment id of the relay's current socket, "" for none.
//
// Both calls settle the record on what the relay holds, read under the session lock, so the
// sockets of a takeover may report in any order and the takeover never reads as a gap: while
// another socket holds the relay, that socket's own call does the recording.
//
// Both block on the database, and retry a failed write for a few seconds: nothing else
// would correct this session's record before its next client. Never call them under a lock.
// semantics: control-api.md §attachment
func (c *Coordinator) ClientAttached(sessionID, attachmentID, deviceID string, holder func() string) (detach func()) {
	key := strings.ToLower(sessionID)
	settle := func() bool {
		return c.changeAttachment(sessionID, func() (undo func()) {
			held := holder()
			c.life.stateMu.Lock()
			defer c.life.stateMu.Unlock()
			was, had := c.life.attached[key]
			switch {
			case held == attachmentID && was.id != attachmentID:
				c.life.attachSeq++
				c.life.attached[key] = attachedClient{id: attachmentID, deviceID: deviceID, seq: c.life.attachSeq}
			case held == "" && had:
				delete(c.life.attached, key)
			default:
				return nil
			}
			return restore(c.life.attached, key, was, had)
		})
	}
	record := func() {
		for try := 1; !settle() && try < 3; try++ {
			select {
			case <-c.ctx.Done():
				return
			case <-time.After(time.Second):
			}
		}
	}
	record()
	return record
}

// changeAttachment runs change under the session lock and bumps the revision. change returns
// how to undo what it did, nil for nothing done; undo runs under stateMu. It reports whether
// the record is settled, false for a change undone because its bump failed.
func (c *Coordinator) changeAttachment(sessionID string, change func() (undo func())) bool {
	unlock := c.life.sessLocks.lock(strings.ToLower(sessionID))
	undo := change()
	if undo == nil {
		unlock()
		return true
	}
	ctx, cancel := context.WithTimeout(c.ctx, 5*time.Second)
	err := c.store.bumpRevision(ctx, sessionID)
	cancel()
	if err != nil {
		// Serve the old value rather than the new one under the revision that served the old.
		c.life.stateMu.Lock()
		undo()
		c.life.stateMu.Unlock()
	}
	unlock()
	if err != nil {
		c.log.Warn("bump revision for attachment failed", "session_id", sessionID, "err", err)
		return false
	}
	c.wakeSession(sessionID)
	return true
}

// appLaunchState: an unrecognized value reads as absent (agent-api.md §session_metrics).
func appLaunchState(v *string) *string {
	if v == nil {
		return nil
	}
	switch *v {
	case "starting", "client_only", "game_running", "game_exited":
		return v
	}
	return nil
}

// setHostUp records an agent connect or disconnect and bumps the revision of
// every live session on that host: `reconnectable` moves, and every snapshot the
// previous connection wrote stops counting.
func (c *Coordinator) setHostUp(ctx context.Context, hostID string, up bool) {
	hostKey := strings.ToLower(hostID)
	unlock := c.life.hostLocks.lock(hostKey)
	c.life.stateMu.Lock()
	if up {
		c.life.hostConn[hostKey] = newCmdID()
	} else if _, ok := c.life.hostConn[hostKey]; !ok {
		c.life.stateMu.Unlock()
		unlock()
		return
	} else {
		delete(c.life.hostConn, hostKey)
	}
	c.life.stateMu.Unlock()
	ids, err := c.store.bumpHostRevisions(ctx, hostID)
	unlock()
	if err != nil {
		c.log.Warn("lifecycle revision bump failed", "host_id", hostID, "err", err)
		return
	}
	for _, id := range ids {
		c.wakeSession(id)
	}
}

// BumpRevisions gives every non-terminal session a new revision at startup:
// this process starts with none of the last one's process-local state, so what
// it serves differs under the same row. Terminal envelopes are pure-row and
// stay untouched.
func (c *Coordinator) BumpRevisions(ctx context.Context) error {
	_, err := c.store.pool.Exec(ctx, `WITH t AS (SELECT id FROM sessions
		WHERE state NOT IN ('stopped','failed') ORDER BY id FOR UPDATE)
		UPDATE sessions SET revision = revision FROM t WHERE sessions.id = t.id`)
	return err
}

// changeDisplay applies a display-cache change and bumps the session's revision
// when it changed what stream.* serves.
func (c *Coordinator) changeDisplay(sessionID string, fn func()) {
	key := strings.ToLower(sessionID)
	unlock := c.life.sessLocks.lock(key)
	before, _ := c.display.get(sessionID)
	fn()
	after, _ := c.display.get(sessionID)
	if reflect.DeepEqual(before, after) {
		unlock()
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	err := c.store.bumpRevision(ctx, sessionID)
	unlock()
	if err != nil {
		c.log.Warn("lifecycle revision bump failed", "session_id", sessionID, "err", err)
		return
	}
	c.wakeSession(sessionID)
}

type servedTransport struct {
	revision int64
	usable   bool
}

// settleServed makes the changes that only a read notices, before the envelope is derived, and
// reports whether it bumped the revision. Call it under the locks of readSessionLifecycle.
func (c *Coordinator) settleServed(ctx context.Context, s Session) (Session, bool, error) {
	s, latched := c.latchRevealDeadline(ctx, s)
	s, moved, err := c.fenceTransportUsable(ctx, s)
	return s, latched || moved, err
}

// fenceTransportUsable gives a changed transportUsable a new revision: one revision never
// serves both values, whichever of several concurrent reads gets here first.
func (c *Coordinator) fenceTransportUsable(ctx context.Context, s Session) (Session, bool, error) {
	key := strings.ToLower(s.ID)
	bumped := false
	for !s.State.IsTerminal() && s.Transport == transportWebTransport {
		now := servedTransport{s.Revision, s.transportUsable}
		c.life.stateMu.Lock()
		last, ok := c.life.transportServed[key]
		if !ok || last.revision < now.revision || last == now {
			c.life.transportServed[key] = now
			c.life.stateMu.Unlock()
			break
		}
		c.life.stateMu.Unlock()
		// The row is older than one already served, or the value moved under one revision.
		if last.revision == now.revision {
			wrote, err := c.store.bumpRevisionFrom(ctx, s.ID, s.Revision)
			if err != nil {
				// Serve the old value rather than the new one under the revision that served the old.
				c.log.Warn("bump revision for a moved webtransport endpoint failed", "session_id", s.ID, "err", err)
				s.transportUsable = last.usable
				break
			}
			bumped = bumped || wrote
		}
		fresh, err := c.store.getServed(ctx, s.ID)
		if err != nil {
			return Session{}, false, err
		}
		s = fresh
	}
	return s, bumped, nil
}

// latchRevealDeadline opens a running generation's reveal once its deadline has
// passed, as a row write, so the change carries its own revision. Call it under
// readLifecycle before the derive; it returns the row to serve and whether a
// write happened (caller wakes SSE subscribers after releasing locks).
func (c *Coordinator) latchRevealDeadline(ctx context.Context, s Session) (Session, bool) {
	if s.State != StateRunning || s.Kind == "parked" || s.RevealReason != nil || s.RevealDeadlineAt == nil || time.Now().Before(*s.RevealDeadlineAt) {
		return s, false
	}
	if snap := generationSnapshot(s); snap != nil && snap.Revealed {
		return s, false
	}
	latched, err := c.store.latchRevealDeadline(ctx, s.ID)
	if err != nil {
		c.log.Warn("reveal deadline latch failed", "session_id", s.ID, "err", err)
		return s, false
	}
	if latched {
		if fresh, err := c.store.getServed(ctx, s.ID); err == nil {
			return fresh, true
		}
		return s, true
	}
	return s, false
}

// latchLegacyReveal applies the reveal triggers of an agent without
// session_lifecycle_v1 to a session_state it reported (rule 5 in #1760).
func (c *Coordinator) latchLegacyReveal(ctx context.Context, m agentws.SessionStateMsg, sess Session) {
	if m.LifecycleV1 || sess.State != StateRunning || sess.Kind == "parked" || sess.RevealReason != nil {
		return
	}
	presented := m.Detail == appDetailPresented
	if !presented && (m.Detail == appDetailBooting || sess.Generation != 1) {
		return
	}
	if err := c.store.latchLegacyReveal(ctx, sess.ID, presented); err != nil {
		c.log.Warn("legacy reveal latch failed", "session_id", sess.ID, "err", err)
	}
}

// AgentLifecycle stores an agent's session_lifecycle snapshot. The agentws handler
// calls it only for the host's current connection that advertised
// session_lifecycle_v1, which is the fence on the writer.
func (c *Coordinator) AgentLifecycle(ctx context.Context, hostID string, m agentws.SessionLifecycleMsg) {
	if !isValidUUID(m.SessionID) || m.SwapID != nil && !isValidUUID(*m.SwapID) {
		c.dropSnapshot(m.SessionID, "malformed ids")
		return
	}
	// Read side on this host only: serializes against setHostUp(hostID) so a
	// stale connection cannot write after host disconnect bumped revisions.
	hostKey := strings.ToLower(hostID)
	unlockHost := c.life.hostLocks.rlock(hostKey)
	c.life.stateMu.RLock()
	conn := c.life.hostConn[hostKey]
	c.life.stateMu.RUnlock()
	if conn == "" {
		unlockHost()
		c.dropSnapshot(m.SessionID, "no current connection for the host")
		return
	}
	m.Type = ""
	doc, err := json.Marshal(agentSnapshot{SessionLifecycleMsg: m, Conn: conn})
	if err != nil {
		unlockHost()
		c.dropSnapshot(m.SessionID, "unencodable")
		return
	}
	ok, err := c.store.acceptLifecycleSnapshot(ctx, m.SessionID, hostID, m.SwapID, doc)
	unlockHost()
	if err != nil {
		c.log.Warn("session_lifecycle write failed", "session_id", m.SessionID, "err", err)
		return
	}
	if !ok {
		c.dropSnapshot(m.SessionID, "swap_id is not the committed swap, or the session is not this host's live session")
		return
	}
	c.wakeSession(m.SessionID)
}

func (c *Coordinator) dropSnapshot(sessionID, why string) {
	n := c.life.dropped.Add(1)
	c.log.Info("session_lifecycle snapshot dropped", "session_id", sessionID, "why", why, "dropped_total", n)
}

// --- store ---------------------------------------------------------------------

func (s *Store) bumpRevision(ctx context.Context, id string) error {
	if !isValidUUID(id) {
		return nil
	}
	_, err := s.pool.Exec(ctx, `UPDATE sessions SET revision = revision WHERE id = $1::uuid`, id)
	return err
}

// bumpRevisionFrom bumps only a row still at revision from, so concurrent readers of one change
// write once; it reports whether this call wrote.
func (s *Store) bumpRevisionFrom(ctx context.Context, id string, from int64) (bool, error) {
	tag, err := s.pool.Exec(ctx, `UPDATE sessions SET revision = revision WHERE id = $1::uuid AND revision = $2`, id, from)
	return tag.RowsAffected() > 0, err
}

func (s *Store) bumpHostRevisions(ctx context.Context, hostID string) ([]string, error) {
	if !isValidUUID(hostID) {
		return nil, nil
	}
	rows, err := s.pool.Query(ctx, `WITH t AS (SELECT id FROM sessions
		WHERE host_id = $1::uuid AND state NOT IN ('stopped','failed') ORDER BY id FOR UPDATE)
		UPDATE sessions SET revision = revision FROM t WHERE sessions.id = t.id RETURNING sessions.id::text`, hostID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var ids []string
	for rows.Next() {
		var id string
		if err := rows.Scan(&id); err != nil {
			return nil, err
		}
		ids = append(ids, id)
	}
	return ids, rows.Err()
}

func (s *Store) latchRevealDeadline(ctx context.Context, id string) (bool, error) {
	tag, err := s.pool.Exec(ctx, `UPDATE sessions
		SET reveal_reason = CASE WHEN generation > 1 THEN 'swap_budget' ELSE 'deadline' END
		WHERE id = $1::uuid AND state = 'running' AND kind = 'play'
		  AND reveal_reason IS NULL AND reveal_deadline_at <= now()
		  AND NOT (
		      COALESCE((agent_lifecycle->>'revealed')::boolean, false)
		      AND NULLIF(agent_lifecycle->>'swap_id', '')::uuid IS NOT DISTINCT FROM swap_id
		  )`, id)
	return tag.RowsAffected() == 1, err
}

// latchLegacyReveal: `app presented` opens any generation; any other running
// detail opens only the launch generation.
func (s *Store) latchLegacyReveal(ctx context.Context, id string, presented bool) error {
	_, err := s.pool.Exec(ctx, `UPDATE sessions SET reveal_reason = 'legacy'
		WHERE id = $1::uuid AND state = 'running' AND kind = 'play' AND reveal_reason IS NULL AND ($2 OR generation = 1)`, id, presented)
	return err
}

// acceptLifecycleSnapshot stores a snapshot stamped with the committed swap_id
// (amendment 108: an in-flight stamp is dropped); false when the fence refused it.
func (s *Store) acceptLifecycleSnapshot(ctx context.Context, id, hostID string, swapID *string, doc []byte) (bool, error) {
	tag, err := s.pool.Exec(ctx, `UPDATE sessions SET agent_lifecycle = $4
		WHERE id = $1::uuid AND host_id = $2::uuid AND state NOT IN ('stopped','failed')
		  AND $3::uuid IS NOT DISTINCT FROM swap_id`,
		id, hostID, swapID, doc)
	if err != nil {
		return false, fmt.Errorf("store session_lifecycle: %w", err)
	}
	return tag.RowsAffected() == 1, nil
}

// beginSwapSQL is the SET clause, with the target app as $3, that mints a swap's
// swap_id in the same write as its `swapping` guard, and swapAdmitSQL the WHERE
// that refuses it while another is in progress (amendment 108 erratum).
const (
	beginSwapSQL = `last_swap = jsonb_build_object('swap_id', gen_random_uuid()::text,
	'target_app_id', $3::text, 'outcome', 'in_progress', 'generation', generation)`
	swapAdmitSQL = `(last_swap IS NULL OR last_swap->>'outcome' <> 'in_progress')`
)

// pendingSwapID reads back the swap_id the guard minted.
func pendingSwapID(s Session) string {
	var ls struct {
		SwapID  string `json:"swap_id"`
		Outcome string `json:"outcome"`
	}
	if json.Unmarshal(s.LastSwap, &ls) != nil || ls.Outcome != "in_progress" {
		return ""
	}
	return ls.SwapID
}

// resolveSwap records an in-progress swap's outcome without a commit (rejected,
// rolled_back); swapID "" matches whichever swap is in progress.
func (s *Store) resolveSwap(ctx context.Context, id, swapID, outcome string) error {
	if !isValidUUID(id) {
		return nil
	}
	_, err := s.pool.Exec(ctx, `UPDATE sessions SET last_swap = jsonb_set(last_swap, '{outcome}', to_jsonb($3::text))
		WHERE id = $1::uuid AND last_swap->>'outcome' = 'in_progress' AND ($2 = '' OR last_swap->>'swap_id' = $2)`,
		id, swapID, outcome)
	return err
}

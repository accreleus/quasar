// lifecycle.go — the typed lifecycle fields of the session resource (#1760).
// deriveLifecycle is the one place they are computed; GET and (later) SSE share it.
package session

import (
	"context"
	"encoding/json"
	"fmt"
	"reflect"
	"sync"
	"sync/atomic"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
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
	// AppLaunchState is the last metrics sample's, the fallback with no valid snapshot.
	AppLaunchState *string
}

func deriveLifecycle(s Session, local lifecycleLocal) lifecycleResp {
	out := lifecycleResp{
		Revision:   s.Revision,
		Generation: s.Generation,
		LastSwap:   s.LastSwap,
		NeedsUser:  json.RawMessage("null"),
		Budgets: budgetsResp{
			StartTimeoutS:     int(local.StartTimeout / time.Second),
			SwapReadyTimeoutS: int(swapUnresolvedAfter / time.Second),
		},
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
			out.Budgets.AppBootTimeoutS, out.Budgets.RevealCapS = snap.AppBootTimeoutS, snap.RevealCapS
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
	live := s.State == StateRunning && local.AgentConn != ""
	out.Reconnectable = reconnectableResp{Signaling: live, Transport: live && s.Transport == "webtransport"}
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
	out.LaunchPhase = launchPhase(s, out.ReadyToReveal)
	if out.LaunchPhase == nil {
		out.NeedsUser = json.RawMessage("null")
	}
	return out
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

// lifecycleLock orders a reader's row read before its process-local read, and a
// writer's process-local change together with its revision bump, so one revision
// never serves two envelopes. shortcut: one RWMutex for every session where the
// spec says per-session; split it if the write side ever contends.
type lifecycleLock struct {
	mu       sync.RWMutex
	hostConn map[string]string // host -> this process's id for its current agent connection, under mu
	// appLaunch is each session's last session_metrics.app_launch_state, under mu.
	appLaunch map[string]string
	// dropped counts session_lifecycle snapshots refused by the swap_id fence.
	dropped atomic.Int64
}

func newLifecycleLock() *lifecycleLock {
	return &lifecycleLock{hostConn: map[string]string{}, appLaunch: map[string]string{}}
}

// readLifecycle runs a session read and its derive under the read side.
func (c *Coordinator) readLifecycle(fn func()) {
	c.life.mu.RLock()
	defer c.life.mu.RUnlock()
	fn()
}

// lifecycleLocal must be called under readLifecycle.
func (c *Coordinator) lifecycleLocal(s Session) lifecycleLocal {
	local := lifecycleLocal{StartTimeout: c.startToRunningTimeout}
	if s.HostID != nil {
		local.AgentConn = c.life.hostConn[*s.HostID]
	}
	if v, ok := c.life.appLaunch[s.ID]; ok {
		local.AppLaunchState = &v
	}
	return local
}

// noteAppLaunchState keeps a metrics sample's app_launch_state (an unknown value
// is absent) and bumps the revision when it changed.
func (c *Coordinator) noteAppLaunchState(ctx context.Context, sessionID string, v *string) {
	v = appLaunchState(v)
	changed := false
	c.life.mu.Lock()
	old, had := c.life.appLaunch[sessionID]
	if !(v == nil && !had || v != nil && had && old == *v) {
		if v == nil {
			delete(c.life.appLaunch, sessionID)
		} else {
			c.life.appLaunch[sessionID] = *v
		}
		if err := c.store.bumpRevision(ctx, sessionID); err != nil {
			c.log.Warn("bump revision for app_launch_state failed", "session_id", sessionID, "err", err)
		} else {
			changed = true
		}
	}
	c.life.mu.Unlock()
	if changed {
		c.wakeSession(sessionID)
	}
}

func (c *Coordinator) forgetAppLaunchState(sessionID string) {
	c.life.mu.Lock()
	delete(c.life.appLaunch, sessionID)
	c.life.mu.Unlock()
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
	c.life.mu.Lock()
	if up {
		c.life.hostConn[hostID] = newCmdID()
	} else if _, ok := c.life.hostConn[hostID]; !ok {
		c.life.mu.Unlock()
		return
	} else {
		delete(c.life.hostConn, hostID)
	}
	ids, err := c.store.bumpHostRevisions(ctx, hostID)
	c.life.mu.Unlock()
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
	c.life.mu.Lock()
	defer c.life.mu.Unlock()
	_, err := c.store.pool.Exec(ctx, `UPDATE sessions SET revision = revision WHERE state NOT IN ('stopped','failed')`)
	return err
}

// changeDisplay applies a display-cache change and bumps the session's revision
// when it changed what stream.* serves.
func (c *Coordinator) changeDisplay(sessionID string, fn func()) {
	c.life.mu.Lock()
	before, _ := c.display.get(sessionID)
	fn()
	after, _ := c.display.get(sessionID)
	if reflect.DeepEqual(before, after) {
		c.life.mu.Unlock()
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	err := c.store.bumpRevision(ctx, sessionID)
	c.life.mu.Unlock()
	if err != nil {
		c.log.Warn("lifecycle revision bump failed", "session_id", sessionID, "err", err)
		return
	}
	c.wakeSession(sessionID)
}

// latchRevealDeadline opens a running generation's reveal once its deadline has
// passed, as a row write, so the change carries its own revision. Call it under
// readLifecycle before the derive; it returns the row to serve.
func (c *Coordinator) latchRevealDeadline(ctx context.Context, s Session) Session {
	if s.State != StateRunning || s.Kind == "parked" || s.RevealReason != nil || s.RevealDeadlineAt == nil || time.Now().Before(*s.RevealDeadlineAt) {
		return s
	}
	if snap := generationSnapshot(s); snap != nil && snap.Revealed {
		return s
	}
	latched, err := c.store.latchRevealDeadline(ctx, s.ID)
	if err != nil {
		c.log.Warn("reveal deadline latch failed", "session_id", s.ID, "err", err)
		return s
	}
	if latched {
		if fresh, err := c.store.Get(ctx, s.ID); err == nil {
			return fresh
		}
	}
	return s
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
	// Read side: this changes the row, and the row carries its own revision.
	c.life.mu.RLock()
	conn := c.life.hostConn[hostID]
	if conn == "" {
		c.life.mu.RUnlock()
		c.dropSnapshot(m.SessionID, "no current connection for the host")
		return
	}
	m.Type = ""
	doc, err := json.Marshal(agentSnapshot{SessionLifecycleMsg: m, Conn: conn})
	if err != nil {
		c.life.mu.RUnlock()
		c.dropSnapshot(m.SessionID, "unencodable")
		return
	}
	ok, err := c.store.acceptLifecycleSnapshot(ctx, m.SessionID, hostID, m.SwapID, doc)
	c.life.mu.RUnlock()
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

func (s *Store) bumpHostRevisions(ctx context.Context, hostID string) ([]string, error) {
	if !isValidUUID(hostID) {
		return nil, nil
	}
	rows, err := s.pool.Query(ctx, `UPDATE sessions SET revision = revision
		WHERE host_id = $1::uuid AND state NOT IN ('stopped','failed') RETURNING id::text`, hostID)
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

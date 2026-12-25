package session

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"log/slog"
	"sync"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/audit"
)

// Dispatch timeouts for the assign→start handshake; a missing ack fails the
// session (schema.md).
const (
	assignAckTimeout = 10 * time.Second
	startAckTimeout  = 10 * time.Second
	stopAckTimeout   = 10 * time.Second
)

// defaultStartToRunningTimeout bounds PROGRESS from acked-start to running,
// unlike startAckTimeout which bounds the ack itself. On expiry the watchdog
// fails the session, releasing its reservation, and tells the agent to tear down.
const defaultStartToRunningTimeout = 90 * time.Second

// assignTimeout is every wait between the start of the assign dispatch and the
// session leaving `assigned`, served as budgets.assign_timeout_s. A new wait on
// that path must be added here.
func (c *Coordinator) assignTimeout() time.Duration {
	return assignAckTimeout + startAckTimeout + c.startToRunningTimeout
}

// swapAckTimeout bounds the agent's ack of a session_swap_app command.
const swapAckTimeout = 10 * time.Second

// traceAckTimeout bounds the agent's ack of a session_trace command. The admin
// trace toggle is synchronous, so it also bounds the HTTP request.
const traceAckTimeout = 10 * time.Second

// Swap state_detail tokens. The agent emits the matching detail in its
// session_state callbacks; the control plane recognises them to drive app_id.
const (
	swapDetailInProgress = "swapping"      // swap underway (top-level state stays running)
	swapDetailComplete   = "swap complete" // agent: new app is live ⇒ commit app_id
	swapDetailRejected   = "swap rejected" // agent ack:false / undeliverable ⇒ no-op
	swapDetailRolledBack = "rolled back"   // substring of the agent's rollback detail
)

// App-boot state_detail tokens (#484), passed straight through to state_detail.
// Neither string may ever equal a swapDetail* constant: that is what keeps them
// from being mistaken for a swap commit and moving app_id.
const (
	appDetailBooting   = "app booting"   // agent: container up, app has not drawn yet
	appDetailPresented = "app presented" // agent: app committed its first top-level surface
)

// Dispatcher is the subset of agentws.Registry the coordinator needs to reach an
// agent. An interface (not the concrete type) keeps the coordinator testable.
type Dispatcher interface {
	Send(hostID string, v any) error
	SendWithAck(ctx context.Context, hostID, id string, v any) (agentws.AckResult, error)
}

// Coordinator owns the session lifecycle: launches (schedule, assign, start),
// mapping the agent's session_state callbacks onto the authoritative state
// machine, and reaping a host's sessions when its agent drops. Implements
// agentws.Events.
type Coordinator struct {
	store      *Store
	dispatcher Dispatcher
	log        *slog.Logger
	// startToRunningTimeout is the stuck-start watchdog window; a field, not the
	// const, so tests can shorten it.
	startToRunningTimeout time.Duration

	// The coordinator's lifecycle context. Background watchdogs derive from ctx so
	// they cancel on shutdown; Close() cancels it.
	ctx    context.Context
	cancel context.CancelFunc

	// auditor records the terminal-failure edge; nil in tests.
	auditor audit.Recorder

	// swapper owns the app-swap lifecycle and its pendingSwaps map + mutex.
	swapper *swapper
	// health owns the health-run tracking maps + mutex.
	health *healthEvaluator
	// display owns the per-session external-resolution cache and its mutex.
	// Ephemeral by design — see displayState.
	display *displayState
	// life orders lifecycle reads against process-local changes (lifecycle.go).
	life *lifecycleLock
	// events wakes the session event streams (events.go).
	events *eventHub

	// homes is the P5-02 storage seam; nil means no provider, and managed-home
	// launches then fail loudly (WithHomeProvider).
	homes      HomeProvider
	lazyImages LazyImagePreparer

	// micSettings is the mic-capture instance gate (migration 0049). Unlike
	// HomeProvider, nil is NOT loud: it resolves fail-closed to "never granted",
	// so an unwired deployment behaves as if the setting were off.
	micSettings MicCaptureProvider

	// jobs closes the job runs the host's previous agent process was executing,
	// on re-register (#492). nil is a quiet no-op.
	jobs JobReclaimer

	// agents answers "is this host's agent connected right now"; see
	// AgentConnectivity. nil keeps UncordonHost on the status column alone.
	agents AgentConnectivity

	// certRuns tracks in-flight certification runs; one per host at a time.
	certRuns *certRunManager

	// stopRequested is when this process first saw each session go `stopping`:
	// AgentHeartbeat's re-send grace. In memory, never sessions.updated_at, which
	// the session's owner can keep fresh (UpdateSessionNegotiatedCodec accepts a
	// stopping row). A restart loses it, which reads as past the grace.
	stopMu        sync.Mutex
	stopRequested map[string]time.Time
	// adopterStops: runtime id -> the adopting row failed on a lost start ack and
	// its stop sent, until that row's own proof (under stopMu). Entries older than
	// homeHoldSettleWindow are pruned when one is added. A restart loses it, and
	// nothing restores a hold that already cleared: heartbeat and reconcile only
	// resend stops (shortcut: in memory like stopRequested, #1615).
	adopterStops map[string]adopterStop
	// unappliedProofs tracks runtime ids whose qualified terminal proof failed
	// to apply in the DB (hostID -> set of runtime sessionIDs) for the live
	// process, guarding endHeldPlay against reparking a smaller fresh build at
	// the declined runtime's dimensions until a retried proof succeeds (under
	// stopMu).
	unappliedProofs map[string]map[string]struct{}
	// holdLogged: teardown-held session id -> when logTeardownHolds last named
	// it (under stopMu).
	holdLogged map[string]time.Time

	// forgetters hold per-session in-memory state to drop when a session goes
	// terminal (#402). Written once at construction, read-only after, so no lock
	// here; each implementation owns its own.
	forgetters []SessionForgetter

	// ConsoleReeval fires (hostID, sessionID) whenever a session goes terminal,
	// wired to agentws.Handler.ConsoleSessionTerminated. A plain func field, not
	// an agentws import: session implements agentws.Events, so the reverse edge
	// would cycle. nil is a valid no-op, and it is only ever called after the
	// transition commits — never on the lifecycle transaction's critical path.
	ConsoleReeval func(ctx context.Context, hostID, sessionID string)

	// ConsoleRecheck re-runs console auto-start on a host with no session end to
	// record; wired to agentws.Handler.ConsoleHoldReleased. nil is a no-op.
	ConsoleRecheck func(ctx context.Context, hostID string)
}

// NewCoordinator builds a Coordinator.
func NewCoordinator(store *Store, dispatcher Dispatcher, log *slog.Logger, opts ...CoordinatorOption) *Coordinator {
	c := &Coordinator{
		store:                 store,
		dispatcher:            dispatcher,
		log:                   log,
		startToRunningTimeout: defaultStartToRunningTimeout,
		stopRequested:         make(map[string]time.Time),
		adopterStops:          make(map[string]adopterStop),
		unappliedProofs:       make(map[string]map[string]struct{}),
	}
	c.ctx, c.cancel = context.WithCancel(context.Background())
	for _, o := range opts {
		o(c)
	}
	c.swapper = newSwapper(c.store, c.dispatcher, c.log, c.swapSpec, c.supersedeParkedHolder)
	c.health = newHealthEvaluator(c.store, c.log, func(id, reason string, detail *string) {
		c.failSessionIf(id, nil, reason, detail, EndReasonStreamUnsustainable)
	})
	c.display = newDisplayState()
	c.life = newLifecycleLock()
	c.events = newEventHub(c.store, c.log)
	c.store.setWake(c.wakeSession)
	drives := func(hostID string) bool { return dispatcherDrives(c.dispatcher, hostID, nil) }
	c.store.drivesSupported.Store(&drives)
	c.swapper.wake = c.wakeSession
	c.health.effectiveSize = c.display.externalSizeOf
	c.certRuns = newCertRunManager()
	return c
}

// wakeSession notifies any open SSE streams for sessionID directly.
func (c *Coordinator) wakeSession(sessionID string) {
	if c.events != nil {
		c.events.wake(sessionID)
	}
}

// Close cancels the lifecycle context, stopping in-flight watchdogs. Idempotent.
func (c *Coordinator) Close() {
	if c.cancel != nil {
		c.cancel()
	}
	c.events.Close()
}

// forgetTerminalSession drops per-session in-memory state from every registered
// forgetter (#402), at the same four terminal sites as healthEvaluator.forget:
// each collaborator's own eviction path is driven by its own protocol, so a
// session ending any other way leaks an entry. Called with no lock held; it
// takes stopMu and each forgetter's own mutex, one at a time.
func (c *Coordinator) forgetTerminalSession(sessionID string) {
	c.stopMu.Lock()
	delete(c.stopRequested, sessionID)
	c.stopMu.Unlock()
	for _, f := range c.forgetters {
		if f != nil {
			f.Forget(sessionID)
		}
	}
}

type adopterStop struct {
	adopter string
	at      time.Time
}

// noteAdopterStop records that adopter's stop is in flight for the runtime it
// adopts, pruning records no proof can still need.
func (c *Coordinator) noteAdopterStop(runtime, adopter string) {
	c.stopMu.Lock()
	for rt, a := range c.adopterStops {
		if time.Since(a.at) > homeHoldSettleWindow {
			delete(c.adopterStops, rt)
		}
	}
	c.adopterStops[runtime] = adopterStop{adopter, time.Now()}
	c.stopMu.Unlock()
}

// adopterStopMarked answers, for a runtime whose proof is arriving, whether a row
// is its failed adopter with the stop still in flight (its hold passes to that
// row). It only reads: dropAdopterStop consumes the record after the proof commits.
func (c *Coordinator) adopterStopMarked(runtime string) func(string) bool {
	return func(adopter string) bool {
		c.stopMu.Lock()
		defer c.stopMu.Unlock()
		a, ok := c.adopterStops[runtime]
		return ok && a.adopter == adopter && time.Since(a.at) <= homeHoldSettleWindow
	}
}

func (c *Coordinator) dropAdopterStop(runtime string) {
	c.stopMu.Lock()
	delete(c.adopterStops, runtime)
	c.stopMu.Unlock()
}

// adopterProven drops the records of an adopter that has answered its stop.
func (c *Coordinator) adopterProven(adopter string) {
	c.stopMu.Lock()
	for rt, a := range c.adopterStops {
		if a.adopter == adopter {
			delete(c.adopterStops, rt)
		}
	}
	c.stopMu.Unlock()
}

func (c *Coordinator) recordUnappliedProof(hostID, runtimeID string) {
	c.stopMu.Lock()
	set := c.unappliedProofs[hostID]
	if set == nil {
		set = make(map[string]struct{})
		c.unappliedProofs[hostID] = set
	}
	set[runtimeID] = struct{}{}
	c.stopMu.Unlock()
}

func (c *Coordinator) clearUnappliedProof(hostID, runtimeID string) {
	c.stopMu.Lock()
	if set := c.unappliedProofs[hostID]; set != nil {
		delete(set, runtimeID)
		if len(set) == 0 {
			delete(c.unappliedProofs, hostID)
		}
	}
	c.stopMu.Unlock()
}

func (c *Coordinator) unappliedProofsForHost(hostID string) []string {
	c.stopMu.Lock()
	defer c.stopMu.Unlock()
	set := c.unappliedProofs[hostID]
	if len(set) == 0 {
		return nil
	}
	out := make([]string, 0, len(set))
	for id := range set {
		out = append(out, id)
	}
	return out
}

// noteStopRequested keeps the first time only: a repeated stop must not restart
// the grace.
func (c *Coordinator) noteStopRequested(sessionID string) {
	c.stopMu.Lock()
	if _, ok := c.stopRequested[sessionID]; !ok {
		c.stopRequested[sessionID] = time.Now()
	}
	c.stopMu.Unlock()
}

// stopInGrace reports whether this process saw the stop begin less than
// stopAckTimeout ago. No record is not in grace.
func (c *Coordinator) stopInGrace(sessionID string) bool {
	c.stopMu.Lock()
	at, ok := c.stopRequested[sessionID]
	c.stopMu.Unlock()
	return ok && time.Since(at) < stopAckTimeout
}

// Swap also supersedes the owner's parked session when the target is outside
// its Steam family (control-api.md §Warm Steam, "Non-Steam apps").
func (c *Coordinator) Swap(ctx context.Context, sessionID, newAppID string) (Session, error) {
	sess, err := c.swapper.Swap(ctx, sessionID, newAppID)
	if err == nil {
		keep := ""
		if app, err := c.store.GetLaunchApp(ctx, newAppID); err == nil && app.SteamFamily {
			keep = homeAppID(app)
		}
		c.supersedeParked(ctx, sess.UserID, keep, "")
	}
	return sess, err
}

func (c *Coordinator) EvaluateClientHealth(ctx context.Context, sessionID string, sample ClientHealthSample) {
	c.health.EvaluateClientHealth(ctx, sessionID, sample)
}

// Launch is the profile-less entry point: tier selection capped by app defaults,
// beaten by explicit overrides. It returns as soon as the reservation commits
// (control-api.md); the client polls GET for starting→running. Errors:
// ErrNotFound (404), ErrNoHostAvailable / ErrCapacityExhausted (503, no row).
func (c *Coordinator) Launch(ctx context.Context, userID, appID string, ov StreamOverride) (LaunchResult, error) {
	return c.LaunchByProfile(ctx, userID, LaunchParams{AppID: appID, Override: ov})
}

// Stop transitions to stopping and tells the agent to tear down; the agent
// confirms via AgentState. Idempotent on a terminal session.
func (c *Coordinator) Stop(ctx context.Context, sessionID, reason string) (Session, error) {
	return c.stopAs(ctx, sessionID, nil, reason, endReasonForStop(reason), true)
}

// StopAs is Stop recording endReason rather than the one reason implies (an
// admin stopping another user's session sends user_requested to the agent).
func (c *Coordinator) StopAs(ctx context.Context, sessionID, reason, endReason string) (Session, error) {
	return c.stopAs(ctx, sessionID, nil, reason, endReason, true)
}

// StopByAdmin stops a session as an admin's DELETE /v1/sessions/{id} does, without awaiting the
// agent's ack.
func (c *Coordinator) StopByAdmin(ctx context.Context, sessionID string) error {
	_, err := c.stopAs(ctx, sessionID, nil, stopReasonUserRequested, EndReasonAdminStopped, false)
	if errors.Is(err, errStopNotDelivered) {
		return nil // AgentHeartbeat re-sends it
	}
	return err
}

// errStopNotDelivered: the row is `stopping` but the non-awaited session_stop
// did not reach the agent's queue. AgentHeartbeat re-sends it.
var errStopNotDelivered = errors.New("session_stop not delivered")

// A non-nil only stops the session while that still holds for its row
// (errSessionMoved otherwise); see Store.transition. With awaitAck false a failed
// dispatch returns the committed session together with errStopNotDelivered.
func (c *Coordinator) stop(ctx context.Context, sessionID string, only rowGuard, reason string, awaitAck bool) (Session, error) {
	return c.stopAs(ctx, sessionID, only, reason, endReasonForStop(reason), awaitAck)
}

func (c *Coordinator) stopAs(ctx context.Context, sessionID string, only rowGuard, reason, endReason string, awaitAck bool) (Session, error) {
	sess, err := c.store.Get(ctx, sessionID)
	if err != nil {
		return Session{}, err
	}
	sessionID = sess.ID // canonical spelling: stopRequested is keyed on it (#1100)
	if sess.State.IsTerminal() {
		return sess, nil
	}

	sess, err = c.store.transition(ctx, sessionID, "", only, StateStopping, strptr("stop requested"), nil, nil, &reason, &endReason)
	if errors.Is(err, ErrInvalidTransition) {
		// The session ended between the read and the row lock: already terminal, as above.
		if cur, getErr := c.store.Get(ctx, sessionID); getErr == nil && cur.State.IsTerminal() {
			return cur, nil
		}
	}
	if err != nil {
		return Session{}, err
	}
	c.noteStopRequested(sessionID)
	c.wakeSession(sessionID)

	if sess.HostID != nil {
		cmd := agentws.SessionStopCmd{Type: "session_stop", ID: newCmdID(), SessionID: sessionID, Reason: reason}
		// Best-effort: if the agent is gone the host-disconnect reaper already
		// drove this session terminal, and a stop a connected agent never took
		// is re-sent by AgentHeartbeat.
		if awaitAck {
			actx, cancel := context.WithTimeout(ctx, stopAckTimeout)
			defer cancel()
			_, err = c.dispatcher.SendWithAck(actx, *sess.HostID, cmd.ID, cmd)
		} else {
			err = c.dispatcher.Send(*sess.HostID, cmd)
		}
		if err != nil {
			c.log.Warn("session_stop dispatch failed", "session_id", sessionID, "err", err)
			if !awaitAck {
				return sess, fmt.Errorf("%w: %v", errStopNotDelivered, err)
			}
		}
	}
	return sess, nil
}

// commandOK sends a command and waits for its ack, failing the session on
// rejection/timeout/disconnect. Returns true iff the agent accepted.
func (c *Coordinator) commandOK(hostID, id string, cmd any, timeout time.Duration, sessionID, what string) bool {
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	res, err := c.dispatcher.SendWithAck(ctx, hostID, id, cmd)
	if err != nil {
		c.failCommand(sessionID, fmt.Sprintf("%s dispatch failed: %v", what, err))
		return false
	}
	if !res.OK {
		c.failCommand(sessionID, fmt.Sprintf("agent rejected %s: %s", what, res.Error))
		return false
	}
	return true
}

// failCommand records a refused command as the session's failure, unless a stop
// owns the row. A stop that lands while the ack is in flight makes the agent
// drop the pending assignment and refuse the command for an id it no longer
// has (#1451); that refusal is the stop's outcome, and failing the session
// would report the user's own stop as a launch error.
func (c *Coordinator) failCommand(sessionID, reason string) {
	c.failCommandCoded(sessionID, reason, "")
}

func (c *Coordinator) failCommandCoded(sessionID, reason, code string) {
	if c.stopInGrace(sessionID) {
		c.log.Info("command refused during a stop; not failing the session",
			"session_id", sessionID, "reason", reason)
		return
	}
	c.failSessionCoded(sessionID, nil, reason, nil, "", code)
}

// failSession records reason as error_message, leaving state_detail unchanged
// on a row that does fail. A transition error (already terminal) is logged, not
// propagated.
func (c *Coordinator) failSession(sessionID, reason string) {
	c.failSessionWithDetail(sessionID, reason, nil)
}

// AgentHeartbeat reconciles this host against the agent's own list of running
// sessions (#128; agent-api.md §"Reconnection & reconciliation"). It is the
// other half of the grace window: the agent may keep sessions alive across a
// control-plane restart, so the control plane must LEARN which survived instead
// of assuming none did.
//
// Forward: a `running` row the agent no longer names is host-lost; a stopping
// row which had reached running is terminally stopped (reapSessions).
// Assigned/starting and pre-running stops remain launch-in-flight because the
// agent may legitimately list them before it reports running.
//
// Reverse: the agent runs something we have no running row for. Left alone that
// is an orphaned container holding a GPU. The runner's own idle reaper bounds it
// for ordinary sessions but is disabled for console sessions, so it would be
// unbounded on a console host.
//
// Dispatched with Send, NEVER SendWithAck: this runs synchronously inside the
// agent websocket read loop, and that same loop is what would have to read the
// ack — so an ack here could only ever time out.
func (c *Coordinator) AgentHeartbeat(ctx context.Context, hostID string, running []string) {
	// Missing/null is unknown; an explicit [] reports no live sessions.
	if running == nil {
		return
	}
	rows, err := c.store.RunningSessionIDsOnHost(ctx, hostID)
	if err != nil {
		c.log.Warn("heartbeat reconcile: list running sessions failed", "host_id", hostID, "err", err)
		return
	}
	reaped, err := c.store.ReapHeartbeatMissing(ctx, hostID, running)
	if err != nil {
		c.log.Warn("heartbeat reconcile: reap missing sessions failed", "host_id", hostID, "err", err)
		return
	}
	c.endReaped(ctx, reaped, "heartbeat_reconcile", "agent no longer running this session")
	// A session that ended before its host said so stays held while this list
	// names it; one it still names is sent the stop again below, as any session
	// with no live row.
	held, err := c.store.ReleaseTeardownHolds(ctx, hostID, running)
	c.teardownReleased(hostID, held, err)

	cpRunning := make(map[string]struct{}, len(rows))
	for _, id := range rows {
		cpRunning[id] = struct{}{}
	}
	live := make(map[string]struct{}, len(running))
	for _, id := range running {
		live[id] = struct{}{}
	}

	for sid := range live {
		if _, ok := cpRunning[sid]; ok {
			continue
		}
		hs, err := c.store.GetSessionHostState(ctx, sid)
		switch {
		case errors.Is(err, ErrNotFound):
			// Unknown to us entirely: stop it.
		case err != nil:
			continue
		case hs.State == StateAssigned || hs.State == StateStarting:
			// A launch in flight on this connection; not an orphan. The agent
			// inserts into its map at the session_start ack, before it reports
			// running, so it legitimately lists these.
			continue
		case hs.State == StateStopping:
			// A stop is normally already on its way, and re-sending one every
			// heartbeat during teardown would log an `error` stop over a user's
			// own. Past the grace either the command was lost (a full send queue, a
			// dropped frame, a launch that overtook it) or teardown is slow, where
			// the agent treats a repeat as a no-op.
			if c.stopInGrace(sid) {
				continue
			}
			c.log.Warn("agent still runs a session stopped past the grace; re-sending the stop",
				"host_id", hostID, "session_id", sid)
		case hs.State == StateRunning:
			// Unreachable today: the only writer of `running` is AgentState on
			// this same serialized read loop, so a running row would have been in
			// cpRunning. Explicit anyway -- falling through to a stop is the wrong
			// default for a live session if that ever changes.
			continue
		case hs.State == StateStopped && c.store.adoptedByLive(ctx, sid):
			// A claimed parked session: the agent lists it until the claim's start
			// adopts it, and a stop now would cold-start the play session. Once the
			// claim ends unadopted it is an orphan again.
			continue
		case hs.HostID != nil && *hs.HostID != hostID:
			c.log.Warn("agent reports another host's session; stopping its copy",
				"host_id", hostID, "session_id", sid)
		}
		cmd := agentws.SessionStopCmd{Type: "session_stop", ID: newCmdID(), SessionID: sid, Reason: "error"}
		if err := c.dispatcher.Send(hostID, cmd); err != nil {
			c.log.Warn("heartbeat reconcile: stop dispatch failed",
				"host_id", hostID, "session_id", sid, "err", err)
		}
	}

	// A session stopped before it started, whose stop was lost: the agent never
	// lists the id, so nothing above sees it, and ReapHeartbeatMissing keeps a
	// pre-running stop as launch-in-flight. The row would hold its encode slot
	// and its home for the life of the connection. Ask the agent instead: its
	// unknown-id path retires the id and reports `stopped` (without the ledger it
	// reports nothing; endUnsentStop ends those rows). Never terminal from here
	// first, or the slot reopens under a session_start still in flight.
	unstarted, err := c.store.StoppingNeverStartedOnHost(ctx, hostID)
	if err != nil {
		c.log.Warn("heartbeat reconcile: list unstarted stops failed", "host_id", hostID, "err", err)
		return
	}
	for _, sid := range unstarted {
		if _, listed := live[sid]; listed || c.stopInGrace(sid) {
			continue
		}
		cmd := agentws.SessionStopCmd{Type: "session_stop", ID: newCmdID(), SessionID: sid, Reason: "error"}
		if err := c.dispatcher.Send(hostID, cmd); err != nil {
			c.log.Warn("heartbeat reconcile: stop dispatch failed",
				"host_id", hostID, "session_id", sid, "err", err)
		}
	}
}

// endReaped is the bookkeeping for the rows a reap just ended. Only a lost
// session is a failure; a stopped one ends like any other.
func (c *Coordinator) endReaped(ctx context.Context, reaped []Session, reasonSource, reason string) {
	for _, sess := range reaped {
		if sess.State == StateFailed {
			c.recordSessionFailed(ctx, sess, "control_plane", nil, reason)
		}
		c.afterTerminal(sess, reasonSource)
		c.wakeSession(sess.ID)
	}
}

// failSessionWithDetail also stamps state_detail: web/src/lib/streamHealth.ts
// keys the client banner on a state_detail prefix, not on error_message. A nil
// detail leaves it untouched (COALESCE).
func (c *Coordinator) failSessionWithDetail(sessionID, reason string, detail *string) {
	c.failSessionIf(sessionID, nil, reason, detail, "")
}

// failSessionIf fails the session only while only holds for the locked row (nil:
// always), and reports whether this call moved the row. An empty endReason
// leaves end_reason to the derive default.
func (c *Coordinator) failSessionIf(sessionID string, only rowGuard, reason string, detail *string, endReason string) bool {
	return c.failSessionCoded(sessionID, only, reason, detail, endReason, "")
}

// failSessionCoded is failSessionIf with a failure_code the control plane writes itself
// ("" for none).
func (c *Coordinator) failSessionCoded(sessionID string, only rowGuard, reason string, detail *string, endReason, code string) bool {
	var er, fc *string
	if endReason != "" {
		er = &endReason
	}
	if code != "" {
		fc = &code
	}
	sess, err := c.store.transition(context.Background(), sessionID, "", only, StateFailed, detail, &reason, fc, nil, er)
	if errors.Is(err, errSessionMoved) {
		// The guard said no: the expected end of every healthy start watchdog (#1761), so not worth an Info line.
		c.log.Debug("session moved on; not failing it", "session_id", sessionID, "reason", reason, "err", err)
		return false
	}
	if errors.Is(err, ErrInvalidTransition) {
		c.log.Info("session moved on; not failing it", "session_id", sessionID, "reason", reason, "err", err)
		return false
	}
	if err != nil {
		c.log.Error("fail session", "session_id", sessionID, "reason", reason, "err", err)
		return false
	}
	// A stop that owned the row coerces the failure to `stopped` (CoerceReport):
	// that is the stop's end, not a failure.
	if sess.State != StateFailed {
		c.afterTerminal(sess, "control_plane")
		c.wakeSession(sessionID)
		return true
	}
	c.log.Warn("session failed", "session_id", sessionID, "reason", reason)
	c.recordSessionFailed(context.Background(), sess, "control_plane", fc, reason)
	// No telemetry prune: terminal FREEZES a failed session's last window for
	// post-mortem retention (internal/telemetry) rather than deleting it.
	// Drop every per-session in-memory map so none leaks an entry.
	c.health.forget(sessionID)
	c.display.forget(sessionID)
	c.swapper.forget(sessionID) // #405: any orphaned pending swap
	c.forgetAppLaunchState(sessionID)
	// #402: a failed session's browser may never have attached, so nothing else
	// evicts the relay's buffered signaling frames.
	c.forgetTerminalSession(sessionID)
	// A CP-internal fault reached the same terminal state an agent-reported
	// failure would, so re-eval console auto-start now rather than at the next
	// capacity report. After the transition commits.
	c.fireConsoleReeval(sess.HostID, sessionID)
	c.wakeSession(sessionID)
	return true
}

// WithAuditor wires the audit store so the terminal-failure edge is recorded.
func WithAuditor(rec audit.Recorder) CoordinatorOption {
	return func(c *Coordinator) { c.auditor = rec }
}

// Bounds on the two free-text fields that can reach a session.failed row.
// admin_activity.details has a 4096-byte CHECK and both of these are strings the
// agent (or a wrapped Go error) chose the length of, so a single unbounded one
// could cost the row its whole reason for existing. Cut here rather than at the
// store: truncating there would silently mangle a details map some other caller
// built deliberately.
const (
	maxAuditStateDetail = 512
	maxAuditReason      = 200
)

// recordSessionFailed writes the one audit row with NO acting admin — a failure
// is the instance's own event, which is what actor_user_id's nullability is for.
//
// reason is carried ONLY on the control-plane path, where nothing else records
// why: an agent-reported failure has failure_code plus the session row's
// error_message, but a dispatch rejection has only this string, and a
// session.failed with no explanation is a row an operator cannot act on.
func (c *Coordinator) recordSessionFailed(ctx context.Context, sess Session, source string, failureCode *string, reason string) {
	details := map[string]any{"reason_source": source}
	// app_id (#171, quasar-protocol "session.failed app_id" amendment): which app failed. Without it
	// an operator reading the audit feed cannot match a failure to its app;
	// session.launched already carries it. Both callers pass the Session that
	// store.Transition re-read, so AppID is always populated.
	if sess.AppID != "" {
		details["app_id"] = sess.AppID
	}
	if sess.HostID != nil {
		details["host_id"] = *sess.HostID
	}
	if sess.StateDetail != nil {
		details["state_detail"] = audit.TruncateBytes(*sess.StateDetail, maxAuditStateDetail)
	}
	if failureCode != nil {
		details["failure_code"] = audit.TruncateBytes(*failureCode, maxAuditStateDetail)
	}
	if reason != "" {
		details["reason"] = audit.TruncateBytes(reason, maxAuditReason)
	}
	audit.TryRecord(ctx, c.auditor, "", "session.failed", "session", sess.ID, details)
}

// fireConsoleReeval invokes ConsoleReeval, if wired, for a terminal session that
// was placed on a host. Decoupled from the transaction it follows: the callback
// does its own DB read and must never block or fail the state machine.
func (c *Coordinator) fireConsoleReeval(hostID *string, sessionID string) {
	if c.ConsoleReeval == nil || hostID == nil {
		return
	}
	go c.ConsoleReeval(context.Background(), *hostID, sessionID)
}

// newCmdID generates a per-connection-unique command id for ack correlation.
func newCmdID() string {
	b := make([]byte, 12)
	_, _ = rand.Read(b)
	return hex.EncodeToString(b)
}

// capAndPick is the precedence for one stream parameter: an explicit override
// wins and is passed through UNCAPPED (operator intent); otherwise the tier,
// capped at the app default so a 720p app never launches 1080p.
func capAndPick(override *int32, tierVal, appDefault int32) int32 {
	if override != nil && *override > 0 {
		return *override
	}
	if tierVal <= 0 {
		return appDefault
	}
	if tierVal < appDefault {
		return tierVal
	}
	return appDefault
}

func pick(override *int32, def int32) int32 {
	if override != nil && *override > 0 {
		return *override
	}
	return def
}

// pickProfile returns the per-launch H.264 profile override, or the
// constrained-baseline floor when none is supplied. The handler has already
// validated a non-empty override against ValidH264Profile.
func pickProfile(override *string) string {
	if override != nil && *override != "" {
		return *override
	}
	return "constrained-baseline"
}

// nativeHighEligible reports whether the caller's latest probe describes a
// native client that can decode the rung's target H.264 profile. It never errors
// and never blocks a launch, and every uncertainty resolves to NOT eligible,
// keeping the constrained-baseline floor: a nil probe or a non-native
// client_type is ineligible; a constrained-baseline target is the floor itself;
// an explicit decode.h264.profiles list decides; and with no decode matrix,
// "main" only, NEVER "high".
func nativeHighEligible(dp *DeviceProbe, target string) bool {
	if dp == nil || dp.ClientType != "native" {
		return false
	}
	if target == "" || target == "constrained-baseline" {
		return true
	}
	if len(dp.H264DecodeProfiles) > 0 {
		for _, p := range dp.H264DecodeProfiles {
			if p == target {
				return true
			}
		}
		return false
	}
	return target == "main"
}

// formatRungVerdicts renders a rung walk for the launch log: "id:codec" for an
// accepted rung, "id:codec!reason" for a rejected one.
func formatRungVerdicts(vs []rungVerdict) []string {
	out := make([]string, 0, len(vs))
	for _, v := range vs {
		if v.Reject == "" {
			out = append(out, v.ID+":"+v.Codec)
			continue
		}
		out = append(out, v.ID+":"+v.Codec+"!"+v.Reject)
	}
	return out
}

// probeDecodeHeight is the probe's measured decode ceiling for logging; 0 when
// unmeasured (in which case the decode-height clamp does not fire).
func probeDecodeHeight(dp *DeviceProbe) int32 {
	if dp == nil {
		return 0
	}
	return dp.MaxDecodeHeight
}

// keys returns a map's keys for logging (order unspecified; nil-safe).
func keys(m map[string]bool) []string {
	if len(m) == 0 {
		return nil
	}
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, k)
	}
	return out
}

func strptr(s string) *string { return &s }

func deref(s *string) string {
	if s == nil {
		return ""
	}
	return *s
}

func derefI32(i *int32) int32 {
	if i == nil {
		return -1
	}
	return *i
}

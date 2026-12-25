package agentws

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"sync"
	"sync/atomic"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/hostcfg"
	"github.com/gorilla/websocket"
)

// writeTimeout bounds a single frame write to a (possibly wedged) agent.
const writeTimeout = 10 * time.Second

// outBuffer is the per-connection outbound queue depth. Small: at N=1 the
// command rate is trivial; a full queue means a stuck agent and surfaces as an
// error the caller maps to a session failure.
const outBuffer = 32

var (
	// ErrAgentNotConnected is returned when no live agent connection exists for a
	// host (e.g. it dropped between scheduling and dispatch).
	ErrAgentNotConnected = errors.New("agent not connected")
	// ErrSendQueueFull is returned when an agent's outbound queue is saturated.
	ErrSendQueueFull = errors.New("agent send queue full")
)

// AckResult is the outcome of a command that requested an ack.
type AckResult struct {
	OK    bool
	Error string
}

// Registry tracks the live agent connections (one per host) and routes
// downstream commands to them, correlating acks back to waiters. It is the seam
// the session coordinator dispatches through; the coordinator never touches a
// websocket directly.
type Registry struct {
	mu         sync.Mutex
	conns      map[string]*conn // hostID → live connection
	lifecycles map[string]*hostLifecycle
	log        *slog.Logger
}

// hostLifecycle serializes only callbacks which can change a host's session
// lifecycle. It is reference-counted so a queued stale callback cannot race a
// replacement through a newly allocated lock after the old connection leaves.
type hostLifecycle struct {
	mu    sync.Mutex
	users int
}

// NewRegistry builds an empty Registry.
func NewRegistry(log *slog.Logger) *Registry {
	return &Registry{conns: make(map[string]*conn), lifecycles: make(map[string]*hostLifecycle), log: log}
}

// conn is one live agent connection. A single writer goroutine drains out; all
// sends enqueue onto it (gorilla allows only one concurrent writer).
type conn struct {
	hostID                    string
	terminalHomeCleanupV1     bool
	parkedSessionsV1          bool
	adoptRestreamV1           bool
	adoptRestreamTransportV1  bool
	sessionLifecycleV1        bool
	mediaClientV1             bool
	compatToolsV1             bool
	libraryDrivesV1           bool
	orderMu                   sync.Mutex // SendWithAckOrdered
	policyTyped               bool
	consoleReports            atomic.Int32 // capacity reports carrying console_capabilities
	compatReports             atomic.Int32 // capacity reports on a compat_tools_v1 connection
	policyIdle                bool
	policyRecoveryRelease     bool // restart executor that takes config_policy_release
	policyAccepted            []string
	policyAcknowledged        atomic.Bool
	policyInitialMapApplied   atomic.Bool
	policyInventoryDone       atomic.Bool
	policyInventoryBlocked    atomic.Bool
	policyInventoryUnknown    bool
	policyAttemptOutstanding  atomic.Bool
	policyInventoryID         string
	policyInventorySnapshotID string
	policyInventoryCursor     *string
	policyInventoryHeader     []byte
	policyInventorySuperseded map[string]bool // replaced on this connection while a page could still be on the wire
	policyAdoptionOwed        bool            // an adopted journal whose inventory request is not queued yet
	rh05RestartEntries        []hostcfg.JournalInventoryEntry
	rh05Snapshots             map[string]hostcfg.PolicySnapshot
	policyActiveSnapshots     atomic.Pointer[map[string]hostcfg.PolicySnapshot]
	policyOutstanding         map[string]ConfigPolicyStateMsg
	policyIssued              map[string]*hostcfg.PolicyOffer // next_session grants sent on this connection
	policyNudge               chan struct{}
	policySequence            map[string]uint64
	policySequenceContent     map[string][sha256.Size]byte
	policyUncertain           bool
	policyRefreshPending      bool
	policyDeliveryID          string
	policyDeliverySentAt      time.Time
	bootIncarnation           string
	connectionIncarnation     string
	ws                        *websocket.Conn
	out                       chan []byte
	done                      chan struct{}

	mu                       sync.Mutex
	closed                   bool
	acks                     map[string]chan AckResult
	imageCleanupV1           bool
	imageVersionsComplete    bool
	imageVersionsRevision    uint64
	imageVersionsObservedAt  time.Time
	imageVersions            []ImageVersionEntry
	imageReconcilePending    map[string]bool
	imageReconcileAwaiting   bool
	imageReconcileAwaitingID string
	imageReconciledRevision  uint64
	imageReconciledRequestID string
}

// SupportsTypedSettings describes the current authenticated connection only.
// A reconnect with an older agent replaces the capability immediately.
func (r *Registry) SupportsTypedSettings(hostID string) bool {
	c, ok := r.get(hostID)
	return ok && c.policyTyped
}

// ImageConnectionIdentity identifies the current authenticated agent socket.
// Image readiness from an earlier socket cannot authorize a new launch.
func (r *Registry) ImageConnectionIdentity(hostID string) (string, bool) {
	c, ok := r.get(hostID)
	if !ok {
		return "", false
	}
	return c.connectionIncarnation, true
}

func (r *Registry) PolicyIdentity(hostID string) (string, string, bool) {
	c, ok := r.get(hostID)
	if !ok || !c.policyTyped {
		return "", "", false
	}
	return c.bootIncarnation, c.connectionIncarnation, true
}

// SupportsRecoveryRelease reports whether the host's current connection takes
// config_policy_release (agent-api.md, amendment 51).
func (r *Registry) SupportsRecoveryRelease(hostID string) bool {
	c, ok := r.get(hostID)
	return ok && c.policyRecoveryRelease
}

// NudgePolicyOffers asks the host's read loop to run its next-session offer
// pass now. Offers are only issued there: the loop owns policyIssued.
func (r *Registry) NudgePolicyOffers(hostID string) {
	c, ok := r.get(hostID)
	if !ok {
		return
	}
	select {
	case c.policyNudge <- struct{}{}:
	default:
	}
}

func (c *conn) activePolicySnapshots() map[string]hostcfg.PolicySnapshot {
	if snapshots := c.policyActiveSnapshots.Load(); snapshots != nil {
		return *snapshots
	}
	return nil
}

// setActivePolicySnapshot publishes a copy with group replaced; readers on
// other goroutines keep the map they loaded.
func (c *conn) setActivePolicySnapshot(group string, snapshot hostcfg.PolicySnapshot) {
	next := map[string]hostcfg.PolicySnapshot{}
	for key, value := range c.activePolicySnapshots() {
		next[key] = value
	}
	next[group] = snapshot
	c.policyActiveSnapshots.Store(&next)
}

func (r *Registry) PolicyRestartConflict(hostID string) bool {
	c, ok := r.get(hostID)
	return ok && c.policyTyped && (!c.policyInventoryDone.Load() || c.policyInventoryBlocked.Load() || c.policyAttemptOutstanding.Load())
}

// PolicyLegacyDelivery exposes only current-connection writer ownership and
// whether the initial full-map inventory handshake permits later maps.
func (r *Registry) PolicyLegacyDelivery(hostID string) (string, []string, bool, bool) {
	c, ok := r.get(hostID)
	if !ok || !c.policyTyped {
		return "", nil, false, false
	}
	return c.connectionIncarnation, append([]string(nil), c.policyAccepted...), c.policyAcknowledged.Load() && c.policyInventoryDone.Load() && !c.policyInventoryBlocked.Load(), true
}

func newConn(hostID string, ws *websocket.Conn) *conn {
	return &conn{
		hostID: hostID,
		ws:     ws,
		out:    make(chan []byte, outBuffer),
		done:   make(chan struct{}),
		acks:   make(map[string]chan AckResult),

		policyNudge: make(chan struct{}, 1),
	}
}

// acquireLifecycle holds a per-host lifecycle callback gate without retaining
// Registry.mu while the callback can dispatch.
func (r *Registry) acquireLifecycle(hostID string) *hostLifecycle {
	r.mu.Lock()
	gate := r.lifecycles[hostID]
	if gate == nil {
		gate = &hostLifecycle{}
		r.lifecycles[hostID] = gate
	}
	gate.users++
	r.mu.Unlock()
	gate.mu.Lock()
	return gate
}

func (r *Registry) releaseLifecycle(hostID string, gate *hostLifecycle) {
	gate.mu.Unlock()
	r.mu.Lock()
	gate.users--
	if gate.users == 0 && r.lifecycles[hostID] == gate {
		delete(r.lifecycles, hostID)
	}
	r.mu.Unlock()
}

// add registers c as the live connection for its host, displacing (and closing)
// any prior one — a reconnect supersedes the stale connection.
func (r *Registry) add(c *conn) {
	gate := r.acquireLifecycle(c.hostID)
	defer r.releaseLifecycle(c.hostID, gate)
	r.mu.Lock()
	old := r.conns[c.hostID]
	r.conns[c.hostID] = c
	r.mu.Unlock()
	if old != nil {
		old.close()
	}
}

// withCurrent serializes lifecycle callbacks with reconnect replacement. It
// never holds Registry.mu across callback work, so callbacks may dispatch.
func (r *Registry) withCurrent(c *conn, callback func()) bool {
	gate := r.acquireLifecycle(c.hostID)
	defer r.releaseLifecycle(c.hostID, gate)
	r.mu.Lock()
	current := r.conns[c.hostID] == c
	r.mu.Unlock()
	if !current {
		return false
	}
	callback()
	return true
}

// remove drops c iff it is still the registered connection for its host (a
// newer reconnect must not be evicted by an older connection's teardown). It
// returns whether c was the current connection: false means c was already
// displaced by a reconnect, so its teardown must NOT trigger the host-disconnect
// reaper — the newer connection now owns the host's sessions (P2-06 race fix).
func (r *Registry) remove(c *conn) bool {
	return r.removeWithLifecycle(c, func() {})
}

// removeWithLifecycle linearizes removal and its HostDisconnected callback with
// reconnect and inbound lifecycle work for this host.
func (r *Registry) removeWithLifecycle(c *conn, callback func()) bool {
	gate := r.acquireLifecycle(c.hostID)
	defer r.releaseLifecycle(c.hostID, gate)
	r.mu.Lock()
	current := r.conns[c.hostID] == c
	if current {
		delete(r.conns, c.hostID)
	}
	r.mu.Unlock()
	c.close()
	if current {
		callback()
	}
	return current
}

func (r *Registry) get(hostID string) (*conn, bool) {
	r.mu.Lock()
	defer r.mu.Unlock()
	c, ok := r.conns[hostID]
	return c, ok
}

// IsConnected reports whether the host currently has a live agent connection.
// Use this for the online-ness guard before deleting a host record — it reads
// the live connection map rather than the DB status column, so it correctly
// handles a reconnect race (a host that reconnects mid-delete attempt appears
// connected here even if the DB row still says "offline").
func (r *Registry) IsConnected(hostID string) bool {
	_, ok := r.get(hostID)
	return ok
}

// CurrentHomeCleanupCapability describes only the authenticated connection
// serving this host right now. A disconnected host has no known capability.
func (r *Registry) CurrentHomeCleanupCapability(hostID string) string {
	c, ok := r.get(hostID)
	if !ok {
		return "unknown"
	}
	if c.terminalHomeCleanupV1 {
		return "supported"
	}
	return "unsupported"
}

// HomeCommandEpoch binds a managed-home command to the exact authenticated
// agent connection whose cleanup capability was used for the DB decision.
// The boolean from SendWithAck says a frame entered the socket writer queue;
// from that point delivery is uncertain even on timeout or disconnect.
type HomeCommandEpoch interface {
	SupportsHomeCleanup() bool
	Send(any) (bool, error)
	SendWithAck(context.Context, string, any) (AckResult, bool, error)
}

type homeCommandEpoch struct {
	registry *Registry
	conn     *conn
}

func (e *homeCommandEpoch) SupportsHomeCleanup() bool { return e.conn.terminalHomeCleanupV1 }

// SupportsParkedSessions is this exact connection's parked_sessions_v1.
func (e *homeCommandEpoch) SupportsParkedSessions() bool { return e.conn.parkedSessionsV1 }

// SupportsSessionLifecycle is this exact connection's session_lifecycle_v1.
func (e *homeCommandEpoch) SupportsSessionLifecycle() bool { return e.conn.sessionLifecycleV1 }

// SupportsSessionLifecycle reports session_lifecycle_v1 for the host's current
// connection; a disconnected host has none.
func (r *Registry) SupportsSessionLifecycle(hostID string) bool {
	c, ok := r.get(hostID)
	return ok && c.sessionLifecycleV1
}

// SupportsAdoptRestreamTransport is this exact connection's adopt_restream_transport_v1,
// with the two capabilities it rides on (amendment 106).
func (e *homeCommandEpoch) SupportsAdoptRestreamTransport() bool {
	c := e.conn
	return c.parkedSessionsV1 && c.adoptRestreamV1 && c.adoptRestreamTransportV1
}

// SupportsCompatTools is this exact connection's compat_tools_v1.
func (e *homeCommandEpoch) SupportsCompatTools() bool { return e.conn.compatToolsV1 }

// SupportsLibraryDrives is this exact connection's library_drives_v1.
func (e *homeCommandEpoch) SupportsLibraryDrives() bool { return e.conn.supportsLibraryDrives() }

// library_drives_v1 without terminal_home_cleanup_v1 is no advertisement
// (control-api.md §Library drives, "At launch").
func (c *conn) supportsLibraryDrives() bool { return c.libraryDrivesV1 && c.terminalHomeCleanupV1 }

// SupportsLibraryDrives reports drive support for the host's current connection; a
// disconnected host has none.
func (r *Registry) SupportsLibraryDrives(hostID string) bool {
	c, ok := r.get(hostID)
	return ok && c.supportsLibraryDrives()
}

// SupportsParkedSessions reports parked_sessions_v1 for the host's current
// connection; a disconnected host has none.
func (r *Registry) SupportsParkedSessions(hostID string) bool {
	c, ok := r.get(hostID)
	return ok && c.parkedSessionsV1
}

// SupportsAdoptRestream reports adopt_restream_v1 (amendment 59) beside
// parked_sessions_v1 for the host's current connection.
func (r *Registry) SupportsAdoptRestream(hostID string) bool {
	c, ok := r.get(hostID)
	return ok && c.parkedSessionsV1 && c.adoptRestreamV1
}

// SupportsAdoptRestreamTransport reports adopt_restream_transport_v1 (amendment 106) beside
// adopt_restream_v1 and parked_sessions_v1 for the host's current connection.
func (r *Registry) SupportsAdoptRestreamTransport(hostID string) bool {
	c, ok := r.get(hostID)
	return ok && c.parkedSessionsV1 && c.adoptRestreamV1 && c.adoptRestreamTransportV1
}

func (r *Registry) CurrentHomeCommandEpoch(hostID string) (HomeCommandEpoch, bool) {
	c, ok := r.get(hostID)
	if !ok {
		return nil, false
	}
	return &homeCommandEpoch{registry: r, conn: c}, true
}

func (e *homeCommandEpoch) Send(v any) (bool, error) {
	var queued bool
	var sendErr error
	current := e.registry.withCurrent(e.conn, func() {
		sendErr = e.conn.enqueue(v)
		queued = sendErr == nil
	})
	if !current {
		return false, ErrAgentNotConnected
	}
	return queued, sendErr
}

func (e *homeCommandEpoch) SendWithAck(ctx context.Context, id string, v any) (AckResult, bool, error) {
	return e.sendWithAck(ctx, id, v, func() {})
}

// SendWithAckOrdered builds the command and enqueues it under the connection's order lock, so
// commands enter the writer queue in the order their builds ran: reserved_roots must reach the
// agent in the order the lists were read (control-api.md §Library drives, "Reserved roots").
// release (nil for none) runs once the frame is in the writer queue or was refused, so what
// build checked under a lock of its own still holds at that moment. Neither it nor the order
// lock is held across the ack wait. A build that fails releases what it took itself.
func (e *homeCommandEpoch) SendWithAckOrdered(ctx context.Context, id string, build func() (v any, release func(), err error)) (AckResult, bool, error) {
	e.conn.orderMu.Lock()
	unlock := sync.OnceFunc(e.conn.orderMu.Unlock)
	defer unlock()
	v, release, err := build()
	if err != nil {
		return AckResult{}, false, err
	}
	return e.sendWithAck(ctx, id, v, func() {
		if release != nil {
			release()
		}
		unlock()
	})
}

// sendWithAck calls enqueued once the frame is in the writer queue or was refused, before the
// ack wait.
func (e *homeCommandEpoch) sendWithAck(ctx context.Context, id string, v any, enqueued func()) (AckResult, bool, error) {
	c := e.conn
	r := e.registry
	ch := make(chan AckResult, 1)
	var queued bool
	var enqueueErr error
	current := r.withCurrent(c, func() {
		c.mu.Lock()
		if c.closed {
			c.mu.Unlock()
			enqueueErr = ErrAgentNotConnected
			return
		}
		c.acks[id] = ch
		c.mu.Unlock()
		if err := c.enqueue(v); err != nil {
			c.mu.Lock()
			delete(c.acks, id)
			c.mu.Unlock()
			enqueueErr = err
			return
		}
		queued = true
	})
	enqueued()
	if !current {
		return AckResult{}, false, ErrAgentNotConnected
	}
	if enqueueErr != nil {
		return AckResult{}, false, enqueueErr
	}
	defer func() {
		c.mu.Lock()
		delete(c.acks, id)
		c.mu.Unlock()
	}()
	select {
	case result := <-ch:
		if got, ok := r.get(c.hostID); !ok || got != c {
			return AckResult{}, queued, ErrAgentNotConnected
		}
		return result, queued, nil
	case <-ctx.Done():
		return AckResult{}, queued, fmt.Errorf("ack wait for %s: %w", id, ctx.Err())
	case <-c.done:
		return AckResult{}, queued, ErrAgentNotConnected
	}
}

// Send marshals v and enqueues it to the host's agent (fire-and-forget).
func (r *Registry) Send(hostID string, v any) error {
	c, ok := r.get(hostID)
	if !ok {
		return ErrAgentNotConnected
	}
	return c.enqueue(v)
}

// SendOrReconnect is Send for state that register resends in full: when a
// connected agent cannot take v, its connection is closed so the reconnect
// delivers it instead of the change being lost until some later reconnect.
func (r *Registry) SendOrReconnect(hostID string, v any) error {
	c, ok := r.get(hostID)
	if !ok {
		return ErrAgentNotConnected
	}
	err := c.enqueue(v)
	if err != nil {
		r.log.Warn("agent send failed; closing its connection so the reconnect resends state", "host_id", hostID, "err", err)
		c.close()
		if c.ws != nil {
			_ = c.ws.Close()
		}
	}
	return err
}

// SendWithAck sends v (which must carry the given command id) and waits for the
// agent's ack, the context deadline, or the connection closing. The boolean in
// AckResult is the agent's accept/reject; a returned error means the command
// could not be delivered or no ack arrived in time.
func (r *Registry) SendWithAck(ctx context.Context, hostID, id string, v any) (AckResult, error) {
	c, ok := r.get(hostID)
	if !ok {
		return AckResult{}, ErrAgentNotConnected
	}
	ch := make(chan AckResult, 1)
	c.mu.Lock()
	if c.closed {
		c.mu.Unlock()
		return AckResult{}, ErrAgentNotConnected
	}
	c.acks[id] = ch
	c.mu.Unlock()
	defer func() {
		c.mu.Lock()
		delete(c.acks, id)
		c.mu.Unlock()
	}()

	if err := c.enqueue(v); err != nil {
		return AckResult{}, err
	}

	select {
	case res := <-ch:
		return res, nil
	case <-ctx.Done():
		return AckResult{}, fmt.Errorf("ack wait for %s: %w", id, ctx.Err())
	case <-c.done:
		return AckResult{}, ErrAgentNotConnected
	}
}

// resolveAck delivers an ack to a waiting SendWithAck, if any.
func (r *Registry) resolveAck(hostID, id string, res AckResult) {
	c, ok := r.get(hostID)
	if !ok {
		return
	}
	r.resolveAckFromConn(c, id, res)
}

func (r *Registry) resolveAckFromConn(c *conn, id string, res AckResult) {
	if current, ok := r.get(c.hostID); !ok || current != c {
		return
	}
	c.mu.Lock()
	if c.imageReconcilePending[id] {
		delete(c.imageReconcilePending, id)
		if res.OK {
			// The agent updates its scanned inventory before sending this ack.
			// Its following image_versions_state is ordered on this connection.
			c.imageReconcileAwaiting = true
			c.imageReconcileAwaitingID = id
		}
	}
	ch := c.acks[id]
	c.mu.Unlock()
	if ch != nil {
		select {
		case ch <- res:
		default:
		}
	}
}

// enqueue marshals v and pushes it onto the writer queue without blocking.
func (c *conn) enqueue(v any) error {
	frame, err := json.Marshal(v)
	if err != nil {
		return fmt.Errorf("marshal command: %w", err)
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

// close marks the connection closed and stops its writer. Idempotent. Pending
// ack waiters unblock via the done channel.
func (c *conn) close() {
	c.mu.Lock()
	if c.closed {
		c.mu.Unlock()
		return
	}
	c.closed = true
	close(c.done)
	c.mu.Unlock()
}

// runWriter is the sole writer for the connection: it drains the outbound queue
// to the websocket until the connection closes.
func (c *conn) runWriter(log *slog.Logger) {
	for {
		select {
		case frame := <-c.out:
			_ = c.ws.SetWriteDeadline(time.Now().Add(writeTimeout))
			if err := c.ws.WriteMessage(websocket.TextMessage, frame); err != nil {
				log.Warn("agent write failed", "host_id", c.hostID, "err", err)
				c.close()
				return
			}
		case <-c.done:
			return
		}
	}
}

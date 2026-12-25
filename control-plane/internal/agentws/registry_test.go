package agentws

import (
	"context"
	"io"
	"log/slog"
	"testing"
	"time"
)

func quietLogger() *slog.Logger {
	return slog.New(slog.NewTextHandler(io.Discard, nil))
}

// TestRemoveReportsCurrent: remove() reports whether the connection was still the
// registered one. This gates the host-disconnect reaper (P2-06): a connection
// displaced by a reconnect must NOT trigger a reap, or a stale teardown would
// fail the reconnect's live sessions.
func TestRemoveReportsCurrent(t *testing.T) {
	r := NewRegistry(quietLogger())

	// A single connection: removing it reports current=true (its teardown should
	// reap the host's sessions).
	c1 := newConn("host-1", nil)
	r.add(c1)
	if got := r.remove(c1); !got {
		t.Fatal("remove of the sole connection: got false, want true (current)")
	}

	// Reconnect: c2 displaces c1. c1's later teardown must report current=false
	// (it was displaced) so it does NOT reap c2's sessions; c2 reports true.
	c2 := newConn("host-1", nil)
	c3 := newConn("host-1", nil)
	r.add(c2)
	r.add(c3) // c3 displaces c2
	if got := r.remove(c2); got {
		t.Fatal("remove of a displaced connection: got true, want false")
	}
	if got := r.remove(c3); !got {
		t.Fatal("remove of the current connection: got false, want true")
	}
}

func TestHomeCleanupCapabilityFollowsCurrentAuthenticatedConnection(t *testing.T) {
	r := NewRegistry(quietLogger())
	if got := r.CurrentHomeCleanupCapability("host-1"); got != "unknown" {
		t.Fatalf("disconnected capability = %q", got)
	}
	old := newConn("host-1", nil)
	r.add(old)
	if got := r.CurrentHomeCleanupCapability("host-1"); got != "unsupported" {
		t.Fatalf("older agent capability = %q", got)
	}
	capable := newConn("host-1", nil)
	capable.terminalHomeCleanupV1 = true
	r.add(capable)
	if got := r.CurrentHomeCleanupCapability("host-1"); got != "supported" {
		t.Fatalf("current capable agent capability = %q", got)
	}
	r.remove(old)
	if got := r.CurrentHomeCleanupCapability("host-1"); got != "supported" {
		t.Fatalf("displaced teardown changed current capability = %q", got)
	}
	r.remove(capable)
	if got := r.CurrentHomeCleanupCapability("host-1"); got != "unknown" {
		t.Fatalf("post-disconnect capability = %q", got)
	}
}

func TestHomeCommandEpochRefusesDisplacedConnectionBeforeQueue(t *testing.T) {
	r := NewRegistry(quietLogger())
	first := newConn("host-1", nil)
	first.terminalHomeCleanupV1 = true
	r.add(first)
	epoch, ok := r.CurrentHomeCommandEpoch("host-1")
	if !ok || !epoch.SupportsHomeCleanup() {
		t.Fatal("capable command epoch missing")
	}
	r.add(newConn("host-1", nil))
	_, queued, err := epoch.SendWithAck(context.Background(), "command-id", map[string]string{"type": "session_assign"})
	if err != ErrAgentNotConnected || queued {
		t.Fatalf("stale epoch send = (queued=%t, err=%v), want proven no queue", queued, err)
	}
}

func TestHomeCommandEpochRetainsQueuedUncertaintyAcrossTimeoutAndReconnect(t *testing.T) {
	r := NewRegistry(quietLogger())
	first := newConn("host-1", nil)
	first.terminalHomeCleanupV1 = true
	r.add(first)
	epoch, ok := r.CurrentHomeCommandEpoch("host-1")
	if !ok {
		t.Fatal("command epoch missing")
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	_, queued, err := epoch.SendWithAck(ctx, "command-id", map[string]string{"type": "session_assign"})
	if err == nil || !queued {
		t.Fatalf("cancelled wait after queue = (queued=%t, err=%v), want uncertain queued delivery", queued, err)
	}
	if got := len(first.out); got != 1 {
		t.Fatalf("queued frames = %d, want one", got)
	}
	second := newConn("host-1", nil)
	r.add(second)
	// A late ack from the displaced epoch cannot satisfy any current command.
	currentAck := make(chan AckResult, 1)
	second.mu.Lock()
	second.acks["command-id"] = currentAck
	second.mu.Unlock()
	r.resolveAckFromConn(first, "command-id", AckResult{OK: false})
	select {
	case <-currentAck:
		t.Fatal("old epoch ack reached current epoch waiter")
	default:
	}
	_, queued, err = epoch.SendWithAck(context.Background(), "next-id", map[string]string{"type": "session_assign"})
	if err != ErrAgentNotConnected || queued {
		t.Fatalf("displaced epoch retry = (queued=%t, err=%v), want proven no queue", queued, err)
	}
}

func waitFor(t *testing.T, what string, ready func() bool) {
	t.Helper()
	deadline := time.Now().Add(time.Second)
	for !ready() {
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s", what)
		}
		time.Sleep(time.Millisecond)
	}
}

func waitDone(t *testing.T, what string, done <-chan struct{}) {
	t.Helper()
	select {
	case <-done:
	case <-time.After(time.Second):
		t.Fatalf("timed out waiting for %s", what)
	}
}

// waitLifecycleUsers observes that a caller has acquired a reference before it
// can wait on the per-host mutex. It makes queueing assertions deterministic
// without adding a production-only test hook.
func waitLifecycleUsers(t *testing.T, r *Registry, hostID string, want int) {
	t.Helper()
	waitFor(t, "lifecycle waiter", func() bool {
		r.mu.Lock()
		defer r.mu.Unlock()
		gate := r.lifecycles[hostID]
		return gate != nil && gate.users >= want
	})
}

func TestLifecycleGateSerializesReplacementRemovalAndDisplacedCallbacks(t *testing.T) {
	r := NewRegistry(quietLogger())
	one := newConn("host-1", nil)
	two := newConn("host-1", nil)
	three := newConn("host-1", nil)
	other := newConn("host-2", nil)
	r.add(one)
	entered := make(chan struct{})
	release := make(chan struct{})
	done := make(chan struct{})
	go func() { r.withCurrent(one, func() { close(entered); <-release }); close(done) }()
	waitDone(t, "first callback", entered)
	replaced := make(chan struct{})
	go func() { r.add(two); close(replaced) }()
	waitLifecycleUsers(t, r, "host-1", 2)
	select {
	case <-replaced:
		t.Fatal("replacement bypassed active host lifecycle callback")
	default:
	}
	// A different host never waits behind host-1's lifecycle work.
	otherDone := make(chan struct{})
	go func() { r.add(other); close(otherDone) }()
	waitDone(t, "unrelated host registration", otherDone)
	close(release)
	waitDone(t, "first callback completion", done)
	waitDone(t, "replacement", replaced)
	if r.withCurrent(one, func() { t.Fatal("displaced callback ran") }) {
		t.Fatal("displaced connection accepted")
	}
	if !r.withCurrent(two, func() {
		if err := r.Send("host-1", map[string]string{"type": "test"}); err != nil {
			t.Fatalf("callback Send: %v", err)
		}
	}) {
		t.Fatal("replacement rejected")
	}

	// Hold a current callback while removal queues. Once removal has become the
	// current lifecycle operation, it holds the same gate while its disconnect
	// callback runs; the third registration must wait there. The reference count
	// prevents remove from deleting the gate between the queued operations.
	active := make(chan struct{})
	releaseActive := make(chan struct{})
	activeDone := make(chan struct{})
	go func() { r.withCurrent(two, func() { close(active); <-releaseActive }); close(activeDone) }()
	waitDone(t, "second callback", active)

	removed := make(chan struct{})
	removalEntered := make(chan struct{})
	releaseRemoval := make(chan struct{})
	disconnected := 0
	go func() {
		r.removeWithLifecycle(two, func() {
			disconnected++
			close(removalEntered)
			<-releaseRemoval
		})
		close(removed)
	}()
	waitLifecycleUsers(t, r, "host-1", 2)
	close(releaseActive)
	waitDone(t, "second callback completion", activeDone)
	waitDone(t, "disconnect callback", removalEntered)

	third := make(chan struct{})
	go func() { r.add(three); close(third) }()
	waitLifecycleUsers(t, r, "host-1", 2)
	select {
	case <-third:
		t.Fatal("third registration bypassed active disconnect callback")
	default:
	}
	close(releaseRemoval)
	waitDone(t, "current removal", removed)
	waitDone(t, "third registration", third)
	if disconnected != 1 {
		t.Fatalf("HostDisconnected callbacks = %d, want 1", disconnected)
	}
	if r.withCurrent(two, func() { t.Fatal("removed callback ran") }) {
		t.Fatal("removed connection accepted")
	}
	if !r.withCurrent(three, func() {}) {
		t.Fatal("third registration rejected after queued removal")
	}
}

// #1214 round 2: a cross-transport epoch checked before replacement must fail
// closed before enqueue when displaced by a connection lacking adopt_restream_transport_v1.
func TestHomeCommandEpochRefusesDisplacedCrossTransportBeforeQueue(t *testing.T) {
	r := NewRegistry(quietLogger())
	capable := newConn("host-1", nil)
	capable.parkedSessionsV1 = true
	capable.adoptRestreamV1 = true
	capable.adoptRestreamTransportV1 = true
	r.add(capable)

	epoch, ok := r.CurrentHomeCommandEpoch("host-1")
	if !ok || !epoch.(*homeCommandEpoch).SupportsAdoptRestreamTransport() {
		t.Fatal("capable cross-transport epoch missing")
	}

	// Replacement connection without adopt_restream_transport_v1 lands between
	// the capability check and SendWithAck enqueue.
	incapable := newConn("host-1", nil)
	incapable.parkedSessionsV1 = true
	incapable.adoptRestreamV1 = true
	incapable.adoptRestreamTransportV1 = false
	r.add(incapable)

	_, queued, err := epoch.SendWithAck(context.Background(), "start-1", SessionStartCmd{
		Type: "session_start", ID: "start-1", SessionID: "s1",
	})
	if err != ErrAgentNotConnected || queued {
		t.Fatalf("displaced cross-transport SendWithAck = (queued=%t, err=%v), want (false, ErrAgentNotConnected)", queued, err)
	}
	if len(capable.out) != 0 || len(incapable.out) != 0 {
		t.Fatalf("session_start leaked onto socket: old=%d new=%d", len(capable.out), len(incapable.out))
	}
	nextEpoch, ok := r.CurrentHomeCommandEpoch("host-1")
	if !ok || nextEpoch.(*homeCommandEpoch).SupportsAdoptRestreamTransport() {
		t.Fatalf("replacement epoch capability = (ok=%t, transport=%t), want (true, false)", ok, ok && nextEpoch.(*homeCommandEpoch).SupportsAdoptRestreamTransport())
	}
}

package agentws

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"testing"
	"time"
)

// Red when supportsLibraryDrives drops either capability: library_drives_v1 alone is no
// advertisement (control-api.md §Library drives, "At launch").
func TestLibraryDriveSupportNeedsBothCapabilities(t *testing.T) {
	r := NewRegistry(quietLogger())
	if r.SupportsLibraryDrives("host-1") {
		t.Fatal("a disconnected host supports drives")
	}
	for _, tc := range []struct {
		name            string
		drives, cleanup bool
		want            bool
	}{
		{"neither", false, false, false},
		{"library_drives_v1 alone", true, false, false},
		{"terminal_home_cleanup_v1 alone", false, true, false},
		{"both", true, true, true},
	} {
		c := newConn("host-1", nil)
		c.libraryDrivesV1, c.terminalHomeCleanupV1 = tc.drives, tc.cleanup
		r.add(c)
		epoch, ok := r.CurrentHomeCommandEpoch("host-1")
		if !ok {
			t.Fatalf("%s: no command epoch", tc.name)
		}
		drives, ok := epoch.(interface{ SupportsLibraryDrives() bool })
		if !ok {
			t.Fatalf("%s: the epoch cannot answer for drives", tc.name)
		}
		if r.SupportsLibraryDrives("host-1") != tc.want || drives.SupportsLibraryDrives() != tc.want {
			t.Errorf("%s: host %v epoch %v, want %v", tc.name, r.SupportsLibraryDrives("host-1"), drives.SupportsLibraryDrives(), tc.want)
		}
	}
}

type orderedSender interface {
	SendWithAckOrdered(ctx context.Context, id string, build func() (any, func(), error)) (AckResult, bool, error)
}

func orderedEpoch(t *testing.T) (orderedSender, *conn) {
	t.Helper()
	r := NewRegistry(quietLogger())
	c := newConn("host-1", nil)
	c.libraryDrivesV1, c.terminalHomeCleanupV1 = true, true
	r.add(c)
	epoch, ok := r.CurrentHomeCommandEpoch("host-1")
	if !ok {
		t.Fatal("no command epoch")
	}
	return epoch.(orderedSender), c
}

// reserved_roots must reach the agent in the order the lists were read. Red when
// SendWithAckOrdered builds outside the host's lifecycle gate, or holds it across the
// ack wait (one slow ack would then stall every command to the host).
func TestOrderedSendEnqueuesInBuildOrder(t *testing.T) {
	epoch, c := orderedEpoch(t)
	noWait, cancel := context.WithCancel(context.Background())
	cancel()

	entered, release, secondBuilt := make(chan struct{}), make(chan struct{}), make(chan struct{})
	done := make(chan struct{}, 2)
	go func() {
		_, _, _ = epoch.SendWithAckOrdered(noWait, "first", func() (any, func(), error) {
			close(entered)
			<-release
			return map[string]string{"id": "first"}, nil, nil
		})
		done <- struct{}{}
	}()
	<-entered
	go func() {
		_, _, _ = epoch.SendWithAckOrdered(noWait, "second", func() (any, func(), error) {
			close(secondBuilt)
			return map[string]string{"id": "second"}, nil, nil
		})
		done <- struct{}{}
	}()
	select {
	case <-secondBuilt:
		t.Fatal("the second command was built while the first still held the order")
	case <-time.After(50 * time.Millisecond):
	}
	close(release)
	<-done
	<-done
	if first, second := string(<-c.out), string(<-c.out); !strings.Contains(first, "first") || !strings.Contains(second, "second") {
		t.Fatalf("queue order = %s then %s, want the build order", first, second)
	}

	// An unacknowledged command does not hold the order.
	waiting, stop := context.WithCancel(context.Background())
	defer stop()
	slowReleased := make(chan struct{})
	go func() {
		_, _, _ = epoch.SendWithAckOrdered(waiting, "slow", func() (any, func(), error) {
			return map[string]string{"id": "slow"}, func() { close(slowReleased) }, nil
		})
	}()
	waitFor(t, "the slow command's frame", func() bool { return len(c.out) == 1 })
	if _, queued, _ := epoch.SendWithAckOrdered(noWait, "next", func() (any, func(), error) { return map[string]string{"id": "next"}, nil, nil }); !queued || len(c.out) != 2 {
		t.Fatalf("a command behind an unacknowledged one: queued=%v frames=%d, want it queued", queued, len(c.out))
	}
	// Red when SendWithAckOrdered releases after the ack wait: what the build held to keep its
	// check true (a row lock) would then be held for as long as the agent takes to answer.
	select {
	case <-slowReleased:
	case <-time.After(5 * time.Second):
		t.Fatal("the unacknowledged command still holds what its build took")
	}
}

// Checked means sent: what the build holds is released only once the frame is in the queue.
// Red when SendWithAckOrdered releases before it enqueues.
func TestOrderedSendReleasesTheBuildsHoldAfterTheFrameIsQueued(t *testing.T) {
	epoch, c := orderedEpoch(t)
	noWait, cancel := context.WithCancel(context.Background())
	cancel()
	queuedAtRelease := -1
	if _, queued, _ := epoch.SendWithAckOrdered(noWait, "id", func() (any, func(), error) {
		return map[string]string{"id": "id"}, func() { queuedAtRelease = len(c.out) }, nil
	}); !queued {
		t.Fatal("the command was not queued")
	}
	if queuedAtRelease != 1 {
		t.Fatalf("frames in the queue when the build's hold was released = %d, want 1", queuedAtRelease)
	}
}

// Red when a failed build still enqueues a frame: a command would leave without the list
// it was meant to carry.
func TestOrderedSendEnqueuesNothingWhenTheBuildFails(t *testing.T) {
	epoch, c := orderedEpoch(t)
	boom := errors.New("reserved roots unreadable")
	_, queued, err := epoch.SendWithAckOrdered(context.Background(), "id", func() (any, func(), error) { return nil, nil, boom })
	if !errors.Is(err, boom) || queued || len(c.out) != 0 {
		t.Fatalf("failed build = (queued=%v, err=%v, frames=%d), want the error and nothing queued", queued, err, len(c.out))
	}
}

// The order is the gate, then the host row, on both sides. A callback (ObserveIdleHeartbeat, a
// capacity report) holds the gate and takes the host row FOR UPDATE; a send takes the row FOR KEY
// SHARE in its build. Postgres sees no cycle through the gate, so an inversion stalls both until
// a timeout. Red when SendWithAckOrdered builds before withCurrent: in the first case the build
// then holds the row the callback waits for, and waits for the callback's gate itself.
func TestOrderedSendTakesTheGateBeforeTheHostRow(t *testing.T) {
	pool := testPool(t)
	hostID := seedHost(t, pool)
	r := NewRegistry(quietLogger())
	c := newConn(hostID, nil)
	r.add(c)
	current, _ := r.CurrentHomeCommandEpoch(hostID)
	epoch := current.(orderedSender)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	// lockHost leaves the row locked until the returned func runs.
	lockHost := func(mode string) (func(), error) {
		tx, err := pool.Begin(ctx)
		if err != nil {
			return nil, err
		}
		release := func() { _ = tx.Rollback(context.Background()) }
		if _, err := tx.Exec(ctx, `SELECT 1 FROM hosts WHERE id = $1::uuid `+mode, hostID); err != nil {
			release()
			return nil, err
		}
		return release, nil
	}
	callback := func(entered chan<- struct{}, proceed <-chan struct{}) error {
		var err error
		r.withCurrent(c, func() {
			close(entered)
			<-proceed
			var release func()
			if release, err = lockHost("FOR UPDATE"); err == nil {
				release()
			}
		})
		return err
	}
	// send answers its build's error; the ack never comes, so noWait ends the wait for it.
	noWait, stop := context.WithCancel(context.Background())
	stop()
	send := func(built chan<- struct{}, proceed <-chan struct{}) error {
		var buildErr error
		_, queued, err := epoch.SendWithAckOrdered(noWait, "id", func() (any, func(), error) {
			release, err := lockHost("FOR KEY SHARE")
			buildErr = err
			close(built)
			<-proceed
			return map[string]string{"id": "id"}, release, err
		})
		if buildErr == nil && !queued {
			return err
		}
		return buildErr
	}
	finish := func(name string, results ...<-chan error) {
		t.Helper()
		for _, result := range results {
			select {
			case err := <-result:
				if err != nil {
					t.Errorf("%s: %v; want the send and the callback both to finish", name, err)
				}
			case <-time.After(10 * time.Second):
				t.Fatalf("%s: the send and the callback wait for each other", name)
			}
		}
	}
	run := func(fn func() error) <-chan error {
		out := make(chan error, 1)
		go func() { out <- fn() }()
		return out
	}
	open := make(chan struct{})
	close(open)

	entered, proceed, built := make(chan struct{}), make(chan struct{}), make(chan struct{})
	called := run(func() error { return callback(entered, proceed) })
	<-entered
	sent := run(func() error { return send(built, open) })
	select {
	case <-built:
		t.Error("the send took the host row while a callback held the gate")
	case <-time.After(200 * time.Millisecond):
	}
	close(proceed)
	finish("callback first", called, sent)

	entered, proceed, built = make(chan struct{}), make(chan struct{}), make(chan struct{})
	sent = run(func() error { return send(built, proceed) })
	<-built
	called = run(func() error { return callback(entered, open) })
	select {
	case <-entered:
		t.Error("a callback took the gate while a send held the host row")
	case <-time.After(200 * time.Millisecond):
	}
	close(proceed)
	finish("send first", sent, called)
}

// Red when a drive field loses omitempty (an older agent would be sent an empty list) or
// its agent-api.md name.
func TestDriveFieldsOnTheWire(t *testing.T) {
	for _, cmd := range []any{SessionAssignCmd{}, SessionSwapAppCmd{}} {
		wire, err := json.Marshal(cmd)
		if err != nil {
			t.Fatal(err)
		}
		if strings.Contains(string(wire), "library_drives") || strings.Contains(string(wire), "reserved_roots") {
			t.Errorf("%T with no drive carries a drive field: %s", cmd, wire)
		}
	}
	wire, err := json.Marshal(SessionAssignCmd{
		ReservedRoots: []string{"/mnt/games"},
		LibraryDrives: []LibraryDriveBind{{ID: "d", HostPath: "/mnt/games", Folder: "f", ContainerPath: "/games"}},
	})
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{
		`"reserved_roots":["/mnt/games"]`,
		`"library_drives":[{"id":"d","host_path":"/mnt/games","folder":"f","container_path":"/games","created":false}]`,
	} {
		if !strings.Contains(string(wire), want) {
			t.Errorf("session_assign = %s, want it to carry %s", wire, want)
		}
	}
	var report SessionStateMsg
	if err := json.Unmarshal([]byte(`{"session_id":"s","state":"failed","library_drive":17}`), &report); err != nil {
		t.Errorf("a malformed library_drive dropped the report: %v", err)
	}
}

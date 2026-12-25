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
// SendWithAckOrdered builds outside the connection's order lock, or holds it across the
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
	// Red when sendWithAck calls enqueued after the ack wait: what the build held to keep its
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

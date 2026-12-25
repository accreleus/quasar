package signal

import (
	"context"
	"slices"
	"strconv"
	"sync"
	"testing"
	"time"

	"github.com/gorilla/websocket"

	"github.com/accreleus/quasar/control-plane/internal/session"
)

// attachRecorder is the attachments seam: what each socket reported, in order.
type attachRecorder struct {
	mu     sync.Mutex
	events []string
}

func (r *attachRecorder) note(e string) {
	r.mu.Lock()
	r.events = append(r.events, e)
	r.mu.Unlock()
}

func (r *attachRecorder) ClientAttached(_, deviceID string, current func() bool) func() {
	r.note("attach " + deviceID + " current=" + strconv.FormatBool(current()))
	return func() { r.note("detach " + deviceID) }
}

func (r *attachRecorder) wait(t *testing.T, n int) []string {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for {
		r.mu.Lock()
		got := slices.Clone(r.events)
		r.mu.Unlock()
		if len(got) >= n {
			return got
		}
		if time.Now().After(deadline) {
			t.Fatalf("attachment events = %q, want %d of them", got, n)
		}
		time.Sleep(10 * time.Millisecond)
	}
}

// Amendment 121 (control-api.md §attachment): a socket reports itself attached with the
// device its token was minted under, once the relay holds it, and detached when it closes;
// a takeover reports the new socket's device.
func TestSignalSocketReportsItsAttachment(t *testing.T) {
	pool := testDB(t)
	srv, relay, h := newStampedServer(t, pool, nil)
	rec := &attachRecorder{}
	h.WithAttachments(rec)
	ctx := context.Background()
	sess, launchToken := seedAssignedSession(t, pool) // minted with no device binding
	var device string
	must(t, pool.QueryRow(ctx, `INSERT INTO user_devices (user_id, device_key) VALUES ($1::uuid, 'k-1867')
		RETURNING id::text`, sess.UserID).Scan(&device))

	first, _, err := websocket.DefaultDialer.Dial(signalURL(srv, launchToken), nil)
	if err != nil {
		t.Fatalf("dial first: %v", err)
	}
	defer first.Close()
	if got := rec.wait(t, 1); got[0] != "attach  current=true" {
		t.Fatalf("first socket reported %q", got)
	}
	// Proof the first socket is registered before the second dials (takeover_test.go).
	if err := relay.Deliver(sess.ID, []byte(probeFrame)); err != nil {
		t.Fatalf("deliver registration probe: %v", err)
	}
	readBrowserFrame(t, first)

	tok, err := session.NewStore(pool).MintSignalingToken(ctx, sess.ID, device)
	must(t, err)
	second, _, err := websocket.DefaultDialer.Dial(signalURL(srv, tok.Plaintext), nil)
	if err != nil {
		t.Fatalf("dial second: %v", err)
	}
	// The displaced socket's detach and the new socket's attach come from two goroutines.
	got := rec.wait(t, 3)[1:3]
	slices.Sort(got)
	if want := []string{"attach " + device + " current=true", "detach "}; !slices.Equal(got, want) {
		t.Fatalf("takeover reported %q, want %q", got, want)
	}

	second.Close()
	if got := rec.wait(t, 4); got[3] != "detach "+device {
		t.Fatalf("closing the attached socket reported %q", got[3])
	}
}

package agentws

import (
	"errors"
	"strings"
	"testing"
	"time"
)

type fakeTimeout struct{}

func (fakeTimeout) Error() string   { return "read tcp: i/o timeout" }
func (fakeTimeout) Timeout() bool   { return true }
func (fakeTimeout) Temporary() bool { return true }

// TestDescribeHandshakeReadNamesTheTimeout (#191): a handshake read that timed out
// is explained in words an operator can act on; any other read error is untouched.
func TestDescribeHandshakeReadNamesTheTimeout(t *testing.T) {
	got := describeHandshakeRead(fakeTimeout{}, 7*time.Second)
	if !strings.Contains(got.Error(), "no register within 7s") || !strings.Contains(got.Error(), "QUASAR_AGENT_REGISTER_TIMEOUT_S") {
		t.Fatalf("timeout not described: %v", got)
	}
	var ne fakeTimeout
	if !errors.As(got, &ne) {
		t.Fatalf("the original error must stay in the chain: %v", got)
	}
	plain := errors.New("websocket: close 1006 (abnormal closure)")
	if describeHandshakeRead(plain, time.Second) != plain {
		t.Fatalf("a non-timeout error must pass through unchanged")
	}
}

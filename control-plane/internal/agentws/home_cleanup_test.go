package agentws

import (
	"context"
	"io"
	"log/slog"
	"sync"
	"testing"
	"time"
)

type spyHomeReconciler struct {
	noopEvents
	mu        sync.Mutex
	calls     []string
	tickCh    chan struct{}
	regCalled int
	tickCalls int
}

func (s *spyHomeReconciler) ReconcilePendingHomesAtRegister(_ context.Context, _ string, _ HomeCommandEpoch) {
	s.mu.Lock()
	s.calls = append(s.calls, "register")
	s.regCalled++
	s.mu.Unlock()
}

func (s *spyHomeReconciler) ReconcilePendingHomes(_ context.Context, _ string, _ HomeCommandEpoch) {
	s.mu.Lock()
	s.calls = append(s.calls, "tick")
	s.tickCalls++
	s.mu.Unlock()
	select {
	case s.tickCh <- struct{}{}:
	default:
	}
}

// #1214 round 5 (S1): startHomeCleanupRetry runs ReconcilePendingHomesAtRegister
// exactly once on registration and runs only ReconcilePendingHomes on each
// periodic retry tick.
func TestStartHomeCleanupRetryRunsRegisterScanOnceAndTickBranchOnlyAfter(t *testing.T) {
	orig := homeCleanupRetryInterval
	homeCleanupRetryInterval = 15 * time.Millisecond
	t.Cleanup(func() { homeCleanupRetryInterval = orig })

	spy := &spyHomeReconciler{tickCh: make(chan struct{}, 8)}
	reg := NewRegistry(slog.New(slog.NewTextHandler(io.Discard, nil)))
	h := &Handler{registry: reg, events: spy}
	c := newConn("host-1", nil)
	c.terminalHomeCleanupV1 = true
	t.Cleanup(c.close)

	h.startHomeCleanupRetry("host-1", c)

	for i := 0; i < 2; i++ {
		select {
		case <-spy.tickCh:
		case <-time.After(2 * time.Second):
			t.Fatalf("timed out waiting for retry tick %d", i+1)
		}
	}
	c.close()

	spy.mu.Lock()
	defer spy.mu.Unlock()
	if spy.regCalled != 1 {
		t.Fatalf("register scan calls = %d, want exactly 1 (calls=%v)", spy.regCalled, spy.calls)
	}
	if spy.tickCalls < 2 {
		t.Fatalf("tick scan calls = %d, want >= 2 (calls=%v)", spy.tickCalls, spy.calls)
	}
	if len(spy.calls) == 0 || spy.calls[0] != "register" {
		t.Fatalf("first call = %v, want register", spy.calls)
	}
}

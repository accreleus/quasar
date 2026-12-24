package db

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"sync"
	"testing"
	"time"
)

type logRecord struct {
	level slog.Level
	msg   string
	attrs map[string]any
}

type captureHandler struct {
	mu      sync.Mutex
	records []logRecord
}

func (h *captureHandler) Enabled(_ context.Context, _ slog.Level) bool { return true }

func (h *captureHandler) Handle(_ context.Context, r slog.Record) error {
	attrs := make(map[string]any)
	r.Attrs(func(a slog.Attr) bool {
		attrs[a.Key] = a.Value.Any()
		return true
	})
	h.mu.Lock()
	h.records = append(h.records, logRecord{level: r.Level, msg: r.Message, attrs: attrs})
	h.mu.Unlock()
	return nil
}

func (h *captureHandler) WithAttrs(_ []slog.Attr) slog.Handler { return h }
func (h *captureHandler) WithGroup(_ string) slog.Handler      { return h }

func (h *captureHandler) warnRecords() []logRecord {
	h.mu.Lock()
	defer h.mu.Unlock()
	var out []logRecord
	for _, r := range h.records {
		if r.level == slog.LevelWarn {
			out = append(out, r)
		}
	}
	return out
}

type fakeClock struct {
	mu  sync.Mutex
	cur time.Time
}

func newFakeClock() *fakeClock {
	return &fakeClock{cur: time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)}
}

func (c *fakeClock) now() time.Time {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.cur
}

func (c *fakeClock) sleep(ctx context.Context, d time.Duration) bool {
	if ctx.Err() != nil {
		return false
	}
	c.mu.Lock()
	c.cur = c.cur.Add(d)
	c.mu.Unlock()
	return ctx.Err() == nil
}

type fakeLockConn struct {
	mu              sync.Mutex
	owner           lockOwner
	closed          bool
	tryLockFn       func(ctx context.Context) (bool, lockOwner, error)
	isHeldFn        func(ctx context.Context) (bool, error)
	lockHolderFn    func(ctx context.Context) (lockOwner, bool, error)
	terminateFn     func(ctx context.Context, owner lockOwner) (bool, error)
	terminatedOwner []lockOwner
	closeCount      int
}

func (c *fakeLockConn) tryLock(ctx context.Context) (bool, lockOwner, error) {
	if c.tryLockFn != nil {
		return c.tryLockFn(ctx)
	}
	return true, c.owner, nil
}

func (c *fakeLockConn) isHeld(ctx context.Context) (bool, error) {
	if c.isHeldFn != nil {
		return c.isHeldFn(ctx)
	}
	return true, nil
}

func (c *fakeLockConn) lockHolder(ctx context.Context) (lockOwner, bool, error) {
	if c.lockHolderFn != nil {
		return c.lockHolderFn(ctx)
	}
	return lockOwner{}, false, nil
}

func (c *fakeLockConn) terminateOwner(ctx context.Context, owner lockOwner) (bool, error) {
	c.mu.Lock()
	c.terminatedOwner = append(c.terminatedOwner, owner)
	c.mu.Unlock()
	if c.terminateFn != nil {
		return c.terminateFn(ctx, owner)
	}
	return true, nil
}

func (c *fakeLockConn) isClosed() bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.closed
}

func (c *fakeLockConn) close(_ context.Context) error {
	c.mu.Lock()
	c.closed = true
	c.closeCount++
	c.mu.Unlock()
	return nil
}

func TestInstanceLockWatchTransientErrorRecovers(t *testing.T) {
	t.Run("open connection recovers on retry", func(t *testing.T) {
		clk := newFakeClock()
		logs := &captureHandler{}
		recovered := make(chan struct{})

		var mu sync.Mutex
		checks := 0
		conn := &fakeLockConn{
			owner: lockOwner{pid: 101, backendStart: clk.now()},
		}
		conn.isHeldFn = func(_ context.Context) (bool, error) {
			mu.Lock()
			checks++
			n := checks
			mu.Unlock()
			if n == 1 {
				return false, context.DeadlineExceeded
			}
			if n == 2 {
				close(recovered)
			}
			return true, nil
		}

		var dialCount int
		dial := func(_ context.Context) (lockConn, error) {
			dialCount++
			return conn, nil
		}

		lock, err := AcquireInstanceLock(context.Background(), "", time.Second, 5*time.Second,
			WithInstanceLockLogger(slog.New(logs)),
			withInstanceLockGrace(60*time.Second),
			withInstanceLockRetryInterval(time.Second),
			withInstanceLockClock(clk.now, clk.sleep),
			withInstanceLockDialer(dial),
		)
		if err != nil {
			t.Fatalf("acquire: %v", err)
		}
		defer lock.Release()

		select {
		case <-recovered:
		case err := <-lock.Lost():
			t.Fatalf("unexpected lock loss on transient timeout: %v", err)
		case <-time.After(2 * time.Second):
			t.Fatal("timed out waiting for transient check recovery")
		}

		select {
		case err := <-lock.Lost():
			t.Fatalf("unexpected lock loss after recovery: %v", err)
		default:
		}

		if dialCount != 1 {
			t.Fatalf("expected recovery on existing open connection (1 dial), got %d dials", dialCount)
		}
		warns := logs.warnRecords()
		if len(warns) != 1 {
			t.Fatalf("expected 1 WARN log, got %d: %+v", len(warns), warns)
		}
		if got := warns[0].attrs["attempt"]; got != int64(1) {
			t.Fatalf("expected WARN attempt=1, got %#v", got)
		}
	})

	t.Run("timed-out closed connection reconnects and re-acquires", func(t *testing.T) {
		clk := newFakeClock()
		logs := &captureHandler{}
		reacquired := make(chan struct{})

		conn1 := &fakeLockConn{owner: lockOwner{pid: 201, backendStart: clk.now()}}
		conn1.isHeldFn = func(_ context.Context) (bool, error) {
			conn1.mu.Lock()
			conn1.closed = true
			conn1.mu.Unlock()
			return false, context.DeadlineExceeded
		}

		var conn2Held int
		conn2 := &fakeLockConn{owner: lockOwner{pid: 202, backendStart: clk.now().Add(time.Second)}}
		conn2.isHeldFn = func(_ context.Context) (bool, error) {
			conn2.mu.Lock()
			conn2Held++
			n := conn2Held
			conn2.mu.Unlock()
			if n == 1 {
				close(reacquired)
			}
			return true, nil
		}

		var mu sync.Mutex
		dials := 0
		dial := func(_ context.Context) (lockConn, error) {
			mu.Lock()
			dials++
			n := dials
			mu.Unlock()
			if n == 1 {
				return conn1, nil
			}
			return conn2, nil
		}

		lock, err := AcquireInstanceLock(context.Background(), "", time.Second, 5*time.Second,
			WithInstanceLockLogger(slog.New(logs)),
			withInstanceLockGrace(60*time.Second),
			withInstanceLockRetryInterval(time.Second),
			withInstanceLockClock(clk.now, clk.sleep),
			withInstanceLockDialer(dial),
		)
		if err != nil {
			t.Fatalf("acquire: %v", err)
		}
		defer lock.Release()

		select {
		case <-reacquired:
		case err := <-lock.Lost():
			t.Fatalf("unexpected lock loss on timed-out connection: %v", err)
		case <-time.After(2 * time.Second):
			t.Fatal("timed out waiting for re-acquired connection to be checked")
		}

		warns := logs.warnRecords()
		if len(warns) < 1 || warns[0].attrs["attempt"] != int64(1) {
			t.Fatalf("expected WARN with attempt=1, got %+v", warns)
		}
	})
}

func TestInstanceLockWatchConnectionLossReacquires(t *testing.T) {
	t.Run("transient dial failure then re-acquire", func(t *testing.T) {
		clk := newFakeClock()
		logs := &captureHandler{}
		healthyAgain := make(chan struct{})

		conn1 := &fakeLockConn{owner: lockOwner{pid: 301, backendStart: clk.now()}}
		conn1.isHeldFn = func(_ context.Context) (bool, error) {
			conn1.mu.Lock()
			conn1.closed = true
			conn1.mu.Unlock()
			return false, io.EOF
		}

		var once sync.Once
		conn2 := &fakeLockConn{owner: lockOwner{pid: 302, backendStart: clk.now().Add(2 * time.Second)}}
		conn2.isHeldFn = func(_ context.Context) (bool, error) {
			once.Do(func() { close(healthyAgain) })
			return true, nil
		}

		var mu sync.Mutex
		dials := 0
		dial := func(_ context.Context) (lockConn, error) {
			mu.Lock()
			dials++
			n := dials
			mu.Unlock()
			switch n {
			case 1:
				return conn1, nil
			case 2, 3:
				return nil, errors.New("connection refused")
			default:
				return conn2, nil
			}
		}

		lock, err := AcquireInstanceLock(context.Background(), "", time.Second, 5*time.Second,
			WithInstanceLockLogger(slog.New(logs)),
			withInstanceLockGrace(60*time.Second),
			withInstanceLockRetryInterval(time.Second),
			withInstanceLockClock(clk.now, clk.sleep),
			withInstanceLockDialer(dial),
		)
		if err != nil {
			t.Fatalf("acquire: %v", err)
		}
		defer lock.Release()

		select {
		case <-healthyAgain:
		case err := <-lock.Lost():
			t.Fatalf("unexpected lock loss during transient reconnect: %v", err)
		case <-time.After(2 * time.Second):
			t.Fatal("timed out waiting for re-acquire")
		}

		warns := logs.warnRecords()
		if len(warns) != 3 {
			t.Fatalf("expected 3 WARN logs (1 check + 2 dial failures), got %d: %+v", len(warns), warns)
		}
		for i, wantAttempt := range []int64{1, 2, 3} {
			if got := warns[i].attrs["attempt"]; got != wantAttempt {
				t.Fatalf("warn[%d] attempt = %#v, want %d", i, got, wantAttempt)
			}
		}
	})

	t.Run("own stale backend terminated before re-acquire", func(t *testing.T) {
		clk := newFakeClock()
		logs := &captureHandler{}
		healthyAgain := make(chan struct{})
		oldOwner := lockOwner{pid: 401, backendStart: clk.now()}

		conn1 := &fakeLockConn{owner: oldOwner}
		conn1.isHeldFn = func(_ context.Context) (bool, error) {
			conn1.mu.Lock()
			conn1.closed = true
			conn1.mu.Unlock()
			return false, context.DeadlineExceeded
		}

		probeConn := &fakeLockConn{
			tryLockFn: func(_ context.Context) (bool, lockOwner, error) {
				return false, lockOwner{}, nil
			},
			lockHolderFn: func(_ context.Context) (lockOwner, bool, error) {
				return oldOwner, true, nil
			},
		}

		var once sync.Once
		conn2 := &fakeLockConn{owner: lockOwner{pid: 402, backendStart: clk.now().Add(time.Second)}}
		conn2.isHeldFn = func(_ context.Context) (bool, error) {
			once.Do(func() { close(healthyAgain) })
			return true, nil
		}

		var mu sync.Mutex
		dials := 0
		dial := func(_ context.Context) (lockConn, error) {
			mu.Lock()
			dials++
			n := dials
			mu.Unlock()
			switch n {
			case 1:
				return conn1, nil
			case 2:
				return probeConn, nil
			default:
				return conn2, nil
			}
		}

		lock, err := AcquireInstanceLock(context.Background(), "", time.Second, 5*time.Second,
			WithInstanceLockLogger(slog.New(logs)),
			withInstanceLockGrace(60*time.Second),
			withInstanceLockRetryInterval(time.Second),
			withInstanceLockClock(clk.now, clk.sleep),
			withInstanceLockDialer(dial),
		)
		if err != nil {
			t.Fatalf("acquire: %v", err)
		}
		defer lock.Release()

		select {
		case <-healthyAgain:
		case err := <-lock.Lost():
			t.Fatalf("unexpected lock loss when own stale session held lock: %v", err)
		case <-time.After(2 * time.Second):
			t.Fatal("timed out waiting for re-acquire after own stale session")
		}

		probeConn.mu.Lock()
		terminated := append([]lockOwner(nil), probeConn.terminatedOwner...)
		probeConn.mu.Unlock()
		if len(terminated) != 1 || !terminated[0].equal(oldOwner) {
			t.Fatalf("expected terminateOwner(%+v), got %+v", oldOwner, terminated)
		}
	})

	t.Run("terminate failure logs WARN once and continues recovery", func(t *testing.T) {
		permErr := errors.New("permission denied to terminate backend")
		cases := []struct {
			name        string
			terminateFn func(context.Context, lockOwner) (bool, error)
			wantErr     error
			wantErrMsg  string
		}{
			{
				name: "error",
				terminateFn: func(_ context.Context, _ lockOwner) (bool, error) {
					return false, permErr
				},
				wantErr: permErr,
			},
			{
				name: "false",
				terminateFn: func(_ context.Context, _ lockOwner) (bool, error) {
					return false, nil
				},
				wantErrMsg: "pg_terminate_backend returned false",
			},
		}

		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				clk := newFakeClock()
				logs := &captureHandler{}
				healthyAgain := make(chan struct{})
				oldOwner := lockOwner{pid: 411, backendStart: clk.now()}

				conn1 := &fakeLockConn{owner: oldOwner}
				conn1.isHeldFn = func(_ context.Context) (bool, error) {
					conn1.mu.Lock()
					conn1.closed = true
					conn1.mu.Unlock()
					return false, context.DeadlineExceeded
				}

				probeConn := &fakeLockConn{
					tryLockFn: func(_ context.Context) (bool, lockOwner, error) {
						return false, lockOwner{}, nil
					},
					lockHolderFn: func(_ context.Context) (lockOwner, bool, error) {
						return oldOwner, true, nil
					},
					terminateFn: tc.terminateFn,
				}

				var once sync.Once
				conn2 := &fakeLockConn{owner: lockOwner{pid: 412, backendStart: clk.now().Add(2 * time.Second)}}
				conn2.isHeldFn = func(_ context.Context) (bool, error) {
					once.Do(func() { close(healthyAgain) })
					return true, nil
				}

				var mu sync.Mutex
				dials := 0
				dial := func(_ context.Context) (lockConn, error) {
					mu.Lock()
					dials++
					n := dials
					mu.Unlock()
					switch n {
					case 1:
						return conn1, nil
					case 2, 3:
						return probeConn, nil
					default:
						return conn2, nil
					}
				}

				lock, err := AcquireInstanceLock(context.Background(), "", time.Second, 5*time.Second,
					WithInstanceLockLogger(slog.New(logs)),
					withInstanceLockGrace(60*time.Second),
					withInstanceLockRetryInterval(time.Second),
					withInstanceLockClock(clk.now, clk.sleep),
					withInstanceLockDialer(dial),
				)
				if err != nil {
					t.Fatalf("acquire: %v", err)
				}
				defer lock.Release()

				select {
				case <-healthyAgain:
				case err := <-lock.Lost():
					t.Fatalf("unexpected lock loss when terminateOwner failed: %v", err)
				case <-time.After(2 * time.Second):
					t.Fatal("timed out waiting for recovery after terminateOwner failure")
				}

				probeConn.mu.Lock()
				terminatedCount := len(probeConn.terminatedOwner)
				probeConn.mu.Unlock()
				if terminatedCount != 2 {
					t.Fatalf("expected 2 terminateOwner attempts, got %d", terminatedCount)
				}

				var termWarns []logRecord
				for _, r := range logs.warnRecords() {
					if r.msg == "instance advisory lock failed to terminate own previous session" {
						termWarns = append(termWarns, r)
					}
				}
				if len(termWarns) != 1 {
					t.Fatalf("expected 1 terminate-failure WARN log, got %d: %+v", len(termWarns), termWarns)
				}
				if got := termWarns[0].attrs["pid"]; got != int64(oldOwner.pid) {
					t.Fatalf("terminate WARN pid = %#v, want %d", got, oldOwner.pid)
				}
				loggedErr, ok := termWarns[0].attrs["err"].(error)
				if !ok || loggedErr == nil {
					t.Fatalf("terminate WARN err = %#v, want non-nil error", termWarns[0].attrs["err"])
				}
				if tc.wantErr != nil && !errors.Is(loggedErr, tc.wantErr) {
					t.Fatalf("terminate WARN err = %v, want %v", loggedErr, tc.wantErr)
				}
				if tc.wantErrMsg != "" && loggedErr.Error() != tc.wantErrMsg {
					t.Fatalf("terminate WARN err = %q, want %q", loggedErr.Error(), tc.wantErrMsg)
				}
			})
		}
	})
}

func TestInstanceLockWatchContendedAfterConnectionLossExits(t *testing.T) {
	clk := newFakeClock()
	startTime := clk.now()
	logs := &captureHandler{}

	conn1 := &fakeLockConn{owner: lockOwner{pid: 501, backendStart: startTime}}
	conn1.isHeldFn = func(_ context.Context) (bool, error) {
		conn1.mu.Lock()
		conn1.closed = true
		conn1.mu.Unlock()
		return false, io.EOF
	}

	otherOwner := lockOwner{pid: 999, backendStart: startTime.Add(5 * time.Second)}
	conn2 := &fakeLockConn{
		tryLockFn: func(_ context.Context) (bool, lockOwner, error) {
			return false, lockOwner{}, nil
		},
		lockHolderFn: func(_ context.Context) (lockOwner, bool, error) {
			return otherOwner, true, nil
		},
	}

	var mu sync.Mutex
	dials := 0
	dial := func(_ context.Context) (lockConn, error) {
		mu.Lock()
		dials++
		n := dials
		mu.Unlock()
		if n == 1 {
			return conn1, nil
		}
		return conn2, nil
	}

	lock, err := AcquireInstanceLock(context.Background(), "", time.Second, 5*time.Second,
		WithInstanceLockLogger(slog.New(logs)),
		withInstanceLockGrace(60*time.Second),
		withInstanceLockRetryInterval(time.Second),
		withInstanceLockClock(clk.now, clk.sleep),
		withInstanceLockDialer(dial),
	)
	if err != nil {
		t.Fatalf("acquire: %v", err)
	}
	defer lock.Release()

	select {
	case lossErr, ok := <-lock.Lost():
		if !ok || !errors.Is(lossErr, ErrInstanceLockContended) {
			t.Fatalf("expected ErrInstanceLockContended, got ok=%v err=%v", ok, lossErr)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("Lost() did not fire when another instance held the lock")
	}

	// Must fail closed immediately on contention, not wait out the 60s grace window.
	elapsed := clk.now().Sub(startTime)
	if elapsed >= 60*time.Second {
		t.Fatalf("expected immediate exit on contention, but waited %s", elapsed)
	}
}

func TestInstanceLockWatchFailurePastBoundExits(t *testing.T) {
	clk := newFakeClock()
	startTime := clk.now()
	logs := &captureHandler{}
	grace := 10 * time.Second

	conn1 := &fakeLockConn{owner: lockOwner{pid: 601, backendStart: startTime}}
	conn1.isHeldFn = func(_ context.Context) (bool, error) {
		conn1.mu.Lock()
		conn1.closed = true
		conn1.mu.Unlock()
		return false, io.EOF
	}

	dialErr := errors.New("connection refused")
	var mu sync.Mutex
	dials := 0
	dial := func(_ context.Context) (lockConn, error) {
		mu.Lock()
		dials++
		n := dials
		mu.Unlock()
		if n == 1 {
			return conn1, nil
		}
		return nil, dialErr
	}

	lock, err := AcquireInstanceLock(context.Background(), "", time.Second, 5*time.Second,
		WithInstanceLockLogger(slog.New(logs)),
		withInstanceLockGrace(grace),
		withInstanceLockRetryInterval(2*time.Second),
		withInstanceLockClock(clk.now, clk.sleep),
		withInstanceLockDialer(dial),
	)
	if err != nil {
		t.Fatalf("acquire: %v", err)
	}
	defer lock.Release()

	select {
	case lossErr, ok := <-lock.Lost():
		if !ok || !errors.Is(lossErr, dialErr) {
			t.Fatalf("expected wrapped dial error after grace bound, got ok=%v err=%v", ok, lossErr)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("Lost() did not fire past grace bound")
	}

	// Initial 5s checkEvery + 10s grace = 15s total elapsed.
	elapsed := clk.now().Sub(startTime)
	if elapsed != 5*time.Second+grace {
		t.Fatalf("expected exit at %s, got %s", 5*time.Second+grace, elapsed)
	}

	warns := logs.warnRecords()
	if len(warns) < 3 {
		t.Fatalf("expected multiple WARN retry logs, got %d: %+v", len(warns), warns)
	}
	for i, rec := range warns {
		wantAttempt := int64(i + 1)
		if got := rec.attrs["attempt"]; got != wantAttempt {
			t.Fatalf("warn[%d] attempt = %#v, want %d", i, got, wantAttempt)
		}
	}
}

func TestInstanceLockWatchExplicitUnlockExitsImmediately(t *testing.T) {
	clk := newFakeClock()
	conn := &fakeLockConn{
		owner: lockOwner{pid: 701, backendStart: clk.now()},
		isHeldFn: func(_ context.Context) (bool, error) {
			return false, nil
		},
	}

	lock, err := AcquireInstanceLock(context.Background(), "", time.Second, 5*time.Second,
		withInstanceLockClock(clk.now, clk.sleep),
		withInstanceLockDialer(func(_ context.Context) (lockConn, error) { return conn, nil }),
	)
	if err != nil {
		t.Fatalf("acquire: %v", err)
	}
	defer lock.Release()

	select {
	case lossErr, ok := <-lock.Lost():
		if !ok || !errors.Is(lossErr, ErrInstanceLockNotHeld) {
			t.Fatalf("expected ErrInstanceLockNotHeld, got ok=%v err=%v", ok, lossErr)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("Lost() did not fire when lock was explicitly not held")
	}
}

func TestInstanceLockReleaseCancelsRecoveryCleanly(t *testing.T) {
	inRecovery := make(chan struct{})
	conn := &fakeLockConn{owner: lockOwner{pid: 801, backendStart: time.Now()}}
	conn.isHeldFn = func(_ context.Context) (bool, error) {
		conn.mu.Lock()
		conn.closed = true
		conn.mu.Unlock()
		return false, io.EOF
	}

	var once sync.Once
	var mu sync.Mutex
	dials := 0
	dial := func(ctx context.Context) (lockConn, error) {
		mu.Lock()
		dials++
		n := dials
		mu.Unlock()
		if n == 1 {
			return conn, nil
		}
		once.Do(func() { close(inRecovery) })
		<-ctx.Done()
		return nil, ctx.Err()
	}

	lock, err := AcquireInstanceLock(context.Background(), "", time.Second, 10*time.Millisecond,
		withInstanceLockGrace(30*time.Second),
		withInstanceLockDialer(dial),
	)
	if err != nil {
		t.Fatalf("acquire: %v", err)
	}

	select {
	case <-inRecovery:
	case <-time.After(2 * time.Second):
		t.Fatal("watch never entered recovery")
	}

	done := make(chan struct{})
	go func() {
		lock.Release()
		close(done)
	}()

	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("Release hung while watch was in recovery")
	}

	select {
	case err, ok := <-lock.Lost():
		t.Fatalf("Release should not trigger Lost(), got ok=%v err=%v", ok, err)
	default:
	}
}

func TestInstanceLockReleaseDuringContentionDoesNotFireLost(t *testing.T) {
	clk := newFakeClock()
	startTime := clk.now()
	inLockHolder := make(chan struct{})

	conn1 := &fakeLockConn{owner: lockOwner{pid: 811, backendStart: startTime}}
	conn1.isHeldFn = func(_ context.Context) (bool, error) {
		conn1.mu.Lock()
		conn1.closed = true
		conn1.mu.Unlock()
		return false, io.EOF
	}

	var holderOnce sync.Once
	otherOwner := lockOwner{pid: 999, backendStart: startTime.Add(5 * time.Second)}
	conn2 := &fakeLockConn{
		tryLockFn: func(_ context.Context) (bool, lockOwner, error) {
			return false, lockOwner{}, nil
		},
		lockHolderFn: func(ctx context.Context) (lockOwner, bool, error) {
			holderOnce.Do(func() { close(inLockHolder) })
			<-ctx.Done()
			// Simulate the response arriving right as Release cancels watchCtx.
			return otherOwner, true, nil
		},
	}

	var mu sync.Mutex
	dials := 0
	dial := func(_ context.Context) (lockConn, error) {
		mu.Lock()
		dials++
		n := dials
		mu.Unlock()
		if n == 1 {
			return conn1, nil
		}
		return conn2, nil
	}

	lock, err := AcquireInstanceLock(context.Background(), "", time.Second, 5*time.Second,
		withInstanceLockGrace(60*time.Second),
		withInstanceLockRetryInterval(time.Second),
		withInstanceLockClock(clk.now, clk.sleep),
		withInstanceLockDialer(dial),
	)
	if err != nil {
		t.Fatalf("acquire: %v", err)
	}

	select {
	case <-inLockHolder:
	case <-time.After(2 * time.Second):
		t.Fatal("recovery never reached lockHolder")
	}

	done := make(chan struct{})
	go func() {
		lock.Release()
		close(done)
	}()

	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("Release hung while watch was reporting contention")
	}

	select {
	case err, ok := <-lock.Lost():
		t.Fatalf("Release during contention should not trigger Lost(), got ok=%v err=%v", ok, err)
	default:
	}
}

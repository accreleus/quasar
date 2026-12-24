package db

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"sync"
	"time"

	"github.com/jackc/pgx/v5"
)

// instanceLockKey is the session-level advisory lock one control plane holds per
// database for its whole life (#1760 rule 8): process-local lifecycle state is
// only correct with a single writer.
const instanceLockKey int64 = 0x7175617361720001

// DefaultInstanceLockGrace covers a Postgres restart or checkpoint stall before failing closed.
const DefaultInstanceLockGrace = 60 * time.Second

const (
	defaultInstanceLockCheckTimeout  = 10 * time.Second
	defaultInstanceLockRetryInterval = time.Second
	instanceLockCloseTimeout         = 2 * time.Second
)

// ErrInstanceLockTimeout: another control plane holds the database.
var ErrInstanceLockTimeout = errors.New("another control plane holds this database (instance advisory lock)")

// ErrInstanceLockContended: another control plane acquired the advisory lock
// while this instance was re-acquiring after a transient failure.
var ErrInstanceLockContended = errors.New("another control plane acquired this database (instance advisory lock)")

// ErrInstanceLockNotHeld: the active session no longer holds the advisory lock.
var ErrInstanceLockNotHeld = errors.New("advisory lock no longer held")

// lockOwner identifies the Postgres backend session holding the advisory lock.
type lockOwner struct {
	pid          int32
	backendStart time.Time
}

func (o lockOwner) valid() bool {
	return o.pid != 0 && !o.backendStart.IsZero()
}

func (o lockOwner) equal(other lockOwner) bool {
	return o.valid() && o.pid == other.pid && o.backendStart.Equal(other.backendStart)
}

// lockConn is the dedicated Postgres session holding the advisory lock.
type lockConn interface {
	tryLock(ctx context.Context) (bool, lockOwner, error)
	isHeld(ctx context.Context) (bool, error)
	lockHolder(ctx context.Context) (lockOwner, bool, error)
	terminateOwner(ctx context.Context, owner lockOwner) (bool, error)
	isClosed() bool
	close(ctx context.Context) error
}

type lockDialer func(ctx context.Context) (lockConn, error)

type pgxLockConn struct {
	conn *pgx.Conn
}

func (c *pgxLockConn) tryLock(ctx context.Context) (bool, lockOwner, error) {
	var got bool
	var pid int32
	var start *time.Time
	err := c.conn.QueryRow(ctx, `SELECT pg_try_advisory_lock($1), pg_backend_pid(),
		(SELECT backend_start FROM pg_stat_activity WHERE pid = pg_backend_pid())`,
		instanceLockKey).Scan(&got, &pid, &start)
	if err != nil {
		return false, lockOwner{}, err
	}
	var owner lockOwner
	if got && start != nil {
		owner = lockOwner{pid: pid, backendStart: *start}
	}
	return got, owner, nil
}

func (c *pgxLockConn) isHeld(ctx context.Context) (bool, error) {
	return isInstanceLockHeld(ctx, c.conn)
}

func (c *pgxLockConn) lockHolder(ctx context.Context) (lockOwner, bool, error) {
	var pid int32
	var start *time.Time
	err := c.conn.QueryRow(ctx, `SELECT l.pid, a.backend_start
		FROM pg_locks l
		LEFT JOIN pg_stat_activity a ON a.pid = l.pid
		WHERE l.locktype = 'advisory'
		  AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database())
		  AND l.classid = (($1::bigint >> 32) & 4294967295)::oid
		  AND l.objid = ($1::bigint & 4294967295)::oid
		  AND l.objsubid = 1
		  AND l.granted
		LIMIT 1`, instanceLockKey).Scan(&pid, &start)
	if errors.Is(err, pgx.ErrNoRows) {
		return lockOwner{}, false, nil
	}
	if err != nil {
		return lockOwner{}, false, err
	}
	owner := lockOwner{pid: pid}
	if start != nil {
		owner.backendStart = *start
	}
	return owner, true, nil
}

func (c *pgxLockConn) terminateOwner(ctx context.Context, owner lockOwner) (bool, error) {
	var terminated bool
	err := c.conn.QueryRow(ctx, `SELECT pg_terminate_backend(pid)
		FROM pg_stat_activity
		WHERE pid = $1
		  AND backend_start = $2
		  AND datname = current_database()`, owner.pid, owner.backendStart).Scan(&terminated)
	if errors.Is(err, pgx.ErrNoRows) {
		// The stale backend already exited between lockHolder and terminateOwner.
		return true, nil
	}
	return terminated, err
}

func (c *pgxLockConn) isClosed() bool {
	return c.conn.IsClosed()
}

func (c *pgxLockConn) close(ctx context.Context) error {
	return c.conn.Close(ctx)
}

type instanceLockConfig struct {
	checkEvery    time.Duration
	checkTimeout  time.Duration
	grace         time.Duration
	retryInterval time.Duration
	log           *slog.Logger
	dial          lockDialer
	now           func() time.Time
	sleep         func(ctx context.Context, d time.Duration) bool
}

// InstanceLockOption customizes AcquireInstanceLock beyond its defaults.
type InstanceLockOption func(*instanceLockConfig)

// WithInstanceLockLogger sets the logger for transient check warnings and recovery notices.
func WithInstanceLockLogger(log *slog.Logger) InstanceLockOption {
	return func(c *instanceLockConfig) {
		if log != nil {
			c.log = log
		}
	}
}

func withInstanceLockGrace(d time.Duration) InstanceLockOption {
	return func(c *instanceLockConfig) {
		if d > 0 {
			c.grace = d
		}
	}
}

func withInstanceLockCheckTimeout(d time.Duration) InstanceLockOption {
	return func(c *instanceLockConfig) {
		if d > 0 {
			c.checkTimeout = d
		}
	}
}

func withInstanceLockRetryInterval(d time.Duration) InstanceLockOption {
	return func(c *instanceLockConfig) {
		if d > 0 {
			c.retryInterval = d
		}
	}
}

func withInstanceLockDialer(dial lockDialer) InstanceLockOption {
	return func(c *instanceLockConfig) {
		if dial != nil {
			c.dial = dial
		}
	}
}

func withInstanceLockClock(now func() time.Time, sleep func(context.Context, time.Duration) bool) InstanceLockOption {
	return func(c *instanceLockConfig) {
		if now != nil {
			c.now = now
		}
		if sleep != nil {
			c.sleep = sleep
		}
	}
}

func defaultSleep(ctx context.Context, d time.Duration) bool {
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-ctx.Done():
		return false
	case <-t.C:
		return true
	}
}

func newInstanceLockConfig(databaseURL string, checkEvery time.Duration, opts []InstanceLockOption) instanceLockConfig {
	if checkEvery <= 0 {
		checkEvery = 5 * time.Second
	}
	cfg := instanceLockConfig{
		checkEvery: checkEvery,
		grace:      DefaultInstanceLockGrace,
		log:        slog.Default(),
		now:        time.Now,
		sleep:      defaultSleep,
		dial: func(ctx context.Context) (lockConn, error) {
			conn, err := pgx.Connect(ctx, databaseURL)
			if err != nil {
				return nil, err
			}
			return &pgxLockConn{conn: conn}, nil
		},
	}
	for _, opt := range opts {
		if opt != nil {
			opt(&cfg)
		}
	}
	if cfg.checkTimeout <= 0 {
		cfg.checkTimeout = 2 * cfg.checkEvery
		if cfg.checkTimeout > defaultInstanceLockCheckTimeout {
			cfg.checkTimeout = defaultInstanceLockCheckTimeout
		}
		if cfg.checkTimeout > cfg.grace {
			cfg.checkTimeout = cfg.grace
		}
	}
	if cfg.retryInterval <= 0 {
		cfg.retryInterval = cfg.checkEvery
		if cfg.retryInterval > defaultInstanceLockRetryInterval {
			cfg.retryInterval = defaultInstanceLockRetryInterval
		}
		if cfg.retryInterval > cfg.grace {
			cfg.retryInterval = cfg.grace
		}
	}
	return cfg
}

// InstanceLock is the held lock and its dedicated connection, outside the pool so
// a pool recycle can never release it.
type InstanceLock struct {
	conn  lockConn
	owner lockOwner
	cfg   instanceLockConfig

	lost        chan error
	watchCtx    context.Context
	watchCancel context.CancelFunc
	done        chan struct{}
	releaseOnce sync.Once
}

// AcquireInstanceLock waits up to wait for the lock, then watches the connection
// every checkEvery. Transient check failures or dropped connections are retried
// and re-acquired within DefaultInstanceLockGrace before reporting loss on Lost;
// contention with another instance fails closed immediately.
//
// Overlap bounds during recovery (with the default 5s checkEvery, 10s check
// timeout, 1s retry interval, and 60s grace): during a database outage this
// process may lose the lock yet keep running for up to the 60s grace window. If
// another control plane takes the lock during that time, the two instances
// overlap. When this instance can still reach Postgres, it sees the other holder
// on its first reconnect and exits: about 5s on a clean disconnect (up to about
// 15s if the old connection hangs through the 10s check timeout, plus 1s retry if
// that connection stayed open). When this instance cannot reach Postgres, the
// overlap is up to about 75s (5s checkEvery + 10s check timeout + 60s grace;
// retry sleeps and per-attempt timeouts are clamped to the remaining grace).
// During that unreachable window this instance's own database writes fail, but
// its in-process workers are not paused and can still send commands to agents
// until Lost fires.
func AcquireInstanceLock(ctx context.Context, databaseURL string, wait, checkEvery time.Duration, opts ...InstanceLockOption) (*InstanceLock, error) {
	cfg := newInstanceLockConfig(databaseURL, checkEvery, opts)
	conn, err := cfg.dial(ctx)
	if err != nil {
		return nil, fmt.Errorf("instance lock connection: %w", err)
	}
	deadline := cfg.now().Add(wait)
	var owner lockOwner
	for {
		var got bool
		got, owner, err = conn.tryLock(ctx)
		if err != nil {
			closeLockConn(conn)
			return nil, fmt.Errorf("instance lock: %w", err)
		}
		if got {
			break
		}
		remaining := deadline.Sub(cfg.now())
		if remaining <= 0 {
			closeLockConn(conn)
			return nil, ErrInstanceLockTimeout
		}
		pause := time.Second
		if remaining < pause {
			pause = remaining
		}
		if !cfg.sleep(ctx, pause) {
			closeLockConn(conn)
			return nil, ctx.Err()
		}
	}
	watchCtx, watchCancel := context.WithCancel(context.Background())
	l := &InstanceLock{
		conn:        conn,
		owner:       owner,
		cfg:         cfg,
		lost:        make(chan error, 1),
		watchCtx:    watchCtx,
		watchCancel: watchCancel,
		done:        make(chan struct{}),
	}
	go l.watch()
	return l, nil
}

func closeLockConn(conn lockConn) {
	if conn == nil {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), instanceLockCloseTimeout)
	defer cancel()
	_ = conn.close(ctx)
}

func (l *InstanceLock) closeConn() {
	closeLockConn(l.conn)
	l.conn = nil
}

func (l *InstanceLock) fail(err error) {
	l.lost <- err
	close(l.lost)
}

func (l *InstanceLock) watch() {
	defer close(l.done)
	for {
		if !l.cfg.sleep(l.watchCtx, l.cfg.checkEvery) {
			return
		}
		err := l.checkOnce()
		if err == nil {
			continue
		}
		if l.watchCtx.Err() != nil {
			return
		}
		if errors.Is(err, ErrInstanceLockNotHeld) {
			l.fail(err)
			return
		}
		if lossErr := l.recover(err); lossErr != nil {
			if l.watchCtx.Err() != nil {
				return
			}
			l.fail(lossErr)
			return
		}
	}
}

func (l *InstanceLock) checkOnce() error {
	ctx, cancel := context.WithTimeout(l.watchCtx, l.cfg.checkTimeout)
	defer cancel()
	held, err := l.conn.isHeld(ctx)
	if err != nil {
		return err
	}
	if !held {
		return ErrInstanceLockNotHeld
	}
	return nil
}

func (l *InstanceLock) recover(firstErr error) error {
	deadline := l.cfg.now().Add(l.cfg.grace)
	attempt := 1
	lastErr := firstErr
	terminateWarned := false

	l.cfg.log.Warn("instance advisory lock check failed; retrying",
		"attempt", attempt, "err", firstErr)

	// If the session is still open (transient error without disconnect), recheck
	// it once before replacing the connection so we do not needlessly release
	// the lock. Otherwise drop it immediately and reconnect.
	recheckExisting := l.conn != nil && !l.conn.isClosed()
	if !recheckExisting {
		l.closeConn()
	}

	firstRetry := true
	for {
		if l.watchCtx.Err() != nil {
			return nil
		}
		remaining := deadline.Sub(l.cfg.now())
		if remaining <= 0 {
			return fmt.Errorf("instance advisory lock not re-acquired within %s after %d attempts: %w",
				l.cfg.grace, attempt, lastErr)
		}

		if !firstRetry || recheckExisting {
			wait := l.cfg.retryInterval
			if remaining < wait {
				wait = remaining
			}
			if !l.cfg.sleep(l.watchCtx, wait) {
				return nil
			}
			remaining = deadline.Sub(l.cfg.now())
			if remaining <= 0 {
				return fmt.Errorf("instance advisory lock not re-acquired within %s after %d attempts: %w",
					l.cfg.grace, attempt, lastErr)
			}
		}
		firstRetry = false

		attemptTimeout := l.cfg.checkTimeout
		if remaining < attemptTimeout {
			attemptTimeout = remaining
		}
		attemptCtx, cancel := context.WithTimeout(l.watchCtx, attemptTimeout)

		if recheckExisting {
			held, err := l.conn.isHeld(attemptCtx)
			cancel()
			if l.watchCtx.Err() != nil {
				return nil
			}
			if err == nil {
				if held {
					l.cfg.log.Info("instance advisory lock check recovered", "attempts", attempt)
					return nil
				}
				return ErrInstanceLockNotHeld
			}
			l.closeConn()
			recheckExisting = false
			attempt++
			lastErr = err
			l.cfg.log.Warn("instance advisory lock check failed; reconnecting",
				"attempt", attempt, "err", err)
			continue
		}

		conn, err := l.cfg.dial(attemptCtx)
		if err != nil {
			cancel()
			if l.watchCtx.Err() != nil {
				return nil
			}
			attempt++
			lastErr = fmt.Errorf("reconnect: %w", err)
			l.cfg.log.Warn("instance advisory lock reconnect failed; retrying",
				"attempt", attempt, "err", err)
			continue
		}

		got, owner, err := conn.tryLock(attemptCtx)
		if err != nil {
			cancel()
			closeLockConn(conn)
			if l.watchCtx.Err() != nil {
				return nil
			}
			attempt++
			lastErr = fmt.Errorf("re-acquire: %w", err)
			l.cfg.log.Warn("instance advisory lock re-acquire failed; retrying",
				"attempt", attempt, "err", err)
			continue
		}

		if got {
			cancel()
			l.conn = conn
			l.owner = owner
			l.cfg.log.Info("instance advisory lock re-acquired", "attempts", attempt)
			return nil
		}

		holder, found, holderErr := conn.lockHolder(attemptCtx)
		if holderErr != nil {
			cancel()
			closeLockConn(conn)
			if l.watchCtx.Err() != nil {
				return nil
			}
			attempt++
			lastErr = fmt.Errorf("check lock holder: %w", holderErr)
			l.cfg.log.Warn("instance advisory lock holder check failed; retrying",
				"attempt", attempt, "err", holderErr)
			continue
		}

		if found && !l.owner.equal(holder) {
			cancel()
			closeLockConn(conn)
			return fmt.Errorf("%w (held by backend pid %d)", ErrInstanceLockContended, holder.pid)
		}

		if found && l.owner.equal(holder) {
			terminated, termErr := conn.terminateOwner(attemptCtx, l.owner)
			cancel()
			closeLockConn(conn)
			if l.watchCtx.Err() != nil {
				return nil
			}
			attempt++
			if (termErr != nil || !terminated) && !terminateWarned {
				terminateWarned = true
				if termErr == nil {
					termErr = errors.New("pg_terminate_backend returned false")
				}
				l.cfg.log.Warn("instance advisory lock failed to terminate own previous session",
					"attempt", attempt, "pid", l.owner.pid, "err", termErr)
			}
			lastErr = fmt.Errorf("previous lock session (pid %d) still releasing", l.owner.pid)
			l.cfg.log.Warn("instance advisory lock still held by own previous session; retrying",
				"attempt", attempt, "pid", l.owner.pid)
			continue
		}

		cancel()
		closeLockConn(conn)
		attempt++
		lastErr = errors.New("advisory lock released during contention check; retrying")
		l.cfg.log.Warn("instance advisory lock briefly contended; retrying",
			"attempt", attempt)
	}
}

// isInstanceLockHeld checks that this backend holds the exact 64-bit advisory
// lock (classid, objid, objsubid=1) in the current database.
func isInstanceLockHeld(ctx context.Context, conn *pgx.Conn) (bool, error) {
	var held bool
	err := conn.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM pg_locks
		WHERE locktype = 'advisory'
		  AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
		  AND pid = pg_backend_pid()
		  AND classid = (($1::bigint >> 32) & 4294967295)::oid
		  AND objid = ($1::bigint & 4294967295)::oid
		  AND objsubid = 1
		  AND granted)`, instanceLockKey).Scan(&held)
	return held, err
}

// Lost delivers why the lock was lost; nothing arrives while it is held.
func (l *InstanceLock) Lost() <-chan error { return l.lost }

// Release stops the watch and closes the connection, which releases the lock.
func (l *InstanceLock) Release() {
	l.releaseOnce.Do(func() {
		l.watchCancel()
		<-l.done // pgx.Conn is not safe for concurrent use
		l.closeConn()
	})
}

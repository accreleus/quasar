package db

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/jackc/pgx/v5"
)

// instanceLockKey is the session-level advisory lock one control plane holds per
// database for its whole life (#1760 rule 8): process-local lifecycle state is
// only correct with a single writer.
const instanceLockKey int64 = 0x7175617361720001

// ErrInstanceLockTimeout: another control plane holds the database.
var ErrInstanceLockTimeout = errors.New("another control plane holds this database (instance advisory lock)")

// InstanceLock is the held lock and its dedicated connection, outside the pool so
// a pool recycle can never release it.
type InstanceLock struct {
	conn *pgx.Conn
	lost chan error
	stop chan struct{}
	done chan struct{}
}

// AcquireInstanceLock waits up to wait for the lock, then watches the connection
// every checkEvery. Lost is closed with the cause when the connection fails,
// which is when Postgres has already released the lock.
func AcquireInstanceLock(ctx context.Context, databaseURL string, wait, checkEvery time.Duration) (*InstanceLock, error) {
	conn, err := pgx.Connect(ctx, databaseURL)
	if err != nil {
		return nil, fmt.Errorf("instance lock connection: %w", err)
	}
	deadline := time.Now().Add(wait)
	for {
		var got bool
		if err := conn.QueryRow(ctx, `SELECT pg_try_advisory_lock($1)`, instanceLockKey).Scan(&got); err != nil {
			_ = conn.Close(context.Background())
			return nil, fmt.Errorf("instance lock: %w", err)
		}
		if got {
			break
		}
		if time.Now().After(deadline) {
			_ = conn.Close(context.Background())
			return nil, ErrInstanceLockTimeout
		}
		select {
		case <-ctx.Done():
			_ = conn.Close(context.Background())
			return nil, ctx.Err()
		case <-time.After(time.Second):
		}
	}
	l := &InstanceLock{conn: conn, lost: make(chan error, 1), stop: make(chan struct{}), done: make(chan struct{})}
	go l.watch(checkEvery)
	return l, nil
}

func (l *InstanceLock) watch(every time.Duration) {
	defer close(l.done)
	t := time.NewTicker(every)
	defer t.Stop()
	for {
		select {
		case <-l.stop:
			return
		case <-t.C:
		}
		ctx, cancel := context.WithTimeout(context.Background(), every)
		held, err := isInstanceLockHeld(ctx, l.conn)
		cancel()
		if err == nil && !held {
			err = errors.New("advisory lock no longer held")
		}
		if err != nil {
			l.lost <- err
			close(l.lost)
			return
		}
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
	close(l.stop)
	<-l.done // pgx.Conn is not safe for concurrent use
	_ = l.conn.Close(context.Background())
}

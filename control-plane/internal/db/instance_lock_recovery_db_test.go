package db

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
)

func TestInstanceLockOutagePastBoundExits(t *testing.T) {
	u := testDBURL(t)
	ctx := context.Background()

	proxy, proxyURL := startTestPGProxy(t, u)
	grace := 300 * time.Millisecond
	lock, err := AcquireInstanceLock(ctx, proxyURL, 2*time.Second, 50*time.Millisecond,
		withInstanceLockGrace(grace),
		withInstanceLockRetryInterval(50*time.Millisecond),
	)
	if err != nil {
		t.Fatalf("acquire: %v", err)
	}
	defer lock.Release()

	// Cut the proxy completely so Postgres stays unreachable past the grace window.
	cutAt := time.Now()
	proxy.Close()

	select {
	case lossErr, ok := <-lock.Lost():
		if !ok || lossErr == nil {
			t.Fatalf("expected non-nil loss error past bound, got ok=%v err=%v", ok, lossErr)
		}
		if elapsed := time.Since(cutAt); elapsed < grace {
			t.Fatalf("exited before grace window elapsed: elapsed=%s grace=%s err=%v", elapsed, grace, lossErr)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("Lost() did not fire after outage exceeded grace window")
	}
}

func TestInstanceLockContendedAfterConnectionLossReturnsContendedError(t *testing.T) {
	u := testDBURL(t)
	ctx := context.Background()

	lock, err := AcquireInstanceLock(ctx, u, 2*time.Second, 50*time.Millisecond,
		withInstanceLockGrace(10*time.Second),
	)
	if err != nil {
		t.Fatalf("acquire: %v", err)
	}
	defer lock.Release()

	killer, err := pgx.Connect(ctx, u)
	if err != nil {
		t.Fatalf("connect killer: %v", err)
	}
	defer killer.Close(ctx)

	contender, err := pgx.Connect(ctx, u)
	if err != nil {
		t.Fatalf("connect contender: %v", err)
	}
	defer contender.Close(ctx)

	lockPID, err := findInstanceLockPID(ctx, killer)
	if err != nil {
		t.Fatalf("find lock pid: %v", err)
	}
	var contenderPID int32
	if err := contender.QueryRow(ctx, `SELECT pg_backend_pid()`).Scan(&contenderPID); err != nil {
		t.Fatalf("contender pid: %v", err)
	}

	contenderGot := make(chan error, 1)
	go func() {
		_, lerr := contender.Exec(ctx, `SELECT pg_advisory_lock($1)`, instanceLockKey)
		contenderGot <- lerr
	}()

	waitDeadline := time.Now().Add(3 * time.Second)
	for {
		var waiting bool
		err := killer.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM pg_locks
			WHERE locktype = 'advisory'
			  AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
			  AND pid = $1
			  AND classid = (($2::bigint >> 32) & 4294967295)::oid
			  AND objid = ($2::bigint & 4294967295)::oid
			  AND objsubid = 1
			  AND NOT granted)`, contenderPID, instanceLockKey).Scan(&waiting)
		if err != nil {
			t.Fatalf("check contender waiter: %v", err)
		}
		if waiting {
			break
		}
		if time.Now().After(waitDeadline) {
			t.Fatal("contender never queued on advisory lock")
		}
		time.Sleep(15 * time.Millisecond)
	}

	if _, err := killer.Exec(ctx, `SELECT pg_terminate_backend($1)`, lockPID); err != nil {
		t.Fatalf("terminate lock backend: %v", err)
	}
	if err := <-contenderGot; err != nil {
		t.Fatalf("contender lock: %v", err)
	}

	// Must fail closed immediately (far below the 10s grace window) with ErrInstanceLockContended.
	select {
	case lossErr, ok := <-lock.Lost():
		if !ok || !errors.Is(lossErr, ErrInstanceLockContended) {
			t.Fatalf("expected ErrInstanceLockContended, got ok=%v err=%v", ok, lossErr)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("Lost() did not fire promptly when another instance held the lock")
	}
}

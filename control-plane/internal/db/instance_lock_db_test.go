package db

import (
	"context"
	"errors"
	"os"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
)

func testDBURL(t *testing.T) string {
	t.Helper()
	u := os.Getenv("TEST_DATABASE_URL")
	if u == "" {
		t.Skip("TEST_DATABASE_URL not set; skipping DB integration test")
	}
	return u
}

func TestInstanceLockHeldChecksFullKey(t *testing.T) {
	u := testDBURL(t)
	ctx := context.Background()
	conn, err := pgx.Connect(ctx, u)
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	defer conn.Close(ctx)

	// Decoy 1: different upper 32 bits (classid), identical lower 32 bits (objid).
	decoyKey := instanceLockKey ^ (int64(1) << 40)
	var ok bool
	if err := conn.QueryRow(ctx, `SELECT pg_try_advisory_lock($1)`, decoyKey).Scan(&ok); err != nil || !ok {
		t.Fatalf("acquire decoy 64-bit lock: ok=%v err=%v", ok, err)
	}
	held, err := isInstanceLockHeld(ctx, conn)
	if err != nil {
		t.Fatalf("isInstanceLockHeld: %v", err)
	}
	if held {
		t.Fatal("decoy lock with same lower 32 bits matched instanceLockKey")
	}

	// Decoy 2: two-int4 advisory lock (objsubid=2) with the same classid and objid.
	hi := int32(uint64(instanceLockKey) >> 32)
	lo := int32(uint64(instanceLockKey) & 0xffffffff)
	if err := conn.QueryRow(ctx, `SELECT pg_try_advisory_lock($1, $2)`, hi, lo).Scan(&ok); err != nil || !ok {
		t.Fatalf("acquire decoy 2-int lock: ok=%v err=%v", ok, err)
	}
	held, err = isInstanceLockHeld(ctx, conn)
	if err != nil {
		t.Fatalf("isInstanceLockHeld: %v", err)
	}
	if held {
		t.Fatal("2-int advisory lock (objsubid=2) matched 64-bit instanceLockKey (objsubid=1)")
	}

	// Real key matches.
	if err := conn.QueryRow(ctx, `SELECT pg_try_advisory_lock($1)`, instanceLockKey).Scan(&ok); err != nil || !ok {
		t.Fatalf("acquire real lock: ok=%v err=%v", ok, err)
	}
	held, err = isInstanceLockHeld(ctx, conn)
	if err != nil {
		t.Fatalf("isInstanceLockHeld: %v", err)
	}
	if !held {
		t.Fatal("real instanceLockKey was not detected as held")
	}
}

func TestInstanceLockAcquireContentionLossAndRelease(t *testing.T) {
	u := testDBURL(t)
	ctx := context.Background()

	// 1. Acquire succeeds and stays healthy across watch ticks.
	lock, err := AcquireInstanceLock(ctx, u, 2*time.Second, 50*time.Millisecond)
	if err != nil {
		t.Fatalf("acquire: %v", err)
	}
	select {
	case err := <-lock.Lost():
		t.Fatalf("lock lost unexpectedly: %v", err)
	case <-time.After(150 * time.Millisecond):
	}

	// 2. Contention times out with ErrInstanceLockTimeout.
	if _, err := AcquireInstanceLock(ctx, u, 100*time.Millisecond, 50*time.Millisecond); !errors.Is(err, ErrInstanceLockTimeout) {
		t.Fatalf("contended acquire: got %v, want ErrInstanceLockTimeout", err)
	}

	// 3. Release frees the lock immediately so another holder can acquire it.
	lock.Release()

	lock2, err := AcquireInstanceLock(ctx, u, 2*time.Second, 50*time.Millisecond)
	if err != nil {
		t.Fatalf("re-acquire after release: %v", err)
	}
	defer lock2.Release()

	// 4. Loss: terminating the lock's backend triggers Lost().
	killer, err := pgx.Connect(ctx, u)
	if err != nil {
		t.Fatalf("connect killer: %v", err)
	}
	defer killer.Close(ctx)

	var pid int32
	if err := killer.QueryRow(ctx, `SELECT pid FROM pg_locks
		WHERE locktype = 'advisory'
		  AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
		  AND classid = (($1::bigint >> 32) & 4294967295)::oid
		  AND objid = ($1::bigint & 4294967295)::oid
		  AND objsubid = 1
		  AND granted`, instanceLockKey).Scan(&pid); err != nil {
		t.Fatalf("find lock backend pid: %v", err)
	}
	if _, err := killer.Exec(ctx, `SELECT pg_terminate_backend($1)`, pid); err != nil {
		t.Fatalf("terminate backend: %v", err)
	}

	select {
	case err, ok := <-lock2.Lost():
		if !ok || err == nil {
			t.Fatalf("expected non-nil loss error, got ok=%v err=%v", ok, err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("Lost() did not fire after backend termination")
	}
}

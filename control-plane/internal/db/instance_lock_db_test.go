package db

import (
	"context"
	"errors"
	"io"
	"net"
	"net/url"
	"os"
	"sync"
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

// testPGProxy sits between AcquireInstanceLock and Postgres so DB tests can
// inject a real check timeout or a full outage without stopping Postgres.
type testPGProxy struct {
	upstream string
	ln       net.Listener

	mu        sync.Mutex
	stallCh   chan struct{}
	closed    bool
	conns     map[net.Conn]struct{}
	accepting bool
}

func startTestPGProxy(t *testing.T, dbURL string) (*testPGProxy, string) {
	t.Helper()
	parsed, err := url.Parse(dbURL)
	if err != nil {
		t.Fatalf("parse TEST_DATABASE_URL: %v", err)
	}
	host := parsed.Hostname()
	port := parsed.Port()
	if port == "" {
		port = "5432"
	}
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen proxy: %v", err)
	}
	p := &testPGProxy{
		upstream:  net.JoinHostPort(host, port),
		ln:        ln,
		conns:     make(map[net.Conn]struct{}),
		accepting: true,
	}
	go p.serve()
	t.Cleanup(p.Close)

	parsed.Host = ln.Addr().String()
	return p, parsed.String()
}

func (p *testPGProxy) StallNextQuery() <-chan struct{} {
	ch := make(chan struct{})
	p.mu.Lock()
	p.stallCh = ch
	p.mu.Unlock()
	return ch
}

func (p *testPGProxy) Close() {
	p.mu.Lock()
	if p.closed {
		p.mu.Unlock()
		return
	}
	p.closed = true
	p.accepting = false
	conns := make([]net.Conn, 0, len(p.conns))
	for c := range p.conns {
		conns = append(conns, c)
	}
	p.mu.Unlock()

	_ = p.ln.Close()
	for _, c := range conns {
		_ = c.Close()
	}
}

func (p *testPGProxy) track(c net.Conn) bool {
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.closed {
		return false
	}
	p.conns[c] = struct{}{}
	return true
}

func (p *testPGProxy) untrack(c net.Conn) {
	p.mu.Lock()
	delete(p.conns, c)
	p.mu.Unlock()
}

func (p *testPGProxy) takeStall() chan struct{} {
	p.mu.Lock()
	defer p.mu.Unlock()
	ch := p.stallCh
	p.stallCh = nil
	return ch
}

func (p *testPGProxy) serve() {
	for {
		client, err := p.ln.Accept()
		if err != nil {
			return
		}
		if !p.track(client) {
			_ = client.Close()
			return
		}
		go p.handle(client)
	}
}

func (p *testPGProxy) handle(client net.Conn) {
	defer func() {
		p.untrack(client)
		_ = client.Close()
	}()
	upstream, err := net.DialTimeout("tcp", p.upstream, 5*time.Second)
	if err != nil {
		return
	}
	if !p.track(upstream) {
		_ = upstream.Close()
		return
	}
	defer func() {
		p.untrack(upstream)
		_ = upstream.Close()
	}()

	done := make(chan struct{})
	go func() {
		defer close(done)
		_, _ = io.Copy(client, upstream)
	}()

	buf := make([]byte, 4096)
	for {
		n, err := client.Read(buf)
		if n > 0 {
			if ch := p.takeStall(); ch != nil {
				close(ch)
				// Drop the forwarded query and hold this connection silent until
				// the client times out and closes it; new connections still pass.
				for {
					if _, rerr := client.Read(buf); rerr != nil {
						break
					}
				}
				break
			}
			if _, werr := upstream.Write(buf[:n]); werr != nil {
				break
			}
		}
		if err != nil {
			break
		}
	}
	_ = upstream.Close()
	_ = client.Close()
	<-done
}

func findInstanceLockPID(ctx context.Context, conn *pgx.Conn) (int32, error) {
	var pid int32
	err := conn.QueryRow(ctx, `SELECT pid FROM pg_locks
		WHERE locktype = 'advisory'
		  AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
		  AND classid = (($1::bigint >> 32) & 4294967295)::oid
		  AND objid = ($1::bigint & 4294967295)::oid
		  AND objsubid = 1
		  AND granted`, instanceLockKey).Scan(&pid)
	return pid, err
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

func TestInstanceLockTransientTimeoutRecovers(t *testing.T) {
	u := testDBURL(t)
	ctx := context.Background()

	proxy, proxyURL := startTestPGProxy(t, u)
	lock, err := AcquireInstanceLock(ctx, proxyURL, 2*time.Second, 100*time.Millisecond)
	if err != nil {
		t.Fatalf("acquire: %v", err)
	}
	defer lock.Release()

	// Stall one watch check past its timeout, while subsequent connections stay healthy.
	stalled := proxy.StallNextQuery()
	select {
	case <-stalled:
	case <-time.After(3 * time.Second):
		t.Fatal("watch check never arrived at proxy")
	}

	// Wait past the check timeout and recovery re-acquire; Lost() must not fire.
	select {
	case err, ok := <-lock.Lost():
		t.Fatalf("lock lost on transient check timeout: ok=%v err=%v", ok, err)
	case <-time.After(700 * time.Millisecond):
	}

	// Confirm the lock is actually held afterwards in Postgres.
	if _, err := AcquireInstanceLock(ctx, u, 150*time.Millisecond, 50*time.Millisecond); !errors.Is(err, ErrInstanceLockTimeout) {
		t.Fatalf("expected lock to remain held after transient timeout; contender got %v, want ErrInstanceLockTimeout", err)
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

	killer, err := pgx.Connect(ctx, u)
	if err != nil {
		t.Fatalf("connect killer: %v", err)
	}
	defer killer.Close(ctx)

	// 4. Connection loss without another holder re-acquires and continues.
	oldPID, err := findInstanceLockPID(ctx, killer)
	if err != nil {
		t.Fatalf("find lock backend pid: %v", err)
	}
	if _, err := killer.Exec(ctx, `SELECT pg_terminate_backend($1)`, oldPID); err != nil {
		t.Fatalf("terminate backend: %v", err)
	}

	var newPID int32
	deadline := time.Now().Add(3 * time.Second)
	for {
		select {
		case err, ok := <-lock2.Lost():
			t.Fatalf("lock lost after transient backend termination: ok=%v err=%v", ok, err)
		default:
		}
		pid, pidErr := findInstanceLockPID(ctx, killer)
		if pidErr == nil && pid != oldPID {
			newPID = pid
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("lock did not re-acquire on a new backend after termination (old pid=%d, last pid=%d, err=%v)", oldPID, pid, pidErr)
		}
		time.Sleep(25 * time.Millisecond)
	}
	if _, err := AcquireInstanceLock(ctx, u, 150*time.Millisecond, 50*time.Millisecond); !errors.Is(err, ErrInstanceLockTimeout) {
		t.Fatalf("expected lock to be held after re-acquire; contender got %v, want ErrInstanceLockTimeout", err)
	}

	// 5. Connection loss where another instance grabs the lock in the gap triggers Lost().
	contender, err := pgx.Connect(ctx, u)
	if err != nil {
		t.Fatalf("connect contender: %v", err)
	}
	defer contender.Close(ctx)

	var contenderPID int32
	if err := contender.QueryRow(ctx, `SELECT pg_backend_pid()`).Scan(&contenderPID); err != nil {
		t.Fatalf("contender pid: %v", err)
	}
	contenderGot := make(chan error, 1)
	go func() {
		_, lerr := contender.Exec(ctx, `SELECT pg_advisory_lock($1)`, instanceLockKey)
		contenderGot <- lerr
	}()

	// Wait until contender is queued on the advisory lock in Postgres so handoff
	// on backend termination is deterministic.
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

	if _, err := killer.Exec(ctx, `SELECT pg_terminate_backend($1)`, newPID); err != nil {
		t.Fatalf("terminate re-acquired backend: %v", err)
	}
	if err := <-contenderGot; err != nil {
		t.Fatalf("contender pg_advisory_lock: %v", err)
	}

	select {
	case err, ok := <-lock2.Lost():
		if !ok || err == nil {
			t.Fatalf("expected non-nil loss error when another instance took the lock, got ok=%v err=%v", ok, err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("Lost() did not fire when another instance grabbed the lock after connection loss")
	}
}

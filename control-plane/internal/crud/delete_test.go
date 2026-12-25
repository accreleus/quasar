package crud

// Integration tests for DELETE /v1/apps/{id} and DELETE /v1/hosts/{id}.
// Require Postgres: run via scripts/dev/dev.sh go-test-db (sets TEST_DATABASE_URL).
// All tests share a single DB and truncate in setup (-p 1 is mandatory).

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/httpx"
	"github.com/accreleus/quasar/control-plane/internal/migrate"
	"github.com/accreleus/quasar/control-plane/internal/session"
	"github.com/accreleus/quasar/control-plane/migrations"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"
)

// testPool opens a connection to the test database, runs migrations, truncates
// all rows, and registers a cleanup to close the pool.
func testPool(t *testing.T) *pgxpool.Pool {
	t.Helper()
	dbURL := os.Getenv("TEST_DATABASE_URL")
	if dbURL == "" {
		t.Skip("TEST_DATABASE_URL not set; skipping DB integration test")
	}
	if err := migrate.Run(migrations.FS, dbURL); err != nil {
		t.Fatalf("migrate: %v", err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	pool, err := pgxpool.New(ctx, dbURL)
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	if _, err := pool.Exec(ctx, `
		DELETE FROM session_metrics; DELETE FROM user_homes;
		DELETE FROM user_app_favourites;
		DELETE FROM sessions; DELETE FROM gpus; DELETE FROM hosts;
		DELETE FROM apps; DELETE FROM runtime_presets;
		DELETE FROM auth_tokens; DELETE FROM users;
	`); err != nil {
		pool.Close()
		t.Fatalf("truncate: %v", err)
	}
	t.Cleanup(pool.Close)
	return pool
}

// seedBasic inserts one user, one app, one host, and one GPU. Returns their IDs.
type basicIDs struct {
	userID, appID, hostID, gpuID string
}

func seedBasic(t *testing.T, pool *pgxpool.Pool) basicIDs {
	t.Helper()
	ctx := context.Background()
	var ids basicIDs
	mustExec(t, pool.QueryRow(ctx, `INSERT INTO users (email, username, password_hash)
		VALUES ('u@crud.test','u','x') RETURNING id::text`).Scan(&ids.userID))
	mustExec(t, pool.QueryRow(ctx, `INSERT INTO apps
		(name, default_vram_mb, default_encode_slots, default_width, default_height, default_fps, default_bitrate_kbps)
		VALUES ('testapp', 1024, 1, 1280, 720, 60, 6000) RETURNING id::text`).Scan(&ids.appID))
	mustExec(t, pool.QueryRow(ctx, `INSERT INTO hosts (node_name, status)
		VALUES ('host-1','offline') RETURNING id::text`).Scan(&ids.hostID))
	mustExec(t, pool.QueryRow(ctx, `INSERT INTO gpus (host_id, index, vram_mb_total, encode_slots_total)
		VALUES ($1, 0, 8192, 4) RETURNING id::text`, ids.hostID).Scan(&ids.gpuID))
	return ids
}

func mustExec(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatalf("seed: %v", err)
	}
}

// insertSession inserts a session in the given state, wired to the given app and host.
func insertSession(t *testing.T, pool *pgxpool.Pool, ids basicIDs, state string) string {
	t.Helper()
	var sessionID string
	mustExec(t, pool.QueryRow(context.Background(), `
		INSERT INTO sessions
			(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps)
		VALUES ($1, $2, $3, $4, $5, 1280, 720, 60, 6000)
		RETURNING id::text`,
		ids.userID, ids.appID, ids.hostID, ids.gpuID, state,
	).Scan(&sessionID))
	return sessionID
}

// insertHome inserts a user_homes row for the given (user, app, host).
func insertHome(t *testing.T, pool *pgxpool.Pool, ids basicIDs) string {
	t.Helper()
	var homeID string
	mustExec(t, pool.QueryRow(context.Background(), `
		INSERT INTO user_homes (user_id, app_id, host_id, provider, ref)
		VALUES ($1, $2, $3, 'local', '/data/home')
		RETURNING id::text`,
		ids.userID, ids.appID, ids.hostID,
	).Scan(&homeID))
	return homeID
}

// --- app-delete tests -------------------------------------------------------

func TestDeleteAppHeldHomeRefusesWithoutTombstone(t *testing.T) {
	pool := testPool(t)
	s := &store{pool: pool}
	ids := seedBasic(t, pool)
	homeID := insertHome(t, pool, ids)
	ctx := context.Background()
	_, err := pool.Exec(ctx, `INSERT INTO managed_home_claims
		(user_id,canonical_app_id,host_id,state,pending_home_session_id,pending_home_token,pending_home_started_at)
		VALUES ($1::uuid,$2::uuid,$3::uuid,'reserved',$4::uuid,$5::uuid,now())`,
		ids.userID, ids.appID, ids.hostID,
		"00000000-0000-4000-8000-000000000081", "00000000-0000-4000-8000-000000000082")
	mustExec(t, err)
	t.Cleanup(func() {
		_, cleanupErr := pool.Exec(context.Background(), `UPDATE managed_home_claims SET
			pending_home_session_id=NULL,pending_home_token=NULL,pending_home_started_at=NULL
			WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid`, ids.userID, ids.appID)
		if cleanupErr != nil {
			t.Errorf("clear test hold: %v", cleanupErr)
		}
	})
	_, err = s.deleteApp(ctx, "", ids.appID, false)
	if !errors.Is(err, ErrHomeCleanupPending) {
		t.Fatalf("held app delete = %v", err)
	}
	var tombstoned bool
	mustExec(t, pool.QueryRow(ctx, `SELECT gc_after IS NOT NULL FROM user_homes WHERE id=$1::uuid`, homeID).Scan(&tombstoned))
	if tombstoned {
		t.Fatal("refused app deletion partially tombstoned home")
	}
}

// TestDeleteApp_RefusedWhileActive: app-delete must return ErrAppHasActiveSessions
// when a non-terminal session references the app.
func TestDeleteApp_RefusedWhileActive(t *testing.T) {
	pool := testPool(t)
	s := &store{pool: pool}
	ids := seedBasic(t, pool)
	// Insert a running session.
	insertSession(t, pool, ids, "running")

	_, err := s.deleteApp(context.Background(), "", ids.appID, false)
	if !errors.Is(err, ErrAppHasActiveSessions) {
		t.Fatalf("expected ErrAppHasActiveSessions, got: %v", err)
	}
}

// TestDeleteApp_Succeeds: app-delete succeeds when no active sessions exist;
// asserts that managed homes are tombstoned and that terminal session history
// is cascade-deleted.
func TestDeleteApp_Succeeds(t *testing.T) {
	pool := testPool(t)
	s := &store{pool: pool}
	ids := seedBasic(t, pool)

	// Terminal session — should cascade away on delete.
	sessionID := insertSession(t, pool, ids, "stopped")
	// Managed home — should be tombstoned.
	homeID := insertHome(t, pool, ids)

	name, err := s.deleteApp(context.Background(), "", ids.appID, false)
	if err != nil {
		t.Fatalf("deleteApp: %v", err)
	}
	// The returned name is what the audit record carries; a uuid alone names a
	// row that no longer exists.
	if name != "testapp" {
		t.Fatalf("deleteApp returned name %q, want \"testapp\"", name)
	}

	ctx := context.Background()

	// App row must be gone.
	var appExists bool
	_ = pool.QueryRow(ctx, `SELECT EXISTS(SELECT 1 FROM apps WHERE id::text = $1)`, ids.appID).Scan(&appExists)
	if appExists {
		t.Fatal("app row still exists after delete")
	}

	// Terminal session must have cascaded.
	var sesExists bool
	_ = pool.QueryRow(ctx, `SELECT EXISTS(SELECT 1 FROM sessions WHERE id::text = $1)`, sessionID).Scan(&sesExists)
	if sesExists {
		t.Fatal("terminal session row was not cascade-deleted")
	}

	// Home row must be tombstoned (gc_after set) and its app_id cleared.
	var gcAfterIsSet bool
	_ = pool.QueryRow(ctx, `SELECT gc_after IS NOT NULL FROM user_homes WHERE id::text = $1`, homeID).Scan(&gcAfterIsSet)
	if !gcAfterIsSet {
		t.Fatal("home gc_after was not set (tombstone missing)")
	}
}

// TestDeleteApp_NotFound: deleting an unknown ID returns ErrNotFound.
func TestDeleteApp_NotFound(t *testing.T) {
	pool := testPool(t)
	s := &store{pool: pool}
	_, err := s.deleteApp(context.Background(), "", "00000000-0000-0000-0000-000000000000", false)
	if !errors.Is(err, ErrNotFound) {
		t.Fatalf("expected ErrNotFound, got: %v", err)
	}
}

// --- host-delete tests -------------------------------------------------------

// TestDeleteHost_RefusedWhileActiveSessions: host-delete must return
// ErrHostHasActiveSessions when a non-terminal session is on the host.
func TestDeleteHost_RefusedWhileActiveSessions(t *testing.T) {
	pool := testPool(t)
	s := &store{pool: pool}
	ids := seedBasic(t, pool)
	insertSession(t, pool, ids, "starting")

	_, err := s.deleteHost(context.Background(), "", ids.hostID)
	if !errors.Is(err, ErrHostHasActiveSessions) {
		t.Fatalf("expected ErrHostHasActiveSessions, got: %v", err)
	}
}

func TestDeleteHostWaitsForRunningTransitionBeforeTombstone(t *testing.T) {
	pool := testPool(t)
	s := &store{pool: pool}
	ids := seedBasic(t, pool)
	ctx := context.Background()
	_, err := pool.Exec(ctx, `UPDATE apps SET managed_home=true,home_container_path='/home/quasar' WHERE id=$1::uuid`, ids.appID)
	mustExec(t, err)
	insertHome(t, pool, ids)
	_, err = pool.Exec(ctx, `INSERT INTO managed_home_claims (user_id,canonical_app_id,host_id,state)
		VALUES ($1::uuid,$2::uuid,$3::uuid,'reserved')`, ids.userID, ids.appID, ids.hostID)
	mustExec(t, err)
	sessionID := insertSession(t, pool, ids, "starting")
	tx, err := pool.Begin(ctx)
	mustExec(t, err)
	defer tx.Rollback(ctx) //nolint:errcheck
	var locked string
	mustExec(t, tx.QueryRow(ctx, `SELECT id::text FROM sessions WHERE id=$1::uuid FOR UPDATE`, sessionID).Scan(&locked))
	result := make(chan error, 1)
	go func() { _, err := s.deleteHost(ctx, "", ids.hostID); result <- err }()
	select {
	case err := <-result:
		t.Fatalf("host deletion passed locked running transition: %v", err)
	case <-time.After(50 * time.Millisecond):
	}
	// Parked on the session row, the delete already holds the host row: host first is the order
	// agent-report transactions (agentws compat tools, hostcfg reconnect invalidation) rely on.
	for deadline := time.Now().Add(3 * time.Second); ; time.Sleep(10 * time.Millisecond) {
		_, err := pool.Exec(ctx, `SELECT 1 FROM hosts WHERE id=$1::uuid FOR NO KEY UPDATE NOWAIT`, ids.hostID)
		var pgErr *pgconn.PgError
		if errors.As(err, &pgErr) && pgErr.Code == "55P03" {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("host deletion waits on a session row without holding the host row (last probe: %v)", err)
		}
	}
	_, err = tx.Exec(ctx, `UPDATE sessions SET state='running' WHERE id=$1::uuid`, sessionID)
	mustExec(t, err)
	mustExec(t, tx.Commit(ctx))
	select {
	case err := <-result:
		if !errors.Is(err, ErrHostHasActiveSessions) {
			t.Fatalf("host deletion after running transition: %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("host deletion deadlocked against running transition")
	}
	var gc bool
	mustExec(t, pool.QueryRow(ctx, `SELECT gc_after IS NOT NULL FROM user_homes WHERE user_id=$1::uuid`, ids.userID).Scan(&gc))
	if gc {
		t.Fatal("host deletion tombstoned a running session's home")
	}
}

// TestDeleteHostHTTP_RefusesOwnMachine: a direct DELETE /v1/hosts/{id} for the host
// that shares the control plane's machine is 409 host_not_removable and the row
// survives; any other offline host is still forgotten (204).
func TestDeleteHostHTTP_RefusesOwnMachine(t *testing.T) {
	pool := testPool(t)
	ids := seedBasic(t, pool)
	h := NewHandler(pool)
	h.SetOwnMachine(func(node string) bool { return node == "host-1" })

	del := func(id string) *httptest.ResponseRecorder {
		req := httptest.NewRequest(http.MethodDelete, "/v1/hosts/"+id, nil)
		req.SetPathValue("id", id)
		rec := httptest.NewRecorder()
		h.handleDeleteHost(rec, req)
		return rec
	}
	rec := del(ids.hostID)
	if rec.Code != http.StatusConflict || !strings.Contains(rec.Body.String(), `"host_not_removable"`) {
		t.Fatalf("own machine: got %d %s, want 409 host_not_removable", rec.Code, rec.Body)
	}
	if !strings.Contains(rec.Body.String(), httpx.HostIsOwnMachineMessage) {
		t.Fatalf("own machine: body %s, want the shared own-machine message", rec.Body)
	}
	var n int
	_ = pool.QueryRow(context.Background(), `SELECT count(*) FROM hosts WHERE id::text=$1`, ids.hostID).Scan(&n)
	if n != 1 {
		t.Fatal("the control plane's own host row was dropped")
	}

	var other string
	mustExec(t, pool.QueryRow(context.Background(), `INSERT INTO hosts (node_name, status)
		VALUES ('host-2','offline') RETURNING id::text`).Scan(&other))
	if rec := del(other); rec.Code != http.StatusNoContent {
		t.Fatalf("normal forget: got %d %s, want 204", rec.Code, rec.Body)
	}
}

// TestDeleteHost_Succeeds: host-delete succeeds when offline and no active
// sessions exist; asserts homes tombstoned and GPU + terminal session cascaded.
func TestDeleteHost_Succeeds(t *testing.T) {
	pool := testPool(t)
	s := &store{pool: pool}
	ids := seedBasic(t, pool)

	// Terminal session and a managed home on this host.
	sessionID := insertSession(t, pool, ids, "failed")
	homeID := insertHome(t, pool, ids)

	nodeName, err := s.deleteHost(context.Background(), "", ids.hostID)
	if err != nil {
		t.Fatalf("deleteHost: %v", err)
	}
	if nodeName != "host-1" {
		t.Fatalf("deleteHost returned node_name %q, want \"host-1\"", nodeName)
	}

	ctx := context.Background()

	// Host row must be gone.
	var hostExists bool
	_ = pool.QueryRow(ctx, `SELECT EXISTS(SELECT 1 FROM hosts WHERE id::text = $1)`, ids.hostID).Scan(&hostExists)
	if hostExists {
		t.Fatal("host row still exists after delete")
	}

	// GPU must have cascaded.
	var gpuExists bool
	_ = pool.QueryRow(ctx, `SELECT EXISTS(SELECT 1 FROM gpus WHERE id::text = $1)`, ids.gpuID).Scan(&gpuExists)
	if gpuExists {
		t.Fatal("gpu row was not cascade-deleted")
	}

	// Terminal session must have cascaded.
	var sesExists bool
	_ = pool.QueryRow(ctx, `SELECT EXISTS(SELECT 1 FROM sessions WHERE id::text = $1)`, sessionID).Scan(&sesExists)
	if sesExists {
		t.Fatal("terminal session row was not cascade-deleted")
	}

	// Home must be tombstoned (gc_after set) and host_id nulled.
	var gcAfterIsSet bool
	_ = pool.QueryRow(ctx, `SELECT gc_after IS NOT NULL FROM user_homes WHERE id::text = $1`, homeID).Scan(&gcAfterIsSet)
	if !gcAfterIsSet {
		t.Fatal("home gc_after was not set (tombstone missing)")
	}
}

// TestDeleteHost_NotFound: deleting an unknown ID returns ErrNotFound.
func TestDeleteHost_NotFound(t *testing.T) {
	pool := testPool(t)
	s := &store{pool: pool}
	_, err := s.deleteHost(context.Background(), "", "00000000-0000-0000-0000-000000000000")
	if !errors.Is(err, ErrNotFound) {
		t.Fatalf("expected ErrNotFound, got: %v", err)
	}
}

// #1001: a live session mounting this app's home as a shared home refuses the
// delete, with no hold on the claim (a dispatch that was not cleanup-capable).
func TestDeleteApp_RefusedWhileASessionSharesItsHome(t *testing.T) {
	pool := testPool(t)
	s := &store{pool: pool}
	ids := seedBasic(t, pool)
	var desktop string
	mustExec(t, pool.QueryRow(context.Background(), `INSERT INTO apps (name, managed_home, kind, share_steam_library)
		VALUES ('KDE', true, 'desktop', true) RETURNING id::text`).Scan(&desktop))
	mustExec(t, pool.QueryRow(context.Background(), `INSERT INTO sessions
		(user_id, app_id, host_id, gpu_id, state, width, height, fps, bitrate_kbps, shared_home_app_id)
		VALUES ($1, $2, $3, $4, 'running', 1280, 720, 60, 6000, $5) RETURNING id::text`,
		ids.userID, desktop, ids.hostID, ids.gpuID, ids.appID).Scan(new(string)))

	_, err := s.deleteApp(context.Background(), "", ids.appID, false)
	if !errors.Is(err, ErrAppHasActiveSessions) {
		t.Fatalf("delete of an app whose home a live session shares = %v, want ErrAppHasActiveSessions", err)
	}
}

// An app delete never takes a host row: deleteHost holds it while it takes the homes.
func TestDeleteAppDoesNotWaitOnAHostDelete(t *testing.T) {
	pool := testPool(t)
	s := &store{pool: pool}
	ids := seedBasic(t, pool)
	insertHome(t, pool, ids)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	// deleteHost's statements on the host and its homes, in its order.
	del, err := pool.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer del.Rollback(context.Background()) //nolint:errcheck
	if _, err := del.Exec(ctx, `SELECT node_name FROM hosts WHERE id::text = $1 FOR UPDATE`, ids.hostID); err != nil {
		t.Fatal(err)
	}
	if _, err := s.deleteApp(ctx, "", ids.appID, false); err != nil {
		t.Fatalf("delete an app while a host delete holds the host of its home: %v", err)
	}
	if _, err := del.Exec(ctx, `UPDATE user_homes SET gc_after = COALESCE(gc_after, now()), host_id = NULL WHERE host_id::text = $1`, ids.hostID); err != nil {
		t.Fatal(err)
	}
	if _, err := del.Exec(ctx, `DELETE FROM hosts WHERE id::text = $1`, ids.hostID); err != nil {
		t.Fatal(err)
	}
	if err := del.Commit(ctx); err != nil {
		t.Fatal(err)
	}
}

// A user delete, an app delete and the home-hold cleanup each hold an ended session of the
// host while they take one of its claims (auth deleteUser, deleteApp, session
// clearQualifiedHomeHolds). The host delete takes its sessions before its claims, so it waits
// on that session holding no claim. Taking the claims first, its cascade then waited on the
// session while the other side waited on the claim: 40P01.
func TestDeleteHostLocksEndedSessionsBeforeClaims(t *testing.T) {
	pool := testPool(t)
	s := &store{pool: pool}
	ids := seedBasic(t, pool)
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	homeID := insertHome(t, pool, ids)
	_, err := pool.Exec(ctx, `INSERT INTO managed_home_claims (user_id,canonical_app_id,host_id,state)
		VALUES ($1::uuid,$2::uuid,$3::uuid,'reserved')`, ids.userID, ids.appID, ids.hostID)
	mustExec(t, err)
	sessionID := insertSession(t, pool, ids, "stopped")

	// auth deleteUser's two lock statements, in its order.
	other, err := pool.Begin(ctx)
	mustExec(t, err)
	defer other.Rollback(context.Background()) //nolint:errcheck
	_, err = other.Exec(ctx, `SELECT id::text,state FROM sessions WHERE user_id=$1::uuid ORDER BY id FOR UPDATE`, ids.userID)
	mustExec(t, err)
	deleted := make(chan error, 1)
	go func() { _, err := s.deleteHost(ctx, "", ids.hostID); deleted <- err }()
	awaitLockWait(t, ctx, pool, "the host delete")
	if _, err := other.Exec(ctx, `SELECT pending_home_token IS NOT NULL FROM managed_home_claims
		WHERE user_id=$1::uuid ORDER BY user_id,canonical_app_id FOR UPDATE`, ids.userID); err != nil {
		t.Fatalf("take a claim of the host while its delete waits on an ended session: %v", err)
	}
	mustExec(t, other.Commit(ctx))
	if err := <-deleted; err != nil {
		t.Fatalf("delete a host while another transaction holds its ended session, then its claim: %v", err)
	}

	var hosts, sessions int
	var claimOrphaned, homeOrphaned bool
	mustExec(t, pool.QueryRow(ctx, `SELECT
		(SELECT COUNT(*) FROM hosts WHERE id=$1::uuid),
		(SELECT COUNT(*) FROM sessions WHERE id=$2::uuid),
		(SELECT host_id IS NULL AND state='conflict' AND conflict_reason='claim_owner_missing'
		   FROM managed_home_claims WHERE user_id=$3::uuid AND canonical_app_id=$4::uuid),
		(SELECT host_id IS NULL AND gc_after IS NOT NULL FROM user_homes WHERE id=$5::uuid)`,
		ids.hostID, sessionID, ids.userID, ids.appID, homeID).Scan(&hosts, &sessions, &claimOrphaned, &homeOrphaned))
	if hosts != 0 || sessions != 0 || !claimOrphaned || !homeOrphaned {
		t.Fatalf("after the delete: %d host rows, %d session rows, claim orphaned %v, home orphaned and tombstoned %v; want 0, 0, true, true",
			hosts, sessions, claimOrphaned, homeOrphaned)
	}
}

// A host delete never takes a users or apps row: it updates each home once, so no foreign key
// is checked again. A user or app delete holds its own row (deleteApp with derived tiles, each
// tile's row too) while its cascade takes that row's homes; a host delete that updated a home
// twice waited on that row holding the home.
func TestDeleteHostDoesNotWaitOnAUserOrAppRow(t *testing.T) {
	pool := testPool(t)
	s := &store{pool: pool}
	ids := seedBasic(t, pool)
	homeID := insertHome(t, pool, ids)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	// The row locks a user delete and an app delete hold from their DELETE to their commit.
	held, err := pool.Begin(ctx)
	mustExec(t, err)
	defer held.Rollback(context.Background()) //nolint:errcheck
	_, err = held.Exec(ctx, `SELECT 1 FROM users WHERE id=$1::uuid FOR UPDATE`, ids.userID)
	mustExec(t, err)
	_, err = held.Exec(ctx, `SELECT 1 FROM apps WHERE id=$1::uuid FOR UPDATE`, ids.appID)
	mustExec(t, err)

	if _, err := s.deleteHost(ctx, "", ids.hostID); err != nil {
		t.Fatalf("delete a host while a user delete and an app delete hold the rows of its home: %v", err)
	}
	var orphaned bool
	mustExec(t, pool.QueryRow(ctx, `SELECT host_id IS NULL AND gc_after IS NOT NULL AND user_id IS NOT NULL AND app_id IS NOT NULL
		FROM user_homes WHERE id=$1::uuid`, homeID).Scan(&orphaned))
	if !orphaned {
		t.Fatal("the deleted host's home is not tombstoned with its host cleared and its user and app kept")
	}
}

// awaitLockWait returns once some backend of this database waits on a lock.
func awaitLockWait(t *testing.T, ctx context.Context, pool *pgxpool.Pool, what string) {
	t.Helper()
	for waiting := false; !waiting; time.Sleep(10 * time.Millisecond) {
		if err := pool.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM pg_stat_activity
			WHERE datname = current_database() AND wait_event_type = 'Lock')`).Scan(&waiting); err != nil {
			t.Fatalf("waiting for %s to wait on a lock: %v", what, err)
		}
	}
}

// claimGate parks its pool's first home-claim insert until release is closed.
type claimGate struct {
	once             sync.Once
	reached, release chan struct{}
}

func (g *claimGate) TraceQueryStart(ctx context.Context, _ *pgx.Conn, d pgx.TraceQueryStartData) context.Context {
	if strings.Contains(d.SQL, "INSERT INTO managed_home_claims") {
		g.once.Do(func() {
			close(g.reached)
			<-g.release
		})
	}
	return ctx
}

func (*claimGate) TraceQueryEnd(context.Context, *pgx.Conn, pgx.TraceQueryEndData) {}

// A launch and a managed swap hold the app's key share when they take the claim on its home;
// an app delete holds the claims when it takes the app row. The delete takes the app lock
// first, so it waits holding nothing, then answers for what the other side committed.
func TestDeleteAppAndALaunchOrASwapDoNotDeadlock(t *testing.T) {
	for _, side := range []string{"launch", "swap"} {
		t.Run(side, func(t *testing.T) {
			pool := testPool(t)
			s := &store{pool: pool}
			ids := seedBasic(t, pool)
			ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
			defer cancel()
			run := func(sql string, args ...any) {
				t.Helper()
				_, err := pool.Exec(ctx, sql, args...)
				mustExec(t, err)
			}
			run(`UPDATE hosts SET status='online', capacity_detection='ok' WHERE id=$1::uuid`, ids.hostID)
			run(`UPDATE apps SET managed_home=true, home_container_path='/home/quasar' WHERE id=$1::uuid`, ids.appID)
			run(`INSERT INTO entitlements (subject_type,subject_id,app_id,granted_by) VALUES ('all',NULL,$1::uuid,'admin')`, ids.appID)
			insertHome(t, pool, ids)
			run(`INSERT INTO managed_home_claims (user_id,canonical_app_id,host_id,state)
				VALUES ($1::uuid,$2::uuid,$3::uuid,'reserved')`, ids.userID, ids.appID, ids.hostID)
			t.Cleanup(func() {
				_, _ = pool.Exec(context.Background(), `UPDATE managed_home_claims SET
					pending_home_session_id=NULL,pending_home_token=NULL,pending_home_started_at=NULL`)
			})

			gate := &claimGate{reached: make(chan struct{}), release: make(chan struct{})}
			cfg, err := pgxpool.ParseConfig(os.Getenv("TEST_DATABASE_URL"))
			mustExec(t, err)
			cfg.ConnConfig.Tracer = gate
			gated, err := pgxpool.NewWithConfig(ctx, cfg)
			mustExec(t, err)
			t.Cleanup(gated.Close)
			open := sync.OnceFunc(func() { close(gate.release) })
			t.Cleanup(open)
			sessions := session.NewStore(gated)

			var other func() error
			var want error
			if side == "launch" {
				want = ErrAppHasActiveSessions
				other = func() error {
					_, err := sessions.ScheduleAndCreate(ctx, session.CreateParams{UserID: ids.userID, AppID: ids.appID,
						ManagedHome: true, Width: 1280, Height: 720, FPS: 60, BitrateKbps: 6000,
						H264Profile: "constrained-baseline", NeedEncodeSlots: 1, TokenExpires: time.Now().Add(time.Minute)})
					return err
				}
			} else {
				want = ErrHomeCleanupPending
				// The swapping session runs another app.
				from := ids
				mustExec(t, pool.QueryRow(ctx, `INSERT INTO apps (name) VALUES ('from') RETURNING id::text`).Scan(&from.appID))
				sessionID := insertSession(t, pool, from, "running")
				target, err := sessions.GetLaunchApp(ctx, ids.appID)
				mustExec(t, err)
				other = func() error {
					_, err := sessions.GuardHomeForSwapWithHold(ctx, sessionID, ids.userID, target, ids.hostID, true, "")
					return err
				}
			}
			done := make(chan error, 1)
			go func() { done <- other() }()
			select {
			case <-gate.reached:
			case err := <-done:
				t.Fatalf("%s ended before its home claim: %v", side, err)
			}
			deleted := make(chan error, 1)
			go func() { _, err := s.deleteApp(ctx, "", ids.appID, false); deleted <- err }()
			awaitLockWait(t, ctx, pool, "the app delete")
			open()
			if err := <-done; err != nil {
				t.Fatalf("%s beside a delete of its app: %v", side, err)
			}
			if err := <-deleted; !errors.Is(err, want) {
				t.Fatalf("app delete beside a %s = %v, want %v", side, err, want)
			}
		})
	}
}

// A host delete and an app delete tombstone their homes in id order: waiting on the lowest id,
// they hold no other. The higher id is stored first, so an unordered update takes it first.
func TestDeletesTombstoneHomesInIDOrder(t *testing.T) {
	const low, high = "00000000-0000-4000-8000-000000001871", "ffffffff-0000-4000-8000-000000001871"
	// Already tombstoned: the cascade touches those homes too.
	tombstoned := time.Date(2026, 1, 2, 3, 4, 5, 0, time.UTC)
	for name, del := range map[string]func(context.Context, *store, basicIDs) error{
		"host": func(ctx context.Context, s *store, ids basicIDs) error {
			_, err := s.deleteHost(ctx, "", ids.hostID)
			return err
		},
		"app": func(ctx context.Context, s *store, ids basicIDs) error {
			_, err := s.deleteApp(ctx, "", ids.appID, false)
			return err
		},
	} {
		t.Run(name, func(t *testing.T) {
			pool := testPool(t)
			ids := seedBasic(t, pool)
			ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
			defer cancel()
			var second string
			mustExec(t, pool.QueryRow(ctx, `INSERT INTO users (email, username, password_hash)
				VALUES ('u2@crud.test','u2','x') RETURNING id::text`).Scan(&second))
			for _, home := range [][2]string{{high, ids.userID}, {low, second}} {
				_, err := pool.Exec(ctx, `INSERT INTO user_homes (id, user_id, app_id, host_id, provider, ref, gc_after)
					VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'local', '/data/' || $1::text, $5)`,
					home[0], home[1], ids.appID, ids.hostID, tombstoned)
				mustExec(t, err)
			}
			held, err := pool.Begin(ctx)
			mustExec(t, err)
			defer held.Rollback(context.Background()) //nolint:errcheck
			_, err = held.Exec(ctx, `SELECT 1 FROM user_homes WHERE id=$1::uuid FOR UPDATE`, low)
			mustExec(t, err)
			deleted := make(chan error, 1)
			go func() { deleted <- del(ctx, &store{pool: pool}, ids) }()
			awaitLockWait(t, ctx, pool, "the "+name+" delete")
			if _, err := held.Exec(ctx, `SELECT 1 FROM user_homes WHERE id=$1::uuid FOR UPDATE`, high); err != nil {
				t.Fatalf("take the higher home id while the %s delete waits on the lower: %v", name, err)
			}
			mustExec(t, held.Rollback(ctx))
			if err := <-deleted; err != nil {
				t.Fatalf("%s delete: %v", name, err)
			}
			var kept int
			mustExec(t, pool.QueryRow(ctx, `SELECT count(*) FROM user_homes WHERE gc_after=$1`, tombstoned).Scan(&kept))
			if kept != 2 {
				t.Fatalf("%s delete: %d of 2 homes kept their earlier gc_after", name, kept)
			}
		})
	}
}

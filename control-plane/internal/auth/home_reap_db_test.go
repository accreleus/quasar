package auth

// #92: deleting a user tombstones its homes AND nudges every host that held one,
// so the backing store goes on the next agent poll instead of aging out of a
// grace window nobody is waiting on. TEST_DATABASE_URL-gated (see setup_test.go).
//
// That the nudge leaves a run the agent can claim NOW is asserted in
// cmd/quasar-control (TestReapNudgeLeavesAClaimableHomeGCRun): internal/jobs
// imports this package, so a test here cannot drive the real dispatcher.

import (
	"context"
	"errors"
	"sort"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"
)

func TestDeleteUserHeldHomeRefusesWithoutTombstone(t *testing.T) {
	pool := testDB(t)
	svc := testService(t, pool)
	ctx := context.Background()
	u, err := svc.Register(ctx, "held-delete@test.invalid", "held-delete", "quasar held home passphrase")
	if err != nil {
		t.Fatal(err)
	}
	a := seedAppRow(t, pool, t.Name()+"-app")
	h := seedHostRow(t, pool, t.Name()+"-host")
	homeID := seedHomeRow(t, pool, u.ID, a, h)
	_, err = pool.Exec(ctx, `INSERT INTO managed_home_claims
		(user_id,canonical_app_id,host_id,state,pending_home_session_id,pending_home_token,pending_home_started_at)
		VALUES ($1::uuid,$2::uuid,$3::uuid,'reserved',$4::uuid,$5::uuid,now())`,
		u.ID, a, h, "00000000-0000-4000-8000-000000000071", "00000000-0000-4000-8000-000000000072")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		_, cleanupErr := pool.Exec(context.Background(), `UPDATE managed_home_claims SET
			pending_home_session_id=NULL,pending_home_token=NULL,pending_home_started_at=NULL
			WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid`, u.ID, a)
		if cleanupErr != nil {
			t.Errorf("clear test hold: %v", cleanupErr)
		}
	})
	err = svc.DeleteUser(ctx, "", u.ID)
	if !errors.Is(err, ErrHomeCleanupPending) {
		t.Fatalf("held user delete = %v", err)
	}
	var count int
	var tombstoned bool
	if err := pool.QueryRow(ctx, `SELECT COUNT(*) FROM users WHERE id=$1::uuid`, u.ID).Scan(&count); err != nil {
		t.Fatal(err)
	}
	if count != 1 {
		t.Fatal("held user was deleted")
	}
	if err := pool.QueryRow(ctx, `SELECT gc_after IS NOT NULL FROM user_homes WHERE id=$1::uuid`, homeID).Scan(&tombstoned); err != nil {
		t.Fatal(err)
	}
	if tombstoned {
		t.Fatal("refused deletion partially tombstoned home")
	}
}

func TestEphemeralReaperSkipsHeldUserAndContinuesBatch(t *testing.T) {
	pool := testDB(t)
	svc := testService(t, pool)
	ctx := context.Background()
	var heldUser, freeUser string
	if err := pool.QueryRow(ctx, `INSERT INTO users (email,username,password_hash,ephemeral_expires_at)
		VALUES ('held-ephemeral@test.invalid','held-ephemeral','x',now()-interval '1 hour') RETURNING id::text`).Scan(&heldUser); err != nil {
		t.Fatal(err)
	}
	if err := pool.QueryRow(ctx, `INSERT INTO users (email,username,password_hash,ephemeral_expires_at)
		VALUES ('free-ephemeral@test.invalid','free-ephemeral','x',now()-interval '1 hour') RETURNING id::text`).Scan(&freeUser); err != nil {
		t.Fatal(err)
	}
	a := seedAppRow(t, pool, t.Name()+"-app")
	h := seedHostRow(t, pool, t.Name()+"-host")
	_, err := pool.Exec(ctx, `INSERT INTO managed_home_claims
		(user_id,canonical_app_id,host_id,state,pending_home_session_id,pending_home_token,pending_home_started_at)
		VALUES ($1::uuid,$2::uuid,$3::uuid,'reserved',$4::uuid,$5::uuid,now())`,
		heldUser, a, h, "00000000-0000-4000-8000-000000000091", "00000000-0000-4000-8000-000000000092")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		_, cleanupErr := pool.Exec(context.Background(), `UPDATE managed_home_claims SET
			pending_home_session_id=NULL,pending_home_token=NULL,pending_home_started_at=NULL
			WHERE user_id=$1::uuid AND canonical_app_id=$2::uuid`, heldUser, a)
		if cleanupErr != nil {
			t.Errorf("clear test hold: %v", cleanupErr)
		}
	})
	rep, err := svc.ReapEphemeral(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if rep.Deleted != 1 || rep.Failed != 0 {
		t.Fatalf("reap report = %+v", rep)
	}
	var remaining int
	if err := pool.QueryRow(ctx, `SELECT COUNT(*) FROM users WHERE id=$1::uuid`, heldUser).Scan(&remaining); err != nil {
		t.Fatal(err)
	}
	if remaining != 1 {
		t.Fatal("held ephemeral identity was reaped")
	}
	if err := pool.QueryRow(ctx, `SELECT COUNT(*) FROM users WHERE id=$1::uuid`, freeUser).Scan(&remaining); err != nil {
		t.Fatal(err)
	}
	if remaining != 0 {
		t.Fatal("unheld expired identity was not reaped")
	}
}

// fakeReaper records the hosts it was nudged with.
type fakeReaper struct{ hosts [][]string }

func (f *fakeReaper) ReapHomesOn(_ context.Context, hostIDs []string) {
	f.hosts = append(f.hosts, append([]string(nil), hostIDs...))
}

func seedAppRow(t *testing.T, pool *pgxpool.Pool, name string) string {
	t.Helper()
	var id string
	err := pool.QueryRow(context.Background(), `
		INSERT INTO apps
		(name, default_vram_mb, default_encode_slots, default_width, default_height,
		 default_fps, default_bitrate_kbps, runtime_spec)
		VALUES ($1, 512, 1, 1280, 720, 30, 2000, '{}') RETURNING id::text`, name).Scan(&id)
	if err != nil {
		t.Fatalf("seed app: %v", err)
	}
	return id
}

func seedHostRow(t *testing.T, pool *pgxpool.Pool, nodeName string) string {
	t.Helper()
	var id string
	err := pool.QueryRow(context.Background(),
		`INSERT INTO hosts (node_name, status) VALUES ($1, 'online') RETURNING id::text`,
		nodeName).Scan(&id)
	if err != nil {
		t.Fatalf("seed host: %v", err)
	}
	return id
}

func seedHomeRow(t *testing.T, pool *pgxpool.Pool, userID, appID, hostID string) string {
	t.Helper()
	var id string
	err := pool.QueryRow(context.Background(), `
		INSERT INTO user_homes (user_id, app_id, host_id, provider, ref)
		VALUES ($1::uuid, $2::uuid, $3::uuid, 'local', '/homes/x')
		RETURNING id::text`, userID, appID, hostID).Scan(&id)
	if err != nil {
		t.Fatalf("seed home: %v", err)
	}
	return id
}

func TestDeleteUserNudgesEveryHostHoldingAHome(t *testing.T) {
	pool := testDB(t)
	svc := testService(t, pool)
	ctx := context.Background()

	u, err := svc.Register(ctx, "reap1@test.invalid", "reap1", "quasar reap test passphrase")
	if err != nil {
		t.Fatalf("register: %v", err)
	}
	appA := seedAppRow(t, pool, t.Name()+"-app-a")
	appB := seedAppRow(t, pool, t.Name()+"-app-b")
	hostA := seedHostRow(t, pool, t.Name()+"-a")
	hostB := seedHostRow(t, pool, t.Name()+"-b")
	// Two homes on host A and one on host B: the nudge is per host, not per home.
	seedHomeRow(t, pool, u.ID, appA, hostA)
	seedHomeRow(t, pool, u.ID, appB, hostA)
	homeB := seedHomeRow(t, pool, u.ID, appA, hostB)

	fake := &fakeReaper{}
	svc.SetHomeReaper(fake)
	if err := svc.DeleteUser(ctx, "", u.ID); err != nil {
		t.Fatalf("delete user: %v", err)
	}

	if len(fake.hosts) != 1 {
		t.Fatalf("reaper called %d times, want 1", len(fake.hosts))
	}
	got := append([]string(nil), fake.hosts[0]...)
	sort.Strings(got)
	want := []string{hostA, hostB}
	sort.Strings(want)
	if len(got) != 2 || got[0] != want[0] || got[1] != want[1] {
		t.Fatalf("nudged hosts = %v, want %v", got, want)
	}

	// And the rows the nudge refers to are tombstoned + orphaned, which is what
	// makes storage.gcReapable hand them to the agent with no grace.
	var gcAfter *time.Time
	var userID *string
	if err := pool.QueryRow(ctx,
		`SELECT gc_after, user_id::text FROM user_homes WHERE id::text = $1`, homeB).
		Scan(&gcAfter, &userID); err != nil {
		t.Fatalf("read home: %v", err)
	}
	if gcAfter == nil {
		t.Error("home was not tombstoned")
	}
	if userID != nil {
		t.Errorf("home user_id = %v, want NULL (orphaned)", *userID)
	}
}

// A user with no homes produces no nudge at all — an empty batch must not
// enqueue a job run on nothing.
func TestDeleteUserWithNoHomesDoesNotNudge(t *testing.T) {
	pool := testDB(t)
	svc := testService(t, pool)
	ctx := context.Background()

	u, err := svc.Register(ctx, "reap2@test.invalid", "reap2", "quasar reap test passphrase")
	if err != nil {
		t.Fatalf("register: %v", err)
	}
	fake := &fakeReaper{}
	svc.SetHomeReaper(fake)
	if err := svc.DeleteUser(ctx, "", u.ID); err != nil {
		t.Fatalf("delete user: %v", err)
	}
	if len(fake.hosts) != 0 {
		t.Fatalf("reaper called with %v, want no call", fake.hosts)
	}
}

// The dev-agent identity reaper is the path that filled a host (#92): it must
// nudge once for the whole batch, covering every host any reaped identity held.
func TestReapEphemeralNudgesOncePerBatch(t *testing.T) {
	pool := testDB(t)
	svc := testService(t, pool)
	ctx := context.Background()

	app := seedAppRow(t, pool, t.Name()+"-app")
	hostA := seedHostRow(t, pool, t.Name()+"-a")
	hostB := seedHostRow(t, pool, t.Name()+"-b")

	for _, host := range []string{hostA, hostB} {
		tok, err := svc.MintEphemeral(ctx, RoleUser, time.Minute)
		if err != nil {
			t.Fatalf("mint ephemeral: %v", err)
		}
		seedHomeRow(t, pool, tok.User.ID, app, host)
		if _, err := pool.Exec(ctx,
			`UPDATE users SET ephemeral_expires_at = now() - interval '1 minute' WHERE id::text = $1`,
			tok.User.ID); err != nil {
			t.Fatalf("expire identity: %v", err)
		}
	}

	fake := &fakeReaper{}
	svc.SetHomeReaper(fake)
	rep, err := svc.ReapEphemeral(ctx)
	if err != nil {
		t.Fatalf("reap: %v", err)
	}
	if rep.Deleted != 2 {
		t.Fatalf("deleted = %d, want 2", rep.Deleted)
	}
	if rep.HostsNudged != 2 {
		t.Errorf("HostsNudged = %d, want 2", rep.HostsNudged)
	}
	if len(fake.hosts) != 1 || len(fake.hosts[0]) != 2 {
		t.Fatalf("reaper calls = %v, want one call carrying both hosts", fake.hosts)
	}
}

// A user delete never takes a host row: crud deleteHost holds it while it takes the homes.
func TestDeleteUserDoesNotWaitOnAHostDelete(t *testing.T) {
	pool := testDB(t)
	svc := testService(t, pool)
	u, err := svc.Register(context.Background(), "delete-race@test.invalid", "delete-race", "quasar delete race passphrase")
	if err != nil {
		t.Fatal(err)
	}
	h := seedHostRow(t, pool, t.Name()+"-host")
	seedHomeRow(t, pool, u.ID, seedAppRow(t, pool, t.Name()+"-app"), h)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	// deleteHost's statements on the host and its homes, in its order.
	del, err := pool.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer del.Rollback(context.Background()) //nolint:errcheck
	if _, err := del.Exec(ctx, `SELECT node_name FROM hosts WHERE id::text = $1 FOR UPDATE`, h); err != nil {
		t.Fatal(err)
	}
	if err := svc.DeleteUser(ctx, "", u.ID); err != nil {
		t.Fatalf("delete a user while a host delete holds the host of its home: %v", err)
	}
	if _, err := del.Exec(ctx, `UPDATE user_homes SET gc_after = COALESCE(gc_after, now()), host_id = NULL WHERE host_id::text = $1`, h); err != nil {
		t.Fatal(err)
	}
	if _, err := del.Exec(ctx, `DELETE FROM hosts WHERE id::text = $1`, h); err != nil {
		t.Fatal(err)
	}
	if err := del.Commit(ctx); err != nil {
		t.Fatal(err)
	}
}

// A user delete tombstones the user's homes in id order: waiting on the lowest id, it holds no
// other. The higher id is stored first, so an unordered update takes it first.
func TestDeleteUserTombstonesHomesInIDOrder(t *testing.T) {
	pool := testDB(t)
	svc := testService(t, pool)
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	u, err := svc.Register(ctx, "home-order@test.invalid", "home-order", "quasar home order passphrase")
	if err != nil {
		t.Fatal(err)
	}
	app := seedAppRow(t, pool, t.Name()+"-app")
	const low, high = "00000000-0000-4000-8000-000000001871", "ffffffff-0000-4000-8000-000000001871"
	// Already tombstoned: the cascade touches those homes too.
	tombstoned := time.Date(2026, 1, 2, 3, 4, 5, 0, time.UTC)
	for _, id := range []string{high, low} {
		if _, err := pool.Exec(ctx, `INSERT INTO user_homes (id, user_id, app_id, host_id, provider, ref, gc_after)
			VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'local', '/data/' || $1::text, $5)`,
			id, u.ID, app, seedHostRow(t, pool, t.Name()+id[:1]), tombstoned); err != nil {
			t.Fatal(err)
		}
	}
	held, err := pool.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer held.Rollback(context.Background()) //nolint:errcheck
	if _, err := held.Exec(ctx, `SELECT 1 FROM user_homes WHERE id = $1::uuid FOR UPDATE`, low); err != nil {
		t.Fatal(err)
	}
	deleted := make(chan error, 1)
	go func() { deleted <- svc.DeleteUser(ctx, "", u.ID) }()
	for waiting := false; !waiting; time.Sleep(10 * time.Millisecond) {
		if err := pool.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM pg_stat_activity
			WHERE datname = current_database() AND wait_event_type = 'Lock')`).Scan(&waiting); err != nil {
			t.Fatalf("waiting for the user delete to wait on the lower home id: %v", err)
		}
	}
	if _, err := held.Exec(ctx, `SELECT 1 FROM user_homes WHERE id = $1::uuid FOR UPDATE`, high); err != nil {
		t.Fatalf("take the higher home id while the user delete waits on the lower: %v", err)
	}
	if err := held.Rollback(ctx); err != nil {
		t.Fatal(err)
	}
	if err := <-deleted; err != nil {
		t.Fatalf("user delete: %v", err)
	}
	var kept int
	if err := pool.QueryRow(ctx, `SELECT count(*) FROM user_homes WHERE gc_after = $1`, tombstoned).Scan(&kept); err != nil {
		t.Fatal(err)
	}
	if kept != 2 {
		t.Fatalf("%d of 2 homes kept their earlier gc_after", kept)
	}
}

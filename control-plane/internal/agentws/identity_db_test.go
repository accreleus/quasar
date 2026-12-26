package agentws

import (
	"context"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/migrations"
)

type storedIdentity struct {
	SourceCommit   *string
	BuiltAt        *time.Time
	InstallMode    *string
	UpdaterPresent *bool
}

func readIdentity(t *testing.T, pool *pgxpool.Pool, hostID string) storedIdentity {
	t.Helper()
	var got storedIdentity
	if err := pool.QueryRow(context.Background(),
		`SELECT source_commit, built_at, install_mode, updater_present
		 FROM hosts WHERE id::text = $1`, hostID).
		Scan(&got.SourceCommit, &got.BuiltAt, &got.InstallMode, &got.UpdaterPresent); err != nil {
		t.Fatalf("query identity: %v", err)
	}
	return got
}

func TestReplaceHostIdentityStoresAllFourFields(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	s := storeWithMintedTokens(pool, nil)
	hostID := seedHost(t, pool)

	// A fresh host is identity-unknown: nothing has said anything yet.
	if got := readIdentity(t, pool, hostID); got.SourceCommit != nil || got.BuiltAt != nil ||
		got.InstallMode != nil || got.UpdaterPresent != nil {
		t.Fatalf("fresh host: got %+v, want all NULL", got)
	}

	id, dropped := identityFromRegister(RegisterMsg{
		SourceCommit:   strPtr("1f0c1e0e0c5a9d1b7a2f3e4d5c6b7a8901234567"),
		BuiltAt:        strPtr("2026-09-04T12:00:00Z"),
		InstallMode:    strPtr("registry"),
		UpdaterPresent: boolPtr(true),
	})
	if len(dropped) != 0 {
		t.Fatalf("valid identity was partly dropped: %v", dropped)
	}
	if err := s.replaceHostIdentity(context.Background(), hostID, id); err != nil {
		t.Fatalf("replace identity: %v", err)
	}

	got := readIdentity(t, pool, hostID)
	if got.SourceCommit == nil || *got.SourceCommit != "1f0c1e0e0c5a9d1b7a2f3e4d5c6b7a8901234567" {
		t.Errorf("source_commit = %v", got.SourceCommit)
	}
	if got.BuiltAt == nil || !got.BuiltAt.UTC().Equal(time.Date(2026, 9, 4, 12, 0, 0, 0, time.UTC)) {
		t.Errorf("built_at = %v", got.BuiltAt)
	}
	if got.InstallMode == nil || *got.InstallMode != "registry" {
		t.Errorf("install_mode = %v", got.InstallMode)
	}
	if got.UpdaterPresent == nil || !*got.UpdaterPresent {
		t.Errorf("updater_present = %v", got.UpdaterPresent)
	}
}

// The rule this migration exists for: identity is REPLACED WHOLESALE, so an
// agent downgraded to a pre-amendment build reads as unknown rather than
// keeping a commit that describes nothing running. Deliberately unlike
// storage/codecs/readiness, which are keep-if-absent.
func TestReplaceHostIdentityNullsEveryAbsentFieldOnTheNextRegister(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	s := storeWithMintedTokens(pool, nil)
	hostID := seedHost(t, pool)

	known, _ := identityFromRegister(RegisterMsg{
		SourceCommit:   strPtr("1f0c1e0e0c5a9d1b7a2f3e4d5c6b7a8901234567"),
		BuiltAt:        strPtr("2026-09-04T12:00:00Z"),
		InstallMode:    strPtr("source"),
		UpdaterPresent: boolPtr(false),
	})
	if err := s.replaceHostIdentity(context.Background(), hostID, known); err != nil {
		t.Fatalf("replace identity: %v", err)
	}
	// `false` is a real answer and must survive as false, not become NULL.
	if got := readIdentity(t, pool, hostID); got.UpdaterPresent == nil || *got.UpdaterPresent {
		t.Fatalf("updater_present after a false report = %v, want false", got.UpdaterPresent)
	}

	// Now a pre-amendment agent registers: no identity fields at all.
	old, _ := identityFromRegister(RegisterMsg{})
	if err := s.replaceHostIdentity(context.Background(), hostID, old); err != nil {
		t.Fatalf("replace identity (old agent): %v", err)
	}
	got := readIdentity(t, pool, hostID)
	if got.SourceCommit != nil || got.BuiltAt != nil || got.InstallMode != nil || got.UpdaterPresent != nil {
		t.Errorf("after a pre-amendment register: got %+v, want all NULL", got)
	}
}

// A value outside the closed vocabulary must never reach the column: the CHECK
// would refuse the write and take the whole registration down with it.
func TestReplaceHostIdentityDropsAnUnknownInstallModeRatherThanFailingTheWrite(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	s := storeWithMintedTokens(pool, nil)
	hostID := seedHost(t, pool)

	id, dropped := identityFromRegister(RegisterMsg{
		SourceCommit: strPtr("1f0c1e0"), // short, and valid: 7-40 hex, stored as sent
		InstallMode:  strPtr("kubernetes"),
	})
	if len(dropped) != 1 || dropped[0] != "install_mode" {
		t.Fatalf("dropped = %v, want [install_mode]", dropped)
	}
	if err := s.replaceHostIdentity(context.Background(), hostID, id); err != nil {
		t.Fatalf("replace identity: %v", err)
	}
	got := readIdentity(t, pool, hostID)
	if got.InstallMode != nil {
		t.Errorf("install_mode = %v, want NULL", *got.InstallMode)
	}
	if got.SourceCommit == nil || *got.SourceCommit != "1f0c1e0" {
		t.Errorf("source_commit = %v, want the short sha stored exactly as sent", got.SourceCommit)
	}
}

// Migration 0074's other halves, asserted where they can actually be seen.
func TestMigration0074AddsThePlatformReleaseSurface(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	ctx := context.Background()

	// instance_settings gains two DEFAULTED columns, so the singleton row
	// upgrades in place with no seeding step.
	var channel, branch string
	if err := pool.QueryRow(ctx, `
		INSERT INTO instance_settings (id) VALUES (true)
		ON CONFLICT (id) DO UPDATE SET id = true
		RETURNING release_channel, release_edge_branch`).Scan(&channel, &branch); err != nil {
		t.Fatalf("instance_settings: %v", err)
	}
	if channel != "stable" || branch != "develop" {
		t.Errorf("defaults = %q/%q, want stable/develop", channel, branch)
	}

	if _, err := pool.Exec(ctx,
		`UPDATE instance_settings SET release_channel = 'nightly'`); err == nil {
		t.Error("release_channel accepted a value outside (stable, edge)")
	}

	// platform_releases: the detector's idempotency key is (channel,
	// source_commit), and version is unique only where it is non-null.
	insert := `INSERT INTO platform_releases (channel, version, source_commit, built_at, schema_version)
	           VALUES ($1, $2, $3, now(), 74)`
	if _, err := pool.Exec(ctx, insert, "stable", "0.2.0", "aaaa"); err != nil {
		t.Fatalf("insert stable release: %v", err)
	}
	if _, err := pool.Exec(ctx, insert, "stable", "0.2.1", "aaaa"); err == nil {
		t.Error("re-detecting the same commit on the same channel inserted a duplicate")
	}
	// The same commit on the OTHER channel is legitimate (an edge build later tagged).
	if _, err := pool.Exec(ctx, insert, "edge", nil, "aaaa"); err != nil {
		t.Errorf("same commit on the other channel was refused: %v", err)
	}
	if _, err := pool.Exec(ctx, insert, "edge", nil, "bbbb"); err != nil {
		t.Errorf("a second NULL-version edge row was refused by the partial unique index: %v", err)
	}
	if _, err := pool.Exec(ctx, insert, "edge", "0.2.0", "cccc"); err == nil {
		t.Error("two rows claiming version 0.2.0 were allowed")
	}

	if _, err := pool.Exec(ctx, `DELETE FROM platform_releases`); err != nil {
		t.Fatalf("cleanup: %v", err)
	}
}

// The down migration, exercised for real but inside a transaction that is
// rolled back: an untested down is how a rollback discovers its own syntax
// error, and the alternative (golang-migrate Steps(-1) against the shared test
// database) would leave every later package running against a schema this test
// tore down.
func TestMigration0074DownDropsEverythingItAdded(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	ctx := context.Background()

	// Every later table that references platform_releases has to go first — the
	// order golang-migrate itself uses. A migration that adds another dependent
	// belongs at the head of this list, or 0074's DROP TABLE fails with
	// "other objects depend on it".
	dependents := make([][]byte, 0, 2)
	for _, name := range []string{
		"0080_platform_release_webhook.down.sql",
		"0075_platform_apply.down.sql",
	} {
		sql, err := migrations.FS.ReadFile(name)
		if err != nil {
			t.Fatalf("read down migration %s: %v", name, err)
		}
		dependents = append(dependents, sql)
	}
	down, err := migrations.FS.ReadFile("0074_platform_release_identity.down.sql")
	if err != nil {
		t.Fatalf("read down migration: %v", err)
	}

	tx, err := pool.Begin(ctx)
	if err != nil {
		t.Fatalf("begin: %v", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck

	for _, sql := range dependents {
		if _, err := tx.Exec(ctx, string(sql)); err != nil {
			t.Fatalf("dependent down migration: %v", err)
		}
	}
	if _, err := tx.Exec(ctx, string(down)); err != nil {
		t.Fatalf("down migration: %v", err)
	}

	var n int
	if err := tx.QueryRow(ctx, `
		SELECT count(*) FROM information_schema.columns
		WHERE (table_name = 'hosts'
		       AND column_name IN ('source_commit','built_at','install_mode','updater_present'))
		   OR (table_name = 'instance_settings'
		       AND column_name IN ('release_channel','release_edge_branch'))`).Scan(&n); err != nil {
		t.Fatalf("count columns: %v", err)
	}
	if n != 0 {
		t.Errorf("%d of the six added columns survived the down migration", n)
	}

	if err := tx.QueryRow(ctx,
		`SELECT count(*) FROM information_schema.tables WHERE table_name = 'platform_releases'`).
		Scan(&n); err != nil {
		t.Fatalf("count tables: %v", err)
	}
	if n != 0 {
		t.Error("platform_releases survived the down migration")
	}
}

// Migration 0095 round trip inside a rolled-back transaction (see
// TestMigration0074DownDropsEverythingItAdded for why not Steps(-1)): the down
// must survive a live owned row, and the up must re-apply over its result.
func TestMigration0095RoundTripsAnOwnedHost(t *testing.T) {
	t.Parallel()
	pool := testPool(t)
	ctx := context.Background()
	// The files carry their own BEGIN/COMMIT, which must not end the test's
	// transaction early.
	read := func(name string) string {
		sql, err := migrations.FS.ReadFile(name)
		if err != nil {
			t.Fatalf("read %s: %v", name, err)
		}
		s := strings.Replace(string(sql), "BEGIN;", "", 1)
		return strings.Replace(s, "COMMIT;", "", 1)
	}
	up, down := read("0095_owned_install_identity.up.sql"), read("0095_owned_install_identity.down.sql")

	tx, err := pool.Begin(ctx)
	if err != nil {
		t.Fatalf("begin: %v", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck

	var ownedID, registryID string
	if err := tx.QueryRow(ctx, `
		INSERT INTO hosts (node_name, status, install_mode, recovery_actor_version,
		                   recovery_actor_source_commit, seed_version)
		VALUES ('mig95-owned', 'online', 'owned', '0.4.0', 'abcdef0', '0.4.0') RETURNING id::text`).
		Scan(&ownedID); err != nil {
		t.Fatalf("insert owned host: %v", err)
	}
	if err := tx.QueryRow(ctx, `
		INSERT INTO hosts (node_name, status, install_mode)
		VALUES ('mig95-registry', 'online', 'registry') RETURNING id::text`).Scan(&registryID); err != nil {
		t.Fatalf("insert registry host: %v", err)
	}

	if _, err := tx.Exec(ctx, down); err != nil {
		t.Fatalf("down migration with a live owned row: %v", err)
	}
	var n int
	if err := tx.QueryRow(ctx, `
		SELECT count(*) FROM information_schema.columns WHERE table_name = 'hosts'
		  AND column_name IN ('recovery_actor_version','recovery_actor_source_commit','seed_version')`).
		Scan(&n); err != nil {
		t.Fatalf("count columns: %v", err)
	}
	if n != 0 {
		t.Errorf("%d of the three added columns survived the down migration", n)
	}
	var owned, registry *string
	if err := tx.QueryRow(ctx, `SELECT
		(SELECT install_mode FROM hosts WHERE id::text = $1),
		(SELECT install_mode FROM hosts WHERE id::text = $2)`, ownedID, registryID).
		Scan(&owned, &registry); err != nil {
		t.Fatalf("read modes: %v", err)
	}
	if owned != nil {
		t.Errorf("owned host after down: install_mode = %q, want NULL (identity-unknown)", *owned)
	}
	if registry == nil || *registry != "registry" {
		t.Errorf("registry host after down: install_mode = %v, want untouched", registry)
	}
	refused := func(label, sql string, args ...any) {
		t.Helper()
		if _, err := tx.Exec(ctx, `SAVEPOINT refused`); err != nil {
			t.Fatal(err)
		}
		if _, err := tx.Exec(ctx, sql, args...); err == nil {
			t.Error(label)
		}
		if _, err := tx.Exec(ctx, `ROLLBACK TO SAVEPOINT refused`); err != nil {
			t.Fatal(err)
		}
	}
	refused("the narrowed CHECK still admits 'owned' after down",
		`UPDATE hosts SET install_mode = 'owned' WHERE id::text = $1`, ownedID)

	if _, err := tx.Exec(ctx, up); err != nil {
		t.Fatalf("up migration after down: %v", err)
	}
	if _, err := tx.Exec(ctx, `
		UPDATE hosts SET install_mode = 'owned', recovery_actor_version = '0.4.0',
		       recovery_actor_source_commit = 'abcdef0', seed_version = '0.4.0'
		WHERE id::text = $1`, ownedID); err != nil {
		t.Errorf("owned write after re-up: %v", err)
	}
	refused("the widened CHECK admits a value outside (registry, source, owned)",
		`UPDATE hosts SET install_mode = 'kubernetes' WHERE id::text = $1`, ownedID)
}

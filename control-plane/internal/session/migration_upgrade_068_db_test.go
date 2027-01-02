package session

import (
	"context"
	"testing"

	"github.com/jackc/pgx/v5/pgxpool"

	cpmigrate "github.com/accreleus/quasar/control-plane/internal/migrate"
	"github.com/accreleus/quasar/control-plane/migrations"
)

// TestUpgradeFrom068CrossesTheMissing0128: 0.6.8 ships schema 0125 and 0.6.9 has no
// 0128. A database with rows goes up through the boot path, back down, and up again.
func TestUpgradeFrom068CrossesTheMissing0128(t *testing.T) {
	entries, err := migrations.FS.ReadDir(".")
	must(t, err)
	for _, e := range entries {
		if len(e.Name()) > 4 && e.Name()[:4] == "0128" {
			t.Fatalf("%s: databases at 0129 already exist and would skip it; use a number above the highest", e.Name())
		}
	}

	url := scratchDB(t)
	m := newMigrator(t, url)
	migrateTo(t, m, 125)

	ctx := context.Background()
	pool, err := pgxpool.New(ctx, url)
	must(t, err)
	defer pool.Close()
	var sessionID string
	must(t, pool.QueryRow(ctx, `WITH u AS (INSERT INTO users (email, username, password_hash) VALUES ('m068@t.local','m068','x') RETURNING id),
		a AS (INSERT INTO apps (name) VALUES ('m068') RETURNING id)
		INSERT INTO sessions (user_id, app_id, state, width, height, fps, bitrate_kbps, h264_profile, profile_id, playout0_ms, reserved_encode_slots)
		SELECT u.id, a.id, 'stopped', 1920, 1080, 60, 12000, 'constrained-baseline', '1080p60', 50, 0 FROM u, a RETURNING id::text`).Scan(&sessionID))

	upgraded := func() {
		t.Helper()
		must(t, cpmigrate.Run(migrations.FS, url))
		var version int
		var dirty, held bool
		must(t, pool.QueryRow(ctx, `SELECT version, dirty FROM schema_migrations`).Scan(&version, &dirty))
		if version < 129 || dirty {
			t.Fatalf("schema_migrations = %d dirty=%v, want 129 or later and clean", version, dirty)
		}
		must(t, pool.QueryRow(ctx, `SELECT teardown_held FROM sessions WHERE id = $1::uuid`, sessionID).Scan(&held))
		if held {
			t.Fatal("a session from before the upgrade reads teardown_held")
		}
	}
	upgraded()
	migrateTo(t, m, 125)
	upgraded()
}

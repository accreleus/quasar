package session

import (
	"context"
	"strings"
	"testing"

	"github.com/jackc/pgx/v5/pgxpool"
)

// A launch that is in flight when 0132's down starts commits a session that carries a
// drive. The down must refuse on it; without its table lock the checks read before the
// commit and the columns are dropped under a bound runtime. Scratch database: it migrates down.
func TestMigration0132DownSeesALaunchInFlight(t *testing.T) {
	url := scratchDB(t)
	m := newMigrator(t, url)
	migrateTo(t, m, 132)

	ctx := context.Background()
	pool, err := pgxpool.New(ctx, url)
	if err != nil {
		t.Fatalf("connect scratch: %v", err)
	}
	defer pool.Close()
	s := seed(t, pool, 4)

	launch, err := pool.Begin(ctx)
	must(t, err)
	defer launch.Rollback(ctx) //nolint:errcheck
	_, err = launch.Exec(ctx, `INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state, width, height,
		fps, bitrate_kbps, library_drives, mount_sources)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'assigned', 1280, 720, 60, 6000,
		        '[{"id":"d"}]'::jsonb, '{/mnt/games}')`, s.userID, s.appID, s.hostID, s.gpuID)
	must(t, err)

	down := make(chan error, 1)
	go func() { down <- m.Migrate(131) }()
	untilBlockedOnALock(t, ctx, pool, "the 0132 down")
	must(t, launch.Commit(ctx))

	if err := <-down; err == nil || !strings.Contains(err.Error(), "library drive is still live") {
		t.Fatalf("down beside a launch that carries a drive: err = %v, want the refusal", err)
	}
	var cols int
	must(t, pool.QueryRow(ctx, `SELECT count(*) FROM information_schema.columns
		WHERE table_name = 'sessions' AND column_name IN ('library_drives', 'mount_sources')`).Scan(&cols))
	if cols != 2 {
		t.Errorf("%d of the two session columns left after the refused down, want 2", cols)
	}
}

// Red when the down drops its teardown_held and adopter_stop_pending check: the older control
// plane then forgets a drive a runtime may still have mounted. Scratch database: it migrates down.
func TestMigration0132DownRefusesAnUnprovenEnd(t *testing.T) {
	url := scratchDB(t)
	m := newMigrator(t, url)
	migrateTo(t, m, 132)

	ctx := context.Background()
	pool, err := pgxpool.New(ctx, url)
	if err != nil {
		t.Fatalf("connect scratch: %v", err)
	}
	defer pool.Close()
	s := seed(t, pool, 4)
	var id string
	must(t, pool.QueryRow(ctx, `INSERT INTO sessions (user_id, app_id, host_id, gpu_id, state, width, height,
		fps, bitrate_kbps, library_drives, mount_sources)
		VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'failed', 1280, 720, 60, 6000,
		        '[{"id":"d"}]'::jsonb, '{/mnt/games}') RETURNING id::text`, s.userID, s.appID, s.hostID, s.gpuID).Scan(&id))

	for _, column := range []string{"teardown_held", "adopter_stop_pending"} {
		must(t, exec(t, pool, `UPDATE sessions SET `+column+` = true WHERE id = $1::uuid`, id))
		if err := m.Migrate(131); err == nil || !strings.Contains(err.Error(), "may still run on its host") {
			t.Fatalf("down with %s set: err = %v, want the refusal", column, err)
		}
		// The recovery the down file states.
		_, _ = m.Close()
		m = newMigrator(t, url)
		if err := m.Force(132); err != nil {
			t.Fatalf("force 132 after the refusal: %v", err)
		}
		must(t, exec(t, pool, `UPDATE sessions SET `+column+` = false WHERE id = $1::uuid`, id))
	}
	if err := m.Migrate(131); err != nil {
		t.Fatalf("down once the end is proven: %v", err)
	}
}

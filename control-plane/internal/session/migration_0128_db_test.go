package session

import (
	"context"
	"strings"
	"testing"

	"github.com/jackc/pgx/v5/pgxpool"
)

// A launch that is in flight when 0128's down starts commits a session that carries a
// drive. The down must refuse on it; without its table lock the checks read before the
// commit and the columns are dropped under a bound runtime. Scratch database: it migrates down.
func TestMigration0128DownSeesALaunchInFlight(t *testing.T) {
	url := scratchDB(t)
	m := newMigrator(t, url)
	migrateTo(t, m, 128)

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
	go func() { down <- m.Migrate(127) }()
	untilBlockedOnALock(t, ctx, pool, "the 0128 down")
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

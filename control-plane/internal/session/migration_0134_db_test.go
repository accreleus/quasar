package session

import (
	"context"
	"testing"

	"github.com/jackc/pgx/v5/pgxpool"
)

// 0134 gives an existing drive no alias and holds a drive to 63; its down drops them without a
// refusal. Red when the default, the CHECK or the down is lost. Scratch database: it migrates down.
func TestMigration0134LibraryDriveAliases(t *testing.T) {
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
	must(t, pool.QueryRow(ctx, `INSERT INTO library_drives (name, app_id, host_id, host_path, container_path)
		VALUES ('Games', $1::uuid, $2::uuid, '/mnt/games', '/games') RETURNING id::text`, s.appID, s.hostID).Scan(&id))

	migrateTo(t, m, 134)
	var none bool
	must(t, pool.QueryRow(ctx, `SELECT aliases = '{}' FROM library_drives WHERE id = $1::uuid`, id).Scan(&none))
	if !none {
		t.Error("an existing drive has aliases after the up")
	}
	const fill = `UPDATE library_drives SET aliases = ARRAY(SELECT '/mnt/a' || n FROM generate_series(1, $2::int) n) WHERE id = $1::uuid`
	if err := exec(t, pool, fill, id, 64); err == nil {
		t.Error("64 aliases were stored, want the CHECK to refuse them")
	}
	must(t, exec(t, pool, fill, id, 63))

	if err := m.Migrate(132); err != nil {
		t.Fatalf("down with aliases stored: %v", err)
	}
	var drives, cols int
	must(t, pool.QueryRow(ctx, `SELECT (SELECT count(*) FROM library_drives),
		(SELECT count(*) FROM information_schema.columns WHERE table_name = 'library_drives' AND column_name = 'aliases')`).Scan(&drives, &cols))
	if drives != 1 || cols != 0 {
		t.Errorf("after the down: %d drives and %d aliases columns, want 1 and 0", drives, cols)
	}
}

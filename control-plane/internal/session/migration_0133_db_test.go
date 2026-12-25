package session

import (
	"context"
	"testing"

	"github.com/jackc/pgx/v5/pgxpool"
)

// 0133 adds what an assign sent (#1911). A session from before it has nothing recorded, and the
// down drops both columns.
func TestMigration0133UpAndDown(t *testing.T) {
	url := scratchDB(t)
	m := newMigrator(t, url)
	migrateTo(t, m, 132)
	ctx := context.Background()
	pool, err := pgxpool.New(ctx, url)
	must(t, err)
	defer pool.Close()

	var userID, appID, hostID string
	must(t, pool.QueryRow(ctx, `INSERT INTO users (email, username, password_hash) VALUES ('m@t.local','m','x') RETURNING id::text`).Scan(&userID))
	must(t, pool.QueryRow(ctx, `INSERT INTO apps (name) VALUES ('m') RETURNING id::text`).Scan(&appID))
	must(t, pool.QueryRow(ctx, `INSERT INTO hosts (node_name, status) VALUES ('m','online') RETURNING id::text`).Scan(&hostID))
	sessionID := insertSessionRow(t, pool, userID, appID, &hostID, "running")

	migrateTo(t, m, 133)
	var unrecorded bool
	must(t, pool.QueryRow(ctx, `SELECT compat_tool_names_sent IS NULL AND compat_mapping_revision_sent IS NULL
		FROM sessions WHERE id = $1::uuid`, sessionID).Scan(&unrecorded))
	if !unrecorded {
		t.Error("a session from before 0133 says what its assign sent")
	}

	migrateTo(t, m, 132)
	var cols int
	must(t, pool.QueryRow(ctx, `SELECT count(*) FROM information_schema.columns WHERE table_name = 'sessions'
		AND column_name IN ('compat_tool_names_sent', 'compat_mapping_revision_sent')`).Scan(&cols))
	if cols != 0 {
		t.Errorf("%d columns survived the down", cols)
	}
	migrateTo(t, m, 133)
}

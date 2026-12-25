package session

// migration_0123_db_test.go — session lifecycle columns (#1760). Runs in a scratch
// database: it migrates down.

import (
	"context"
	"testing"

	"github.com/jackc/pgx/v5/pgxpool"
)

func TestMigration0123UpAndDown(t *testing.T) {
	url := scratchDB(t)
	m := newMigrator(t, url)
	migrateTo(t, m, 122)

	ctx := context.Background()
	pool, err := pgxpool.New(ctx, url)
	if err != nil {
		t.Fatalf("connect scratch: %v", err)
	}
	defer pool.Close()

	var userID, appID, hostID string
	must(t, pool.QueryRow(ctx, `INSERT INTO users (email, username, password_hash) VALUES ('m@t.local','m','x') RETURNING id::text`).Scan(&userID))
	must(t, pool.QueryRow(ctx, `INSERT INTO apps (name) VALUES ('m') RETURNING id::text`).Scan(&appID))
	must(t, pool.QueryRow(ctx, `INSERT INTO hosts (node_name, status) VALUES ('m','online') RETURNING id::text`).Scan(&hostID))
	presented := insertSessionRow(t, pool, userID, appID, &hostID, "running")
	booting := insertSessionRow(t, pool, userID, appID, &hostID, "running")
	starting := insertSessionRow(t, pool, userID, appID, &hostID, "starting")
	parked := insertSessionRow(t, pool, userID, appID, &hostID, "running")
	must(t, exec(t, pool, `UPDATE sessions SET state_detail = 'app booting' WHERE id = $1::uuid`, booting))
	must(t, exec(t, pool, `UPDATE sessions SET kind = 'parked' WHERE id = $1::uuid`, parked))

	migrateTo(t, m, 123)

	for id, want := range map[string]*string{presented: strptr("legacy"), booting: strptr("legacy"), starting: nil, parked: nil} {
		var reason *string
		var deadlineSet bool
		var rev int64
		var gen int32
		must(t, pool.QueryRow(ctx, `SELECT reveal_reason, reveal_deadline_at IS NOT NULL, revision, generation FROM sessions WHERE id = $1::uuid`, id).
			Scan(&reason, &deadlineSet, &rev, &gen))
		if deref(reason) != deref(want) || deadlineSet == (id == parked) || rev != 1 || gen != 1 {
			t.Errorf("%s: reveal_reason=%v deadline=%v revision=%d generation=%d", id, deref(reason), deadlineSet, rev, gen)
		}
	}
	// Every row write moves revision, a no-op one included.
	must(t, exec(t, pool, `UPDATE sessions SET revision = revision WHERE id = $1::uuid`, starting))
	must(t, exec(t, pool, `UPDATE sessions SET state_detail = 'x' WHERE id = $1::uuid`, starting))
	var rev int64
	must(t, pool.QueryRow(ctx, `SELECT revision FROM sessions WHERE id = $1::uuid`, starting).Scan(&rev))
	if rev != 3 {
		t.Errorf("revision after two writes = %d, want 3", rev)
	}
	if exec(t, pool, `UPDATE sessions SET end_reason = 'runtime_released' WHERE id = $1::uuid`, starting) == nil {
		t.Error("end_reason outside the enum accepted")
	}

	migrateTo(t, m, 122)
	var n int
	must(t, pool.QueryRow(ctx, `SELECT count(*) FROM information_schema.columns
		WHERE table_name = 'sessions' AND column_name IN ('revision','reveal_reason','agent_lifecycle')`).Scan(&n))
	if n != 0 {
		t.Errorf("down left %d lifecycle columns", n)
	}
	must(t, exec(t, pool, `UPDATE sessions SET state_detail = 'y' WHERE id = $1::uuid`, starting))
}

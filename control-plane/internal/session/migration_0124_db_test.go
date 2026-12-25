package session

import (
	"context"
	"testing"

	"github.com/jackc/pgx/v5/pgxpool"
)

func TestMigration0124UpAndDown(t *testing.T) {
	url := scratchDB(t)
	m := newMigrator(t, url)
	migrateTo(t, m, 123)

	ctx := context.Background()
	pool, err := pgxpool.New(ctx, url)
	if err != nil {
		t.Fatalf("connect scratch: %v", err)
	}
	defer pool.Close()

	var userID, appID, hostID string
	must(t, pool.QueryRow(ctx, `INSERT INTO users (email, username, password_hash) VALUES ('m124@t.local','m124','x') RETURNING id::text`).Scan(&userID))
	must(t, pool.QueryRow(ctx, `INSERT INTO apps (name) VALUES ('m124') RETURNING id::text`).Scan(&appID))
	must(t, pool.QueryRow(ctx, `INSERT INTO hosts (node_name, status) VALUES ('m124','online') RETURNING id::text`).Scan(&hostID))

	// Under 0123, every INSERT gets a default reveal_deadline_at.
	starting := insertSessionRow(t, pool, userID, appID, &hostID, "starting")
	running := insertSessionRow(t, pool, userID, appID, &hostID, "running")
	parked := insertSessionRow(t, pool, userID, appID, &hostID, "assigned")
	must(t, exec(t, pool, `UPDATE sessions SET kind = 'parked' WHERE id = $1::uuid`, parked))

	migrateTo(t, m, 124)

	for id, wantSet := range map[string]bool{starting: false, running: true, parked: false} {
		var set bool
		must(t, pool.QueryRow(ctx, `SELECT reveal_deadline_at IS NOT NULL FROM sessions WHERE id = $1::uuid`, id).Scan(&set))
		if set != wantSet {
			t.Errorf("%s: reveal_deadline_at set=%v, want %v", id, set, wantSet)
		}
	}
	// A new insert after 0124 has NULL reveal_deadline_at.
	fresh := insertSessionRow(t, pool, userID, appID, &hostID, "assigned")
	var freshSet bool
	must(t, pool.QueryRow(ctx, `SELECT reveal_deadline_at IS NOT NULL FROM sessions WHERE id = $1::uuid`, fresh).Scan(&freshSet))
	if freshSet {
		t.Fatal("new insert after 0124 still got default reveal_deadline_at")
	}

	// Down restores the default.
	migrateTo(t, m, 123)
	reverted := insertSessionRow(t, pool, userID, appID, &hostID, "assigned")
	var revertedSet bool
	must(t, pool.QueryRow(ctx, `SELECT reveal_deadline_at IS NOT NULL FROM sessions WHERE id = $1::uuid`, reverted).Scan(&revertedSet))
	if !revertedSet {
		t.Fatal("down did not restore default reveal_deadline_at")
	}
}

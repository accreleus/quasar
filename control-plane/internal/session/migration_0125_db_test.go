package session

import (
	"context"
	"testing"

	"github.com/jackc/pgx/v5/pgxpool"
)

// TestMigration0125DropsPresentationFailsOnly (#1828) verifies that 0125 up
// removes only chain-level presentation_degrading fail rows and leaves decode
// fails and passes untouched, and that down is a clean no-op.
func TestMigration0125DropsPresentationFailsOnly(t *testing.T) {
	url := scratchDB(t)
	m := newMigrator(t, url)
	migrateTo(t, m, 124)

	ctx := context.Background()
	pool, err := pgxpool.New(ctx, url)
	if err != nil {
		t.Fatalf("connect scratch: %v", err)
	}
	defer pool.Close()

	var userID string
	must(t, pool.QueryRow(ctx, `INSERT INTO users (email, username, password_hash) VALUES ('m125@t.local','m125','x') RETURNING id::text`).Scan(&userID))

	must(t, exec(t, pool, `
		INSERT INTO user_device_profile_history (user_id, device_key, profile_id, codec, outcome, failure_reason) VALUES
			($1::uuid, 'dev-1', '1080p60',      '',     'fail', 'presentation_degrading'),
			($1::uuid, 'dev-1', '1080p60-h264', 'h264', 'fail', 'decode_degrading'),
			($1::uuid, 'dev-1', '1080p60-hevc', 'h265', 'fail', 'client_unsupported'),
			($1::uuid, 'dev-2', '1080p60',      '',     'pass', NULL)
	`, userID))

	migrateTo(t, m, 125)

	type rowKey struct {
		deviceKey, profileID, codec, outcome string
	}
	got := map[rowKey]bool{}
	rows, err := pool.Query(ctx, `SELECT device_key, profile_id, codec, outcome FROM user_device_profile_history WHERE user_id = $1::uuid`, userID)
	must(t, err)
	defer rows.Close()
	for rows.Next() {
		var k rowKey
		must(t, rows.Scan(&k.deviceKey, &k.profileID, &k.codec, &k.outcome))
		got[k] = true
	}
	must(t, rows.Err())

	if got[rowKey{"dev-1", "1080p60", "", "fail"}] {
		t.Fatal("presentation_degrading fail row was not deleted by migration 0125")
	}
	for _, want := range []rowKey{
		{"dev-1", "1080p60-h264", "h264", "fail"},
		{"dev-1", "1080p60-hevc", "h265", "fail"},
		{"dev-2", "1080p60", "", "pass"},
	} {
		if !got[want] {
			t.Errorf("migration 0125 deleted row %+v that must stay", want)
		}
	}
	if len(got) != 3 {
		t.Fatalf("remaining rows = %d, want 3 (%v)", len(got), got)
	}

	// Down is a clean no-op and leaves the surviving rows intact.
	migrateTo(t, m, 124)
	var afterDown int
	must(t, pool.QueryRow(ctx, `SELECT count(*) FROM user_device_profile_history WHERE user_id = $1::uuid`, userID).Scan(&afterDown))
	if afterDown != 3 {
		t.Fatalf("rows after 0125 down = %d, want 3", afterDown)
	}
}

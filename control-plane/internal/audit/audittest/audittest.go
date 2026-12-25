// Package audittest is what tests need to prove a write and its audit record are
// one transaction. Test code only.
package audittest

import (
	"context"
	"fmt"
	"testing"

	"github.com/jackc/pgx/v5/pgxpool"
)

// Refuse makes every insert of action into admin_activity fail until lift is
// called or the test ends. One refusal at a time.
func Refuse(t *testing.T, pool *pgxpool.Pool, action string) (lift func()) {
	t.Helper()
	lift = func() {
		t.Helper()
		if _, err := pool.Exec(context.Background(), `ALTER TABLE admin_activity DROP CONSTRAINT IF EXISTS test_refuse_audit`); err != nil {
			t.Errorf("drop the test constraint: %v", err)
		}
	}
	lift()
	// NOT VALID: earlier rows with this action stay.
	if _, err := pool.Exec(context.Background(), fmt.Sprintf(
		`ALTER TABLE admin_activity ADD CONSTRAINT test_refuse_audit CHECK (action <> '%s') NOT VALID`, action)); err != nil {
		t.Fatalf("make the audit insert fail: %v", err)
	}
	t.Cleanup(lift)
	return lift
}

// Count is how many admin_activity rows carry action and targetID.
func Count(t *testing.T, pool *pgxpool.Pool, action, targetID string) int {
	t.Helper()
	var n int
	if err := pool.QueryRow(context.Background(),
		`SELECT count(*) FROM admin_activity WHERE action = $1 AND target_id = $2`, action, targetID).Scan(&n); err != nil {
		t.Fatalf("count audit rows: %v", err)
	}
	return n
}

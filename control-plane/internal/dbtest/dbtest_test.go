package dbtest

import (
	"context"
	"fmt"
	"testing"
)

func TestOpenIsolatesParallelTests(t *testing.T) {
	if testing.Short() {
		t.Skip("short")
	}
	for i := 0; i < 8; i++ {
		i := i
		t.Run(fmt.Sprintf("worker_%d", i), func(t *testing.T) {
			t.Parallel()
			pool, dbURL := OpenURL(t)
			if dbURL == "" {
				t.Fatal("expected non-empty clone URL")
			}
			ctx := context.Background()
			email := fmt.Sprintf("isolated-%d@test.local", i)
			if _, err := pool.Exec(ctx,
				`INSERT INTO users (email, username, password_hash) VALUES ($1, $2, 'x')`,
				email, fmt.Sprintf("iso_%d", i)); err != nil {
				t.Fatalf("insert user: %v", err)
			}
			var n int
			if err := pool.QueryRow(ctx, `SELECT count(*) FROM users`).Scan(&n); err != nil {
				t.Fatalf("count users: %v", err)
			}
			if n != 1 {
				t.Fatalf("expected isolated DB with 1 user, got %d", n)
			}
		})
	}
}

func TestOpenWithInitAndURLForParentLookup(t *testing.T) {
	if testing.Short() {
		t.Skip("short")
	}
	pool := OpenWithInit(t, `INSERT INTO instance_settings (id) VALUES (true) ON CONFLICT (id) DO NOTHING`)
	var count int
	if err := pool.QueryRow(context.Background(), `SELECT count(*) FROM instance_settings`).Scan(&count); err != nil {
		t.Fatalf("query instance_settings: %v", err)
	}
	if count != 1 {
		t.Fatalf("expected OpenWithInit to seed 1 instance_settings row, got %d", count)
	}
	parentURL := URLFor(t)
	if parentURL == "" {
		t.Fatal("expected non-empty URLFor on parent test")
	}
	t.Run("subtest-inherits-url-and-slot", func(t *testing.T) {
		if got := URLFor(t); got != parentURL {
			t.Fatalf("subtest URLFor = %q, want parent %q", got, parentURL)
		}
		// Re-entrant Open inside the same test tree must not deadlock the slot semaphore.
		second := Open(t)
		if err := second.Ping(context.Background()); err != nil {
			t.Fatalf("ping second pool: %v", err)
		}
	})
}

func TestAcquireSlotReentrySameTest(t *testing.T) {
	if testing.Short() {
		t.Skip("short")
	}
	// Open more than maxConcurrentDBs pools in one test to prove same-test slot
	// re-entry never deadlocks.
	for i := 0; i < maxConcurrentDBs+2; i++ {
		p := Open(t)
		if err := p.Ping(context.Background()); err != nil {
			t.Fatalf("ping pool %d: %v", i, err)
		}
	}
}

package auth

import (
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/dbtest"
)

func testDB(t *testing.T) *pgxpool.Pool {
	t.Helper()
	return dbtest.Open(t)
}

// testService builds an auth Service with fast argon2 params for tests.
func testService(t *testing.T, pool *pgxpool.Pool) *Service {
	t.Helper()
	svc, err := NewService(pool, testParams(), time.Hour)
	if err != nil {
		t.Fatalf("new service: %v", err)
	}
	return svc
}

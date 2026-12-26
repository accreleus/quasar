package telemetry

import (
	"context"
	"fmt"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/migrate"
	"github.com/accreleus/quasar/control-plane/migrations"
)

func benchDB(b *testing.B) *pgxpool.Pool {
	b.Helper()
	dbURL := os.Getenv("TEST_DATABASE_URL")
	if dbURL == "" {
		b.Skip("TEST_DATABASE_URL not set; skipping DB benchmark")
	}
	if err := migrate.Run(migrations.FS, dbURL); err != nil {
		b.Fatalf("migrate: %v", err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	pool, err := pgxpool.New(ctx, dbURL)
	if err != nil {
		b.Fatalf("connect: %v", err)
	}
	if _, err := pool.Exec(ctx, `
		DELETE FROM session_trace_clock;
		DELETE FROM session_trace_events;
		DELETE FROM session_metrics;
		DELETE FROM sessions;
	`); err != nil {
		pool.Close()
		b.Fatalf("truncate: %v", err)
	}
	b.Cleanup(pool.Close)
	return pool
}

// BenchmarkLatestPerSession_100x500 measures the admin session-list telemetry
// read across 100 sessions with 500 samples each (400 browser + 100 agent =
// 50,000 JSONB rows, matching the 4:1 browser:agent cadence) and logs
// EXPLAIN (ANALYZE, BUFFERS) for the active query plan.
func BenchmarkLatestPerSession_100x500(b *testing.B) {
	pool := benchDB(b)
	ctx := context.Background()

	var userID, appID string
	if err := pool.QueryRow(ctx, `SELECT id::text FROM users LIMIT 1`).Scan(&userID); err != nil {
		if err := pool.QueryRow(ctx, `
			INSERT INTO users (email, username, password_hash)
			VALUES ($1, $2, 'x') RETURNING id::text`,
			fmt.Sprintf("bench-tel-%d@test.local", time.Now().UnixNano()),
			fmt.Sprintf("bench-tel-%d", time.Now().UnixNano())).Scan(&userID); err != nil {
			b.Fatalf("seed user: %v", err)
		}
	}
	if err := pool.QueryRow(ctx, `SELECT id::text FROM apps LIMIT 1`).Scan(&appID); err != nil {
		if err := pool.QueryRow(ctx, `INSERT INTO apps (name) VALUES ('bench-tel') RETURNING id::text`).Scan(&appID); err != nil {
			b.Fatalf("seed app: %v", err)
		}
	}

	const (
		numSessions   = 100
		browserPerSes = 400
		agentPerSes   = 100
	)
	sids := make([]string, 0, numSessions)
	for i := 0; i < numSessions; i++ {
		var sid string
		if err := pool.QueryRow(ctx, `
			INSERT INTO sessions (user_id, app_id, state, width, height, fps, bitrate_kbps, updated_at)
			VALUES ($1, $2, 'running', 1920, 1080, 60, 12000, now())
			RETURNING id::text`, userID, appID).Scan(&sid); err != nil {
			b.Fatalf("seed session %d: %v", i, err)
		}
		sids = append(sids, sid)
	}

	baseTs := int64(1_700_000_000_000)
	browserPayload := `{"fps":59.9,"rtt_ms":4.2,"jitter_ms":0.8,"packets_lost":0,"present_fps":60.0,"present_interval_sd_ms":0.4}`
	agentPayload := `{"fps":60.0,"bitrate_kbps":11850,"encode_ms":2.3,"encode_ms_p95":3.4,"abr_setpoint_kbps":12000}`

	rows := make([][]any, 0, numSessions*(browserPerSes+agentPerSes))
	for _, sid := range sids {
		for j := 0; j < browserPerSes; j++ {
			rows = append(rows, []any{sid, SourceBrowser, baseTs + int64(j*1000), browserPayload})
		}
		for j := 0; j < agentPerSes; j++ {
			rows = append(rows, []any{sid, SourceAgent, baseTs + int64(j*5000), agentPayload})
		}
	}
	if _, err := pool.CopyFrom(
		ctx,
		pgx.Identifier{"session_metrics"},
		[]string{"session_id", "source", "ts_unix_ms", "metrics"},
		pgx.CopyFromRows(rows),
	); err != nil {
		b.Fatalf("copy metrics: %v", err)
	}
	if _, err := pool.Exec(ctx, `ANALYZE session_metrics`); err != nil {
		b.Fatalf("analyze: %v", err)
	}

	store := Postgres(pool)
	got, err := store.LatestPerSession(ctx, sids)
	if err != nil {
		b.Fatalf("warm LatestPerSession: %v", err)
	}
	if len(got) != numSessions {
		b.Fatalf("got %d sessions, want %d", len(got), numSessions)
	}

	// Capture the live query plan once for before/after comparison.
	planRows, err := pool.Query(ctx, "EXPLAIN (ANALYZE, BUFFERS) "+latestPerSessionExplainSQL(), sids)
	if err == nil {
		var plan strings.Builder
		for planRows.Next() {
			var line string
			if err := planRows.Scan(&line); err == nil {
				plan.WriteString(line)
				plan.WriteByte('\n')
			}
		}
		planRows.Close()
		b.Logf("EXPLAIN (ANALYZE, BUFFERS):\n%s", plan.String())
	}

	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		res, err := store.LatestPerSession(ctx, sids)
		if err != nil {
			b.Fatalf("LatestPerSession: %v", err)
		}
		if len(res) != numSessions {
			b.Fatalf("len=%d", len(res))
		}
	}
}

// latestPerSessionExplainSQL mirrors LatestPerSession's SQL in postgres.go so
// the benchmark logs the exact production query plan.
func latestPerSessionExplainSQL() string {
	return `
		SELECT DISTINCT ON (session_id, source)
		       session_id::text, source, ts_unix_ms, metrics
		FROM session_metrics
		WHERE session_id = ANY($1::uuid[])
		ORDER BY session_id, source, ts_unix_ms DESC
	`
}

package session

import (
	"context"
	"fmt"
	"os"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/migrate"
	"github.com/accreleus/quasar/control-plane/migrations"
)

func benchSessionDB(b *testing.B) *pgxpool.Pool {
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
		DELETE FROM session_metrics; DELETE FROM user_homes;
		DELETE FROM sessions; DELETE FROM gpus; DELETE FROM hosts;
		DELETE FROM apps; DELETE FROM runtime_presets;
		DELETE FROM auth_tokens; DELETE FROM users;
	`); err != nil {
		pool.Close()
		b.Fatalf("truncate: %v", err)
	}
	b.Cleanup(pool.Close)
	return pool
}

// BenchmarkGatherStreamInputs measures the post-placement DB reads performed on
// every session launch (host codecs, GPU codecs, hardware encoder caps, codec
// pixel rates, WebTransport endpoint, device scope, failure history, lower
// chain, GPU driver identity, and encoder certs).
func BenchmarkGatherStreamInputs(b *testing.B) {
	pool := benchSessionDB(b)
	ctx := context.Background()

	var userID, hostID, deviceID string
	if err := pool.QueryRow(ctx, `
		INSERT INTO users (email, username, password_hash)
		VALUES ($1, $2, 'x') RETURNING id::text`,
		fmt.Sprintf("bench-launch-%d@test.local", time.Now().UnixNano()),
		fmt.Sprintf("bench-launch-%d", time.Now().UnixNano())).Scan(&userID); err != nil {
		b.Fatalf("seed user: %v", err)
	}
	if err := pool.QueryRow(ctx, `
		INSERT INTO hosts (node_name, status, capacity_detection, codecs, effective_settings, codec_pixel_rates, transports, wt_port, wt_addresses)
		VALUES ('bench-host', 'online', 'ok',
		        '["h264","h265","av1"]'::jsonb,
		        '{"encoder":"vulkan"}'::jsonb,
		        '{"h264":{"max_pixels_per_sec":248832000},"h265":{"max_pixels_per_sec":248832000},"av1":{"max_pixels_per_sec":248832000}}'::jsonb,
		        '["webrtc","webtransport"]'::jsonb,
		        4443,
		        '["127.0.0.1"]'::jsonb)
		RETURNING id::text`).Scan(&hostID); err != nil {
		b.Fatalf("seed host: %v", err)
	}
	if _, err := pool.Exec(ctx, `
		INSERT INTO gpus (host_id, index, vram_mb_total, encode_slots_total, codecs, driver_identity)
		VALUES ($1::uuid, 0, 24576, 4, '["h264","h265","av1"]'::jsonb, 'nvidia:620.00.00')`,
		hostID); err != nil {
		b.Fatalf("seed gpu: %v", err)
	}
	if err := pool.QueryRow(ctx, `
		INSERT INTO user_devices (user_id, device_key, capabilities, last_seen_at)
		VALUES ($1::uuid, 'bench-fp',
		        '{"codecs":{"h264":true,"hevc":true,"av1":true},"max_height":2160,"refresh_hz":120}'::jsonb, now())
		RETURNING id::text`, userID).Scan(&deviceID); err != nil {
		b.Fatalf("seed device: %v", err)
	}

	store := NewStore(pool)
	chain, err := store.GetLaunchProfile(ctx, "1080p60")
	if err != nil {
		b.Fatalf("load launch profile 1080p60: %v", err)
	}
	// Exercise the WebTransport endpoint branch too.
	chain.Transport = transportOptIn

	gpuIdx := int32(0)
	sess := &Session{
		ID:       "00000000-0000-4000-8000-000000000001",
		UserID:   userID,
		HostID:   &hostID,
		GPUIndex: &gpuIdx,
		DeviceID: &deviceID,
	}
	coord := &Coordinator{store: store, log: testLogger()}

	// Warm once and verify inputs populated.
	in := coord.gatherStreamInputs(ctx, sess, chain, LaunchParams{}, StreamOverride{}, ProbeEnvelope{}, "launch")
	if len(in.HostCodecs) == 0 || len(in.GPUCodecs) == 0 || !in.HostEncoder.Known || in.GPUDriverIdentity == "" {
		b.Fatalf("incomplete stream inputs: %+v", in)
	}

	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		got := coord.gatherStreamInputs(ctx, sess, chain, LaunchParams{}, StreamOverride{}, ProbeEnvelope{}, "launch")
		if len(got.GPUCodecs) == 0 {
			b.Fatal("empty GPUCodecs")
		}
	}
}

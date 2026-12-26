package session

// Multi-codec DB integration tests (spec §5.3). Require a real Postgres
// (TEST_DATABASE_URL, provided by scripts/dev/dev.sh go-test-db) and reuse the
// probe-consumer harness (seed1080pApp / newFakeDispatcher / testLogger). They
// verify, end-to-end against the 0031/0036 migrations:
//   - sessions.codec defaults to 'h264' and round-trips through the store
//   - a HEVC-enabled profile + capable host + capable device resolves to h265,
//     persists, and is carried on the session_assign wire spec
//   - the host-encoder and device-decode clamps each degrade to the h264 floor
//   - a rung's `codec` column round-trips through the admin store path
//   - Store.HostCodecs reads the wire codec set with an h264-only default

import (
	"context"
	"errors"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/profile"
	"github.com/accreleus/quasar/control-plane/internal/wtendpoint"
	"github.com/jackc/pgx/v5/pgxpool"
)

// enableChainCodecs rebuilds a launch profile's rung chain in the given codec
// order, cloning the geometry of the chain's existing h264 rung so only the
// CODEC varies.
//
// UI-P4 replaced the stream_profiles.codecs status enum with this: a codec is
// offered because a RUNG using it exists in the chain, and withdrawn by removing
// that rung. The old `enableProfileCodecs` (flip codecs[].status to launchable)
// is exactly the rollout switch the amendment retired.
func enableChainCodecs(t *testing.T, pool *pgxpool.Pool, launchProfileID string, codecs ...string) {
	t.Helper()
	ctx := context.Background()
	if _, err := pool.Exec(ctx,
		`DELETE FROM launch_profile_rungs WHERE launch_profile_id = $1`, launchProfileID); err != nil {
		t.Fatalf("clear chain: %v", err)
	}
	for i, c := range codecs {
		rungID := launchProfileID + "-" + c
		if _, err := pool.Exec(ctx, `
			INSERT INTO stream_profiles (
			    id, display_name, width, height, fps, h264_profile,
			    nominal_bitrate_kbps, min_offer_bandwidth_kbps, recommended_offer_bandwidth_kbps,
			    headroom_factor, abr_floor_kbps, max_startup_rtt_ms, min_decode_height,
			    high_refresh_display, hardware_encoder_required, browser_client, playout0_ms,
			    visibility, sort_order, codec)
			SELECT $2, $3 || ' ' || p.display_name, p.width, p.height, p.fps, p.h264_profile,
			       p.nominal_bitrate_kbps, p.min_offer_bandwidth_kbps, p.recommended_offer_bandwidth_kbps,
			       p.headroom_factor, p.abr_floor_kbps, p.max_startup_rtt_ms, p.min_decode_height,
			       p.high_refresh_display, p.hardware_encoder_required, p.browser_client, p.playout0_ms,
			       'internal', p.sort_order, $3
			FROM stream_profiles p WHERE p.id = $1 || '-h264'
			ON CONFLICT (id) DO UPDATE SET codec = EXCLUDED.codec
		`, launchProfileID, rungID, c); err != nil {
			t.Fatalf("seed %s rung: %v", c, err)
		}
		if _, err := pool.Exec(ctx, `
			INSERT INTO launch_profile_rungs (launch_profile_id, stream_profile_id, position)
			VALUES ($1, $2, $3)
		`, launchProfileID, rungID, i+1); err != nil {
			t.Fatalf("attach %s rung: %v", c, err)
		}
	}
}

// setHostCodecs sets the wire codec set a host advertises (hosts.codecs JSONB).
func setHostCodecs(t *testing.T, pool *pgxpool.Pool, hostID, codecsJSON string) {
	t.Helper()
	if _, err := pool.Exec(context.Background(),
		`UPDATE hosts SET codecs = $2::jsonb WHERE id::text = $1`, hostID, codecsJSON); err != nil {
		t.Fatalf("set host codecs: %v", err)
	}
}

// upsertCodecProbe inserts a fresh probe advertising the given decode codecs.
func upsertCodecProbe(t *testing.T, pool *pgxpool.Pool, userID string, hevc, av1 bool) {
	t.Helper()
	upsertProbeCodecs(t, pool, userID, `{"h264":true,"hevc":`+boolJSON(hevc)+`,"av1":`+boolJSON(av1)+`}`)
}

// upsertProbeCodecs inserts a fresh probe whose capabilities.codecs is codecsJSON.
func upsertProbeCodecs(t *testing.T, pool *pgxpool.Pool, userID, codecsJSON string) {
	t.Helper()
	caps := `{"bandwidth_kbps":50000,"rtt_ms":5,"max_decode_height":2160,"measured_at":"` +
		time.Now().UTC().Format(time.RFC3339) + `","codecs":` + codecsJSON + `}`
	if _, err := pool.Exec(context.Background(), `
		INSERT INTO user_devices (user_id, device_key, capabilities)
		VALUES ($1::uuid, 'codec-device', $2::jsonb)
		ON CONFLICT (user_id, device_key) DO UPDATE
		    SET capabilities = EXCLUDED.capabilities, last_seen_at = now()
	`, userID, caps); err != nil {
		t.Fatalf("upsert codec probe: %v", err)
	}
}

func boolJSON(b bool) string {
	if b {
		return "true"
	}
	return "false"
}

// TestSessionCodecDefaultsToH264: a plain launch defaults sessions.codec to
// 'h264', round-trips through a fresh read, and omits codec on the wire.
func TestSessionCodecDefaultsToH264(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	userID, appID, _ := seed1080pApp(t, pool)
	store := NewStore(pool)
	disp := newFakeDispatcher(true)
	coord := newTestCoordinator(t, store, disp, testLogger())
	ctx := context.Background()

	res, err := coord.LaunchByProfile(ctx, userID, LaunchParams{AppID: appID, ProfileID: "1080p60"})
	if err != nil {
		t.Fatalf("launch: %v", err)
	}
	if res.Session.Codec != "h264" {
		t.Errorf("session codec: got %q, want h264 (default)", res.Session.Codec)
	}
	got, err := store.Get(ctx, res.Session.ID)
	if err != nil {
		t.Fatalf("get: %v", err)
	}
	if got.Codec != "h264" {
		t.Errorf("persisted codec: got %q, want h264", got.Codec)
	}

	waitFor(t, func() bool { return len(disp.types()) >= 1 })
	assign := disp.lastAssignCmd()
	if assign == nil {
		t.Fatal("no session_assign dispatched")
	}
	// The default h264 is omitted on the wire (byte-identical to pre-multi-codec).
	if assign.Stream.Codec != "" {
		t.Errorf("assign stream codec: got %q, want \"\" (h264 omitted)", assign.Stream.Codec)
	}
}

// TestSessionCodecResolvesHEVC: HEVC-enabled profile + h265-capable host +
// hevc-capable device ⇒ h265 resolved, persisted, and sent on the wire.
func TestSessionCodecResolvesHEVC(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	userID, appID, hostID := seed1080pApp(t, pool)
	store := NewStore(pool)
	disp := newFakeDispatcher(true)
	coord := newTestCoordinator(t, store, disp, testLogger())
	ctx := context.Background()

	// hevc preferred over h264 in this profile; host encodes h265; device decodes it.
	enableChainCodecs(t, pool, "1080p60", "hevc", "h264")
	setHostCodecs(t, pool, hostID, `["h264","h265"]`)
	upsertCodecProbe(t, pool, userID, true, false)

	// Admin bypasses eligibility (no bandwidth gate); codec resolution still runs.
	res, err := coord.LaunchByProfile(ctx, userID, LaunchParams{AppID: appID, ProfileID: "1080p60", IsAdmin: true})
	if err != nil {
		t.Fatalf("launch: %v", err)
	}
	if res.Session.Codec != "h265" {
		t.Fatalf("session codec: got %q, want h265", res.Session.Codec)
	}
	got, err := store.Get(ctx, res.Session.ID)
	if err != nil {
		t.Fatalf("get: %v", err)
	}
	if got.Codec != "h265" {
		t.Errorf("persisted codec: got %q, want h265", got.Codec)
	}
	waitFor(t, func() bool { return len(disp.types()) >= 1 })
	if assign := disp.lastAssignCmd(); assign == nil || assign.Stream.Codec != "h265" {
		t.Errorf("assign stream codec: got %v, want h265", assign)
	}
}

// TestSessionCodecHostClamp: profile+device want HEVC but the host cannot encode
// h265 (no codecs reported ⇒ h264-only) ⇒ resolves to the h264 floor.
func TestSessionCodecHostClamp(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	userID, appID, _ := seed1080pApp(t, pool)
	coord := newTestCoordinator(t, NewStore(pool), newFakeDispatcher(true), testLogger())
	ctx := context.Background()

	enableChainCodecs(t, pool, "1080p60", "hevc", "h264")
	// hosts.codecs left NULL ⇒ h264-only.
	upsertCodecProbe(t, pool, userID, true, true)

	res, err := coord.LaunchByProfile(ctx, userID, LaunchParams{AppID: appID, ProfileID: "1080p60", IsAdmin: true})
	if err != nil {
		t.Fatalf("launch: %v", err)
	}
	if res.Session.Codec != "h264" {
		t.Errorf("session codec: got %q, want h264 (host clamp)", res.Session.Codec)
	}
}

// TestSessionCodecDeviceClamp: profile+host support HEVC but the device probe
// does not advertise hevc decode ⇒ resolves to the h264 floor (black-stream guard).
func TestSessionCodecDeviceClamp(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	userID, appID, hostID := seed1080pApp(t, pool)
	coord := newTestCoordinator(t, NewStore(pool), newFakeDispatcher(true), testLogger())
	ctx := context.Background()

	enableChainCodecs(t, pool, "1080p60", "hevc", "h264")
	setHostCodecs(t, pool, hostID, `["h264","h265"]`)
	upsertCodecProbe(t, pool, userID, false, false) // device cannot decode hevc

	res, err := coord.LaunchByProfile(ctx, userID, LaunchParams{AppID: appID, ProfileID: "1080p60", IsAdmin: true})
	if err != nil {
		t.Fatalf("launch: %v", err)
	}
	if res.Session.Codec != "h264" {
		t.Errorf("session codec: got %q, want h264 (device clamp)", res.Session.Codec)
	}
}

// TestSessionCodecH264RefusedMovesToAV1 (#605): a fresh h264:false probe on a
// chain that lists h264 first launches the av1 rung the device decodes.
func TestSessionCodecH264RefusedMovesToAV1(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	userID, appID, hostID := seed1080pApp(t, pool)
	coord := newTestCoordinator(t, NewStore(pool), newFakeDispatcher(true), testLogger())

	enableChainCodecs(t, pool, "1080p60", "h264", "av1")
	setHostCodecs(t, pool, hostID, `["h264","av1"]`)
	upsertProbeCodecs(t, pool, userID, `{"h264":false,"hevc":false,"av1":true}`)

	res, err := coord.LaunchByProfile(context.Background(), userID, LaunchParams{AppID: appID, ProfileID: "1080p60", IsAdmin: true})
	if err != nil {
		t.Fatalf("launch: %v", err)
	}
	if res.Session.Codec != "av1" {
		t.Errorf("session codec: got %q, want av1 (h264 refused by the probe)", res.Session.Codec)
	}
}

// TestSessionCodecHistoryClamp (0032): a recorded h265 decode failure for this
// (user, device, profile) makes the launch resolver skip h265 — the session
// degrades to the h264 floor even though profile, host, and probe all say HEVC.
// An explicit override still forces h265 (the re-test path).
func TestSessionCodecHistoryClamp(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	userID, appID, hostID := seed1080pApp(t, pool)
	store := NewStore(pool)
	coord := newTestCoordinator(t, store, newFakeDispatcher(true), testLogger())
	ctx := context.Background()

	enableChainCodecs(t, pool, "1080p60", "hevc", "h264")
	setHostCodecs(t, pool, hostID, `["h264","h265"]`)
	upsertCodecProbe(t, pool, userID, true, false)
	// 'codec-device' is the only device, so an unbound launch resolves to it.
	// Recorded at launch-profile grain — the LEGACY row shape. RungFailures folds
	// it in as "ban every hevc rung of this chain", which is exactly its old
	// meaning, so a pre-UI-P4 history row keeps working with no data migration.
	if err := store.RecordProfileOutcome(ctx, userID, "codec-device", "1080p60", "h265", outcomeFail, strptr("client_unsupported")); err != nil {
		t.Fatalf("record h265 fail: %v", err)
	}

	res, err := coord.LaunchByProfile(ctx, userID, LaunchParams{AppID: appID, ProfileID: "1080p60", IsAdmin: true})
	if err != nil {
		t.Fatalf("launch: %v", err)
	}
	if res.Session.Codec != "h264" {
		t.Errorf("session codec: got %q, want h264 (decode-failure history clamp)", res.Session.Codec)
	}

	// Free the per-user quota + reservation before the second launch.
	if _, err := pool.Exec(ctx, `UPDATE sessions SET state = 'stopped' WHERE id::text = $1`, res.Session.ID); err != nil {
		t.Fatalf("stop first session: %v", err)
	}

	// Override bypasses the history clamp: forced h265 launches (re-test path).
	h265 := "h265"
	res, err = coord.LaunchByProfile(ctx, userID, LaunchParams{
		AppID: appID, ProfileID: "1080p60", IsAdmin: true,
		Override: StreamOverride{Codec: &h265},
	})
	if err != nil {
		t.Fatalf("override launch: %v", err)
	}
	if res.Session.Codec != "h265" {
		t.Errorf("override session codec: got %q, want h265 (override bypasses history)", res.Session.Codec)
	}
}

// TestSessionCodecOverride: an admin stream.codec override forces the codec even
// against the ship-dark default profile/host.
func TestSessionCodecOverride(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	userID, appID, hostID := seed1080pApp(t, pool)
	coord := newTestCoordinator(t, NewStore(pool), newFakeDispatcher(true), testLogger())
	ctx := context.Background()
	setHostCodecs(t, pool, hostID, `["h264","h265","av1"]`)
	// Clamp 0 selects the first RUNG with the requested codec, so the chain must
	// contain one — an override is a choice among the chain's rungs, not a way to
	// conjure a codec the launch profile does not offer.
	enableChainCodecs(t, pool, "1080p60", "av1", "h264")

	av1 := "av1"
	res, err := coord.LaunchByProfile(ctx, userID, LaunchParams{
		AppID: appID, ProfileID: "1080p60", IsAdmin: true,
		Override: StreamOverride{Codec: &av1},
	})
	if err != nil {
		t.Fatalf("launch: %v", err)
	}
	if res.Session.Codec != "av1" {
		t.Errorf("session codec: got %q, want av1 (override)", res.Session.Codec)
	}
}

// TestSessionCodecOverrideHostUnsupported: an override for a codec no GPU can
// encode is refused at placement (#304), no_host_available naming the codec,
// rather than reserved and then failed with the old 409.
func TestSessionCodecOverrideHostUnsupported(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	userID, appID, hostID := seed1080pApp(t, pool)
	coord := newTestCoordinator(t, NewStore(pool), newFakeDispatcher(true), testLogger())
	ctx := context.Background()
	setHostCodecs(t, pool, hostID, `["h264"]`) // host is h264-only
	enableChainCodecs(t, pool, "1080p60", "av1", "h264")

	av1 := "av1"
	_, err := coord.LaunchByProfile(ctx, userID, LaunchParams{
		AppID: appID, ProfileID: "1080p60", IsAdmin: true,
		Override: StreamOverride{Codec: &av1},
	})
	if !errors.Is(err, ErrNoHostAvailable) || constrainedCodec(err) != "av1" {
		t.Fatalf("override av1 on h264-only host: got err=%v, want ErrNoHostAvailable naming av1", err)
	}
	var n int
	if err := pool.QueryRow(ctx, `SELECT COUNT(*) FROM sessions`).Scan(&n); err != nil || n != 0 {
		t.Fatalf("a refused launch persisted %d session row(s) (err %v)", n, err)
	}
}

// TestRungCodecRoundTrip — UI-P4: `codec` is the authoritative single codec on a
// rung, and the admin write path round-trips it.
//
// It also asserts the deliberate omission that protects a code-level revert: the
// admin UPDATE does NOT touch the legacy `codecs` column. Migration 0036 is the
// EXPAND half, so the legacy rows and that column are exactly what a
// rolled-back binary reads — materialising a merged default over a NULL would
// silently change what it sees.
func TestRungCodecRoundTrip(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	seed1080pApp(t, pool)
	store := NewStore(pool)
	ctx := context.Background()

	p, err := store.GetStreamProfile(ctx, "1080p60-h264")
	if err != nil {
		t.Fatalf("get rung: %v", err)
	}
	if p.Codec != profile.CodecH264 {
		t.Fatalf("rung codec = %q, want h264", p.Codec)
	}

	p.Codec = profile.CodecAV1
	if _, err := store.UpdateStreamProfile(ctx, p); err != nil {
		t.Fatalf("update rung: %v", err)
	}
	got, err := store.GetStreamProfile(ctx, "1080p60-h264")
	if err != nil {
		t.Fatalf("re-get rung: %v", err)
	}
	if got.Codec != profile.CodecAV1 {
		t.Errorf("rung codec after edit = %q, want av1", got.Codec)
	}

	// The legacy `codecs` column on the LEGACY row is untouched by any rung edit.
	var legacyCodecs *string
	if err := pool.QueryRow(ctx, `SELECT codecs::text FROM stream_profiles WHERE id = '1080p60'`).Scan(&legacyCodecs); err != nil {
		t.Fatalf("read legacy codecs: %v", err)
	}
	if legacyCodecs != nil {
		t.Errorf("legacy stream_profiles.codecs = %q, want NULL (0036 keeps it untouched so a code-level revert still finds its data)", *legacyCodecs)
	}
}

// TestLegacyCodecsColumnStillMergesToTheInCodeDefault — the legacy rows and the
// `codecs` column survive migration 0036 by design (expand/contract). Nothing on
// the launch path reads them, but a rolled-back binary does, so the merge must
// still behave.
func TestLegacyCodecsColumnStillMergesToTheInCodeDefault(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	seed1080pApp(t, pool)
	store := NewStore(pool)
	ctx := context.Background()

	p, err := store.GetStreamProfile(ctx, "1080p60")
	if err != nil {
		t.Fatalf("get legacy row: %v", err)
	}
	assertCodecs(t, p.Codecs, "legacy NULL", "h264:launchable", "hevc:future", "av1:future")
	if p.Codec != "" {
		t.Errorf("legacy row codec = %q, want empty (only rungs carry a codec)", p.Codec)
	}
}

// TestHostCodecsDefault: a host with NULL codecs reads back as h264-only.
func TestHostCodecsDefault(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	_, _, hostID := seed1080pApp(t, pool)
	store := NewStore(pool)
	ctx := context.Background()

	caps, err := store.HostStreamCapabilities(ctx, hostID, nil)
	if err != nil {
		t.Fatalf("host stream capabilities: %v", err)
	}
	if len(caps.HostCodecs) != 1 || caps.HostCodecs[0] != "h264" {
		t.Errorf("host codecs (NULL): got %v, want [h264]", caps.HostCodecs)
	}

	setHostCodecs(t, pool, hostID, `["h264","h265","av1"]`)
	caps, err = store.HostStreamCapabilities(ctx, hostID, nil)
	if err != nil {
		t.Fatalf("host stream capabilities: %v", err)
	}
	if len(caps.HostCodecs) != 3 || caps.HostCodecs[0] != "h264" || caps.HostCodecs[1] != "h265" || caps.HostCodecs[2] != "av1" {
		t.Errorf("host codecs: got %v, want [h264 h265 av1]", caps.HostCodecs)
	}
}

// TestHostCodecPixelRates (#506) is the readback half of the throughput hint: the
// stored object projects down to codec→Mpix/s, and every "we do not know" shape
// comes back nil — which is what makes clamp 6 fail open.
func TestHostCodecPixelRates(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	_, _, hostID := seed1080pApp(t, pool)
	store := NewStore(pool)
	ctx := context.Background()

	// NULL column (pre-amendment agent) ⇒ nil ⇒ no clamp.
	caps, err := store.HostStreamCapabilities(ctx, hostID, nil)
	if err != nil {
		t.Fatalf("host stream capabilities: %v", err)
	}
	if caps.HostEncoder.PixelRates != nil {
		t.Errorf("NULL codec_pixel_rates: got %v, want nil (unknown, not zero)", caps.HostEncoder.PixelRates)
	}

	set := func(js string) {
		t.Helper()
		if _, err := pool.Exec(ctx, `UPDATE hosts SET codec_pixel_rates=$2::jsonb WHERE id=$1`, hostID, js); err != nil {
			t.Fatalf("set codec_pixel_rates: %v", err)
		}
	}

	set(`{"h265":{"max_pixel_rate_mpix_s":395},"h264":{"max_pixel_rate_mpix_s":1400}}`)
	caps, err = store.HostStreamCapabilities(ctx, hostID, nil)
	if err != nil {
		t.Fatalf("host stream capabilities: %v", err)
	}
	if caps.HostEncoder.PixelRates["h265"] != 395 || caps.HostEncoder.PixelRates["h264"] != 1400 {
		t.Errorf("codec pixel rates: got %v, want h265=395 h264=1400", caps.HostEncoder.PixelRates)
	}

	// Per-ENTRY tolerance: one unusable codec must not cost the others. A newer
	// agent reporting a codec this control plane cannot read is the case that
	// matters, and discarding the whole map there would be the wrong trade.
	set(`{"h265":{"max_pixel_rate_mpix_s":395},"av1":{"max_pixel_rate_mpix_s":0}}`)
	caps, err = store.HostStreamCapabilities(ctx, hostID, nil)
	if err != nil {
		t.Fatalf("host stream capabilities: %v", err)
	}
	if caps.HostEncoder.PixelRates["h265"] != 395 {
		t.Errorf("h265 rate lost to a sibling's bad entry: %v", caps.HostEncoder.PixelRates)
	}
	if _, ok := caps.HostEncoder.PixelRates["av1"]; ok {
		t.Errorf("a zero rate was kept (%v) — zero means 'cannot vouch', not 'zero pixels/s'", caps.HostEncoder.PixelRates)
	}

	// An explicit {} is a real report meaning "no hints"; it must read as unknown,
	// not as an empty-but-present map a caller might treat as authoritative.
	set(`{}`)
	caps, err = store.HostStreamCapabilities(ctx, hostID, nil)
	if err != nil {
		t.Fatalf("host stream capabilities: %v", err)
	}
	if caps.HostEncoder.PixelRates != nil {
		t.Errorf("empty codec_pixel_rates: got %v, want nil", caps.HostEncoder.PixelRates)
	}
}

func assertCodecs(t *testing.T, got []profile.CodecPref, label string, want ...string) {
	t.Helper()
	if len(got) != len(want) {
		t.Fatalf("%s codecs: got %v, want %v", label, got, want)
	}
	for i, w := range want {
		g := string(got[i].Codec) + ":" + string(got[i].Status)
		if g != w {
			t.Errorf("%s codecs[%d]: got %q, want %q", label, i, g, w)
		}
	}
}

// TestHostStreamCapabilities proves that the coalesced single-query
// HostStreamCapabilities matches GPUCodecs, wtendpoint.Load, and the documented
// degradation rules across populated, partial, empty-GPU-codec, empty-host-codec,
// malformed/JSON-null, missing-GPU, nil-GPU, missing-host, invalid-UUID,
// query-error, and capEligible()==false cases.
func TestHostStreamCapabilities(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	store := NewStore(pool)
	ctx := context.Background()

	var hostID string
	if err := pool.QueryRow(ctx, `
		INSERT INTO hosts (node_name, status, capacity_detection, codecs, effective_settings, codec_pixel_rates,
		                   transports, wt_port, wt_addresses, wt_certificates, wt_public_url, wt_public_certificate)
		VALUES ('caps-host', 'online', 'ok',
		        '["h264","h265","av1"]'::jsonb,
		        '{"encoder":"nvenc"}'::jsonb,
		        '{"h265":{"max_pixel_rate_mpix_s":395},"h264":{"max_pixel_rate_mpix_s":1400}}'::jsonb,
		        '["webrtc","webtransport"]'::jsonb,
		        4443,
		        '["192.0.2.10"]'::jsonb,
		        '[{"sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","not_before":"2020-01-01T00:00:00Z","not_after":"2099-01-01T00:00:00Z"}]'::jsonb,
		        'https://wt.example.test:4443',
		        'agent')
		RETURNING id::text`).Scan(&hostID); err != nil {
		t.Fatalf("seed host: %v", err)
	}
	// GPU 0: own codecs + driver identity.
	if _, err := pool.Exec(ctx, `
		INSERT INTO gpus (host_id, index, vram_mb_total, encode_slots_total, codecs, driver_identity)
		VALUES ($1::uuid, 0, 24576, 4, '["h264","av1"]'::jsonb, 'nvidia:620.00.00')`, hostID); err != nil {
		t.Fatalf("seed gpu 0: %v", err)
	}
	// GPU 1: NULL codecs (must inherit host codecs), NULL driver identity.
	if _, err := pool.Exec(ctx, `
		INSERT INTO gpus (host_id, index, vram_mb_total, encode_slots_total, codecs, driver_identity)
		VALUES ($1::uuid, 1, 16384, 2, NULL, NULL)`, hostID); err != nil {
		t.Fatalf("seed gpu 1: %v", err)
	}
	// GPU 2: explicit empty [] codecs (must NOT fall back to h264 or host).
	if _, err := pool.Exec(ctx, `
		INSERT INTO gpus (host_id, index, vram_mb_total, encode_slots_total, codecs, driver_identity)
		VALUES ($1::uuid, 2, 8192, 1, '[]'::jsonb, 'mesa:25.1')`, hostID); err != nil {
		t.Fatalf("seed gpu 2: %v", err)
	}

	var emptyHostID string
	if err := pool.QueryRow(ctx, `
		INSERT INTO hosts (node_name, status, capacity_detection)
		VALUES ('caps-empty-host', 'offline', 'ok')
		RETURNING id::text`).Scan(&emptyHostID); err != nil {
		t.Fatalf("seed empty host: %v", err)
	}

	// Host with explicit empty [] codecs and a GPU with NULL codecs:
	// HostCodecs degrades to ["h264"], while GPUCodecs inherits [] via gpuCodecSetSQL.
	var emptyCodecsHostID string
	if err := pool.QueryRow(ctx, `
		INSERT INTO hosts (node_name, status, capacity_detection, codecs, effective_settings)
		VALUES ('caps-empty-codecs-host', 'online', 'ok', '[]'::jsonb, '{"encoder":"openh264"}'::jsonb)
		RETURNING id::text`).Scan(&emptyCodecsHostID); err != nil {
		t.Fatalf("seed empty-codecs host: %v", err)
	}
	if _, err := pool.Exec(ctx, `
		INSERT INTO gpus (host_id, index, vram_mb_total, encode_slots_total, codecs)
		VALUES ($1::uuid, 0, 8192, 1, NULL)`, emptyCodecsHostID); err != nil {
		t.Fatalf("seed empty-codecs gpu 0: %v", err)
	}

	// Host with JSON null / wrong-shaped JSONB columns: every field must degrade
	// cleanly without returning an error.
	var malformedHostID string
	if err := pool.QueryRow(ctx, `
		INSERT INTO hosts (node_name, status, capacity_detection, codecs, effective_settings, codec_pixel_rates, transports)
		VALUES ('caps-malformed-host', 'online', 'ok', 'null'::jsonb, 'null'::jsonb, '"not-an-object"'::jsonb, '"bad"'::jsonb)
		RETURNING id::text`).Scan(&malformedHostID); err != nil {
		t.Fatalf("seed malformed host: %v", err)
	}

	i32 := func(v int32) *int32 { return &v }
	missingHost := "00000000-0000-4000-8000-000000000999"

	cases := []struct {
		name       string
		hostID     string
		gpuIdx     *int32
		wantHC     []string
		wantEnc    hostEncoderCaps
		wantDriver string
		wantFound  bool
	}{
		{
			name:   "populated-gpu0",
			hostID: hostID,
			gpuIdx: i32(0),
			wantHC: []string{"h264", "h265", "av1"},
			wantEnc: hostEncoderCaps{
				Known: true, HardwareEncoder: true, Name: "nvenc",
				PixelRates: map[string]float64{"h265": 395, "h264": 1400},
			},
			wantDriver: "nvidia:620.00.00",
			wantFound:  true,
		},
		{
			name:   "null-gpu-codecs-gpu1",
			hostID: hostID,
			gpuIdx: i32(1),
			wantHC: []string{"h264", "h265", "av1"},
			wantEnc: hostEncoderCaps{
				Known: true, HardwareEncoder: true, Name: "nvenc",
				PixelRates: map[string]float64{"h265": 395, "h264": 1400},
			},
			wantDriver: "",
			wantFound:  true,
		},
		{
			name:   "empty-gpu-codecs-gpu2",
			hostID: hostID,
			gpuIdx: i32(2),
			wantHC: []string{"h264", "h265", "av1"},
			wantEnc: hostEncoderCaps{
				Known: true, HardwareEncoder: true, Name: "nvenc",
				PixelRates: map[string]float64{"h265": 395, "h264": 1400},
			},
			wantDriver: "mesa:25.1",
			wantFound:  true,
		},
		{
			name:   "missing-gpu9",
			hostID: hostID,
			gpuIdx: i32(9),
			wantHC: []string{"h264", "h265", "av1"},
			wantEnc: hostEncoderCaps{
				Known: true, HardwareEncoder: true, Name: "nvenc",
				PixelRates: map[string]float64{"h265": 395, "h264": 1400},
			},
			wantFound: true,
		},
		{
			name:   "nil-gpu-index",
			hostID: hostID,
			gpuIdx: nil,
			wantHC: []string{"h264", "h265", "av1"},
			wantEnc: hostEncoderCaps{
				Known: true, HardwareEncoder: true, Name: "nvenc",
				PixelRates: map[string]float64{"h265": 395, "h264": 1400},
			},
			wantFound: true,
		},
		{
			name:      "empty-host-nil-gpu",
			hostID:    emptyHostID,
			gpuIdx:    nil,
			wantHC:    []string{"h264"},
			wantFound: true,
		},
		{
			name:      "empty-host-codecs-null-gpu-codecs",
			hostID:    emptyCodecsHostID,
			gpuIdx:    i32(0),
			wantHC:    []string{"h264"},
			wantEnc:   hostEncoderCaps{Known: true, HardwareEncoder: false, Name: "openh264"},
			wantFound: true,
		},
		{
			name:      "malformed-json-columns",
			hostID:    malformedHostID,
			gpuIdx:    nil,
			wantHC:    []string{"h264"},
			wantFound: true,
		},
		{
			name:      "missing-host",
			hostID:    missingHost,
			gpuIdx:    i32(0),
			wantHC:    []string{"h264"},
			wantFound: false,
		},
		{
			name:      "invalid-uuid",
			hostID:    "not-a-uuid",
			gpuIdx:    i32(0),
			wantHC:    []string{"h264"},
			wantFound: false,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, err := store.HostStreamCapabilities(ctx, tc.hostID, tc.gpuIdx)
			if err != nil {
				t.Fatalf("HostStreamCapabilities: %v", err)
			}
			wantGC := []string{wireCodecH264}
			if tc.gpuIdx != nil {
				wantGC, err = store.GPUCodecs(ctx, tc.hostID, *tc.gpuIdx)
				if err != nil {
					t.Fatalf("GPUCodecs: %v", err)
				}
			}
			var wantWT wtendpoint.Host
			if tc.wantFound {
				h, err := wtendpoint.Load(ctx, pool, tc.hostID)
				if err != nil {
					t.Fatalf("wtendpoint.Load: %v", err)
				}
				wantWT = h
			}

			if strings.Join(got.HostCodecs, ",") != strings.Join(tc.wantHC, ",") {
				t.Errorf("HostCodecs: got %v want %v", got.HostCodecs, tc.wantHC)
			}
			if strings.Join(got.GPUCodecs, ",") != strings.Join(wantGC, ",") || (got.GPUCodecs == nil) != (wantGC == nil) {
				t.Errorf("GPUCodecs: got %#v want %#v", got.GPUCodecs, wantGC)
			}
			if got.HostEncoder.Known != tc.wantEnc.Known ||
				got.HostEncoder.HardwareEncoder != tc.wantEnc.HardwareEncoder ||
				got.HostEncoder.Name != tc.wantEnc.Name ||
				!reflect.DeepEqual(got.HostEncoder.PixelRates, tc.wantEnc.PixelRates) {
				t.Errorf("HostEncoder: got %+v want %+v", got.HostEncoder, tc.wantEnc)
			}
			if got.GPUDriverIdentity != tc.wantDriver {
				t.Errorf("GPUDriverIdentity: got %q want %q", got.GPUDriverIdentity, tc.wantDriver)
			}
			if got.HostFound != tc.wantFound {
				t.Errorf("HostFound: got %v want %v", got.HostFound, tc.wantFound)
			}
			if tc.wantFound {
				now := time.Now()
				gotRes := wtendpoint.Resolve(got.WTHost, now)
				wantRes := wtendpoint.Resolve(wantWT, now)
				if gotRes.Reason != wantRes.Reason || !reflect.DeepEqual(gotRes.Endpoint, wantRes.Endpoint) {
					t.Errorf("WTHost resolve: got %+v want %+v", gotRes, wantRes)
				}
			}
		})
	}

	// gatherStreamInputs degradation on DB error (canceled context) and when
	// capEligible() is false (override present ⇒ GPUDriverIdentity stays empty).
	coord := &Coordinator{store: store, log: testLogger()}
	chain, err := store.GetLaunchProfile(ctx, "1080p60")
	if err != nil {
		t.Fatalf("load launch profile: %v", err)
	}
	chain.Transport = transportOptIn

	t.Run("gatherStreamInputs-db-error-degrades", func(t *testing.T) {
		canceledCtx, cancel := context.WithCancel(ctx)
		cancel()
		sess := &Session{ID: "00000000-0000-4000-8000-000000000001", HostID: &hostID, GPUIndex: i32(0)}
		in := coord.gatherStreamInputs(canceledCtx, sess, chain, LaunchParams{}, StreamOverride{}, ProbeEnvelope{}, "launch")
		if strings.Join(in.HostCodecs, ",") != "h264" || strings.Join(in.GPUCodecs, ",") != "h264" {
			t.Errorf("degraded codecs: host=%v gpu=%v, want [h264]/[h264]", in.HostCodecs, in.GPUCodecs)
		}
		if in.HostEncoder.Known || in.Transport.Endpoint != nil || in.GPUDriverIdentity != "" {
			t.Errorf("degraded caps should be empty: enc=%+v ep=%v driver=%q", in.HostEncoder, in.Transport.Endpoint, in.GPUDriverIdentity)
		}
	})

	t.Run("gatherStreamInputs-not-capEligible-leaves-driver-empty", func(t *testing.T) {
		sess := &Session{ID: "00000000-0000-4000-8000-000000000002", HostID: &hostID, GPUIndex: i32(0)}
		// An admin launch makes capEligible() false.
		in := coord.gatherStreamInputs(ctx, sess, chain, LaunchParams{IsAdmin: true}, StreamOverride{}, ProbeEnvelope{}, "launch")
		if in.capEligible() {
			t.Fatal("expected capEligible() == false for an admin launch")
		}
		if in.GPUDriverIdentity != "" {
			t.Errorf("GPUDriverIdentity = %q, want empty when capEligible() is false", in.GPUDriverIdentity)
		}
		if len(in.HostCodecs) != 3 || !in.HostEncoder.Known || in.Transport.Endpoint == nil {
			t.Errorf("host caps should still load when capEligible() is false: %+v", in)
		}
	})

	t.Run("gatherStreamInputs-capEligible-populates-driver-identity", func(t *testing.T) {
		sess := &Session{ID: "00000000-0000-4000-8000-000000000003", HostID: &hostID, GPUIndex: i32(0)}
		in := coord.gatherStreamInputs(ctx, sess, chain, LaunchParams{}, StreamOverride{}, ProbeEnvelope{}, "launch")
		if !in.capEligible() {
			t.Fatal("expected capEligible() == true for a normal placed launch")
		}
		if in.GPUDriverIdentity != "nvidia:620.00.00" {
			t.Errorf("GPUDriverIdentity = %q, want nvidia:620.00.00", in.GPUDriverIdentity)
		}
	})
}

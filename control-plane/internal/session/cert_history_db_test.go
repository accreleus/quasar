package session

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/profile"
	"github.com/accreleus/quasar/control-plane/internal/telemetry"
)

// AS10-11 — DB integration: the profile-certification history store + the
// coordinator's EvaluateClientHealth consumption path (records a fail on a
// sustained client degradation, clears it on a sustained smooth run, and never
// records while hidden or network-degraded). Needs Postgres (exercises the 0013
// migration). Run via scripts/dev/dev.sh go-test-db.

// runningProfileSession launches, ties to a LAUNCH profile and its resolved
// rung, and drives to running.
func runningProfileSession(t *testing.T, store *Store, pool *pgxpool.Pool, s seedIDs, profileID string) Session {
	t.Helper()
	ctx := context.Background()
	sess, err := store.ScheduleAndCreate(ctx, launchParams(s))
	if err != nil {
		t.Fatalf("launch: %v", err)
	}
	setSessionRung(t, pool, sess.ID, profileID, profileID+"-h264", "h264")
	if _, err := store.Transition(ctx, sess.ID, StateStarting, nil, nil); err != nil {
		t.Fatalf("→ starting: %v", err)
	}
	if _, err := store.Transition(ctx, sess.ID, StateRunning, nil, nil); err != nil {
		t.Fatalf("→ running: %v", err)
	}
	return sess
}

// setSessionRung ties a session to a launch profile and its resolved rung, with
// the rung's own dimensions, as a launch that dispatched that rung would. A
// session whose dimensions differ from its rung certifies nothing.
func setSessionRung(t *testing.T, pool *pgxpool.Pool, sessionID, profileID, rungID, codec string) {
	t.Helper()
	tag, err := pool.Exec(context.Background(), `
		UPDATE sessions s
		SET profile_id = $2, stream_profile_id = $3, codec = $4,
		    width = sp.width, height = sp.height, fps = sp.fps
		FROM stream_profiles sp
		WHERE sp.id = $3 AND s.id::text = $1`, sessionID, profileID, rungID, codec)
	if err != nil {
		t.Fatalf("set session rung: %v", err)
	}
	if tag.RowsAffected() != 1 {
		t.Fatalf("set session rung %s: %d rows", rungID, tag.RowsAffected())
	}
}

func TestCertHistoryRecordAndOverride(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	store, _, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()

	// Fail then pass at the same (user, device, profile): latest-outcome-wins.
	// A legacy (launch profile, h264) row bans that chain's h264 rung only; the
	// chain stays offered through its other codecs.
	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "4k120", "h264", outcomeFail, strptr("decode_degrading")); err != nil {
		t.Fatalf("record fail: %v", err)
	}
	fails := mustProfileFailures(t, store, s.userID, "dev-1")
	if len(fails) != 1 || !fails["4k120-h264"] {
		t.Fatalf("a legacy h264 fail on 4k120 must ban its h264 rung only, got %v", fails)
	}

	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "4k120", "h264", outcomePass, nil); err != nil {
		t.Fatalf("record pass: %v", err)
	}
	fails = mustProfileFailures(t, store, s.userID, "dev-1")
	if len(fails) != 0 {
		t.Fatalf("a sustained pass must clear a prior fail (latest-outcome-wins), got %v", fails)
	}
}

// TestRungFailuresLegacyAndRungLevelTogether — UI-P4 clamp 4 at rung grain
// (re-spec §4.4). The read is a UNION of two shapes and this exercises BOTH in
// one launch profile, which is the case that a single-shape implementation
// silently gets wrong.
//
//   - a LEGACY row keyed (launch profile, codec) bans EVERY rung of that chain
//     using that codec — precisely its pre-UI-P4 meaning. All 147 rows live on
//     gpu-test are this shape, which is why no history migration is needed.
//   - a RUNG-LEVEL row keyed by rung id bans exactly that rung, and crucially
//     NOT its sibling that shares a codec at a different resolution. A codec-only
//     key cannot express that, and decode failure IS resolution-dependent.
func TestRungFailuresLegacyAndRungLevelTogether(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	store, _, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()

	// A chain with two AV1 rungs at different resolutions plus an HEVC rung and
	// the h264 floor. Two rungs sharing a codec at different resolutions is the
	// normal shape of a real chain and is legal under the floor rule.
	lp := seedChain(t, pool, "mixed", []chainRung{
		{id: "mixed-av1-2160", codec: "av1", w: 3840, h: 2160},
		{id: "mixed-av1-1080", codec: "av1", w: 1920, h: 1080},
		{id: "mixed-hevc-1080", codec: "hevc", w: 1920, h: 1080},
		{id: "mixed-h264-1080", codec: "h264", w: 1920, h: 1080},
	})

	// (1) A RUNG-LEVEL decode fail on the 4K AV1 rung.
	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "mixed-av1-2160", "av1", outcomeFail, strptr("client_unsupported")); err != nil {
		t.Fatalf("record rung fail: %v", err)
	}
	// (2) A LEGACY launch-profile-level fail for h265.
	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "mixed", "h265", outcomeFail, strptr("client_unsupported")); err != nil {
		t.Fatalf("record legacy fail: %v", err)
	}

	banned, err := store.RungFailures(ctx, s.userID, "dev-1", lp)
	if err != nil {
		t.Fatalf("rung failures: %v", err)
	}
	if !banned["mixed-av1-2160"] {
		t.Error("the rung-level AV1 4K fail must ban that rung")
	}
	if banned["mixed-av1-1080"] {
		t.Error("a 4K AV1 decode failure must NOT ban the 1080p AV1 rung — decode failure is resolution-dependent")
	}
	if !banned["mixed-hevc-1080"] {
		t.Error("a legacy (launch profile, h265) fail must ban every hevc rung of that chain")
	}
	if banned["mixed-h264-1080"] {
		t.Error("nothing failed h264; the floor rung must stay available")
	}

	// (3) Neither shape is profile-blocking: eligibility must still offer the chain.
	if fails := mustProfileFailures(t, store, s.userID, "dev-1"); fails["mixed"] {
		t.Error("codec-scoped decode fails must NOT make the launch profile ineligible")
	}

	// (4) A pass clears only the rung that played (review R1). The 1080p AV1
	// rung's pass leaves the 4K AV1 fail standing; the 4K rung's own pass clears it.
	if err := store.RecordProfilePass(ctx, s.userID, "dev-1", "mixed", "mixed-av1-1080", "av1"); err != nil {
		t.Fatalf("record av1 1080 pass: %v", err)
	}
	if banned = mustRungFailures(t, store, s.userID, "dev-1", lp); !banned["mixed-av1-2160"] {
		t.Error("a pass on the 1080p AV1 rung must NOT clear the 4K AV1 fail")
	}
	if err := store.RecordProfilePass(ctx, s.userID, "dev-1", "mixed", "mixed-av1-2160", "av1"); err != nil {
		t.Fatalf("record av1 2160 pass: %v", err)
	}
	banned = mustRungFailures(t, store, s.userID, "dev-1", lp)
	if banned["mixed-av1-2160"] {
		t.Error("a pass on the failed 4K AV1 rung must clear its fail")
	}
	if !banned["mixed-hevc-1080"] {
		t.Error("an av1 pass must NOT clear the h265 legacy fail")
	}

	// (5) The legacy (mixed, h265) row bans every hevc rung of the chain; the
	// chain has one, so that rung's pass covers the row's whole scope and clears it.
	if err := store.RecordProfilePass(ctx, s.userID, "dev-1", "mixed", "mixed-hevc-1080", "h265"); err != nil {
		t.Fatalf("record h265 pass: %v", err)
	}
	banned = mustRungFailures(t, store, s.userID, "dev-1", lp)
	if len(banned) != 0 {
		t.Fatalf("expected no bans after passes on every failed rung, got %v", banned)
	}

	// (6) A legacy (mixed, av1) row covers two av1 rungs: one rung's pass is not
	// evidence for the other, so the row stays until it expires.
	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "mixed", "av1", outcomeFail, strptr("client_unsupported")); err != nil {
		t.Fatalf("record legacy av1 fail: %v", err)
	}
	if err := store.RecordProfilePass(ctx, s.userID, "dev-1", "mixed", "mixed-av1-1080", "av1"); err != nil {
		t.Fatalf("record av1 1080 pass: %v", err)
	}
	banned = mustRungFailures(t, store, s.userID, "dev-1", lp)
	if !banned["mixed-av1-2160"] || !banned["mixed-av1-1080"] {
		t.Fatalf("a pass on one of two av1 rungs must leave the legacy av1 row standing, got %v", banned)
	}
}

// TestProfileLevelFailStillBlocksEligibility — a presentation-side (” codec)
// fail is codec- and resolution-independent and still blanks the whole chain.
func TestProfileLevelFailStillBlocksEligibility(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	store, _, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()

	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "1080p60", "", outcomeFail, strptr("presentation_degrading")); err != nil {
		t.Fatalf("record profile-level fail: %v", err)
	}
	fails := mustProfileFailures(t, store, s.userID, "dev-1")
	if !fails["1080p60"] {
		t.Fatal("a profile-level ('') fail must make the launch profile ineligible")
	}

	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "1080p60", "h264", outcomePass, nil); err != nil {
		t.Fatalf("record h264 pass: %v", err)
	}
	fails = mustProfileFailures(t, store, s.userID, "dev-1")
	if fails["1080p60"] {
		t.Fatal("a sustained pass must clear the profile-level fail")
	}
}

// TestEvaluateClientHealthCodecScopedFail — end-to-end through the evaluator: a
// sustained client_unsupported on an h265 session records the fail against the
// RESOLVED RUNG (UI-P4 grain), the launch profile stays eligible, and the
// resolver's clamp-4 input reflects it.
func TestEvaluateClientHealthCodecScopedFail(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	store, coord, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()

	lp := seedChain(t, pool, "hevc-chain", []chainRung{
		{id: "hevc-chain-hevc", codec: "hevc", w: 1920, h: 1080},
		{id: "hevc-chain-h264", codec: "h264", w: 1920, h: 1080},
	})

	sess, err := store.ScheduleAndCreate(ctx, launchParams(s))
	if err != nil {
		t.Fatalf("launch: %v", err)
	}
	setSessionRung(t, pool, sess.ID, "hevc-chain", "hevc-chain-hevc", "h265")
	if _, err := store.Transition(ctx, sess.ID, StateStarting, nil, nil); err != nil {
		t.Fatalf("→ starting: %v", err)
	}
	if _, err := store.Transition(ctx, sess.ID, StateRunning, nil, nil); err != nil {
		t.Fatalf("→ running: %v", err)
	}

	seedClientRun(t, coord, sess.ID, clientHealthRun{class: ClientHealthUnsupported, since: time.Now().Add(-time.Minute)})
	coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{Class: ClientHealthUnsupported, DeviceKey: "dev-1"})

	fails := mustProfileFailures(t, store, s.userID, "dev-1")
	if fails["hevc-chain"] {
		t.Fatal("h265 client_unsupported must not blank the launch profile")
	}
	banned := mustRungFailures(t, store, s.userID, "dev-1", lp)
	if !banned["hevc-chain-hevc"] {
		t.Fatalf("expected the resolved HEVC rung to be banned, got %v", banned)
	}
	if banned["hevc-chain-h264"] {
		t.Fatal("the h264 floor rung must never be banned by an h265 decode failure")
	}
}

func TestEvaluateClientHealthRecordsFailAndRecovers(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	store, coord, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()

	sess := runningProfileSession(t, store, pool, s, "1080p60")

	// Seed a sustained decode-degrading run, then a degraded sample → fail recorded
	// + client_decode_degrading state.
	seedClientRun(t, coord, sess.ID, clientHealthRun{class: ClientHealthDecode, since: time.Now().Add(-time.Minute)})
	coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{Class: ClientHealthDecode, DeviceKey: "dev-1"})

	got, _ := store.Get(ctx, sess.ID)
	if got.HealthState != HealthClientDecodeDegrading {
		t.Fatalf("health_state: got %q want client_decode_degrading", got.HealthState)
	}
	// The decode-side fail is written at RUNG grain (UI-P4) and blocks that rung
	// in eligibility, not the launch profile: its other codecs stay offered.
	banned := mustRungFailures(t, store, s.userID, "dev-1", mustGetLaunchProfile(t, store, "1080p60"))
	if !banned["1080p60-h264"] {
		t.Fatalf("sustained decode-degrading must record a fail against the resolved rung, got %v", banned)
	}
	fails := mustProfileFailures(t, store, s.userID, "dev-1")
	if !fails["1080p60-h264"] || fails["1080p60"] {
		t.Fatalf("an h264 decode failure must block its rung, not the launch profile, got %v", fails)
	}

	// Sustained smooth → clears to healthy + certifies a pass.
	seedClientRun(t, coord, sess.ID, clientHealthRun{class: ClientHealthSmooth, since: time.Now().Add(-time.Minute), last: time.Now()})
	coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{Class: ClientHealthSmooth, DeviceKey: "dev-1"})

	got, _ = store.Get(ctx, sess.ID)
	if got.HealthState != HealthHealthy {
		t.Fatalf("health_state after recovery: got %q want healthy", got.HealthState)
	}
	fails = mustProfileFailures(t, store, s.userID, "dev-1")
	if fails["1080p60-h264"] {
		t.Fatal("sustained smooth must clear the cert fail (recovery-on-success)")
	}
	banned = mustRungFailures(t, store, s.userID, "dev-1", mustGetLaunchProfile(t, store, "1080p60"))
	if banned["1080p60-h264"] {
		t.Fatal("a pass must clear the rung-level row too, not just the launch-profile-level one")
	}
}

// TestProfileFailuresBlockOnlyTheFailedRung — a decode fail blocks the rung
// that failed, never its chain, whichever h264 rung it is. Before, a fail on
// the FLOOR h264 rung blanked every chain whose floor it was, hiding HEVC and
// AV1 rungs the device decodes fine.
func TestProfileFailuresBlockOnlyTheFailedRung(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	store, _, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()

	lp := seedChain(t, pool, "twoh264", []chainRung{
		{id: "twoh264-4k", codec: "h264", w: 3840, h: 2160, minDec: 2160},
		{id: "twoh264-1080", codec: "h264", w: 1920, h: 1080, minDec: 1080},
	})

	for _, rung := range []string{"twoh264-4k", "twoh264-1080"} {
		if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", rung, "h264", outcomeFail, strptr("decode_degrading")); err != nil {
			t.Fatalf("record %s fail: %v", rung, err)
		}
		if fails := mustProfileFailures(t, store, s.userID, "dev-1"); !fails[rung] || fails["twoh264"] {
			t.Fatalf("a fail on %s must block that rung, not the chain, got %v", rung, fails)
		}
	}
	banned := mustRungFailures(t, store, s.userID, "dev-1", lp)
	if !banned["twoh264-4k"] || !banned["twoh264-1080"] {
		t.Fatalf("clamp 4 must ban both failed rungs, got %v", banned)
	}

	// A pass clears only the rung that played: the 1080 floor's pass leaves the
	// 4K fail, and the 4K rung's own pass (an admin retest) clears it.
	if err := store.RecordProfilePass(ctx, s.userID, "dev-1", "twoh264", "twoh264-1080", "h264"); err != nil {
		t.Fatalf("record pass: %v", err)
	}
	if fails := mustProfileFailures(t, store, s.userID, "dev-1"); fails["twoh264-1080"] || !fails["twoh264-4k"] {
		t.Errorf("the 1080 pass must clear its own fail only, got %v", fails)
	}
	if err := store.RecordProfilePass(ctx, s.userID, "dev-1", "twoh264", "twoh264-4k", "h264"); err != nil {
		t.Fatalf("record pass: %v", err)
	}
	if fails := mustProfileFailures(t, store, s.userID, "dev-1"); len(fails) != 0 {
		t.Errorf("each rung's own pass must clear its fail, got %v", fails)
	}
}

// seedClientRun installs a client-health run measured on the session's current
// stream, as the evaluator would have recorded it.
func seedClientRun(t *testing.T, coord *Coordinator, sessionID string, run clientHealthRun) {
	t.Helper()
	sess, err := coord.store.Get(context.Background(), sessionID)
	if err != nil {
		t.Fatalf("get session: %v", err)
	}
	run.tuple = coord.health.effectiveTuple(sess)
	coord.health.mu.Lock()
	coord.health.clientRuns[sessionID] = &run
	coord.health.mu.Unlock()
}

// mustProfileFailures and mustRungFailures fail the test on a store error, so a
// negative assertion can never pass on an empty map from a failed read.
// mustProfileFailures merges every active fail, retry-due chains included;
// fixtures never share an id between a chain and a rung.
func mustProfileFailures(t *testing.T, store *Store, userID, deviceKey string) map[string]bool {
	t.Helper()
	m, rungs, retryDue, err := store.ProfileFailures(context.Background(), userID, deviceKey)
	if err != nil {
		t.Fatalf("profile failures: %v", err)
	}
	for _, set := range []map[string]bool{rungs, retryDue} {
		for id := range set {
			m[id] = true
		}
	}
	return m
}

func mustRungFailures(t *testing.T, store *Store, userID, deviceKey string, lp profile.LaunchProfile) map[string]bool {
	t.Helper()
	m, err := store.RungFailures(context.Background(), userID, deviceKey, lp)
	if err != nil {
		t.Fatalf("rung failures: %v", err)
	}
	return m
}

// mustGetLaunchProfile reads a chain with its rungs, failing the test on error.
func mustGetLaunchProfile(t *testing.T, store *Store, id string) profile.LaunchProfile {
	t.Helper()
	lp, err := store.GetLaunchProfile(context.Background(), id)
	if err != nil {
		t.Fatalf("get launch profile %s: %v", id, err)
	}
	return lp
}

// #610: a sample with no class is a window the browser could not measure. It
// clears the run, so a smooth before and a smooth after it cannot add up to a pass.
func TestEvaluateClientHealthUnclassifiedSampleClearsRun(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	store, coord, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()

	sess := runningProfileSession(t, store, pool, s, "1080p60")

	// A real sustained decode failure still records its fail.
	seedClientRun(t, coord, sess.ID, clientHealthRun{class: ClientHealthDecode, since: time.Now().Add(-time.Minute)})
	coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{Class: ClientHealthDecode, DeviceKey: "dev-1"})
	if fails := mustProfileFailures(t, store, s.userID, "dev-1"); !fails["1080p60-h264"] {
		t.Fatal("a sustained decode_degrading must record a fail")
	}

	// A smooth run that began 31 s ago, then an unmeasured window.
	seedClientRun(t, coord, sess.ID, clientHealthRun{class: ClientHealthSmooth, since: time.Now().Add(-31 * time.Second), last: time.Now()})
	coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{DeviceKey: "dev-1"})
	if _, inClientRuns := healthMapsContain(coord, sess.ID); inClientRuns {
		t.Fatal("a sample with no class must clear the client-health run")
	}

	// The next smooth starts a new run: no pass, so the fail stays.
	coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{Class: ClientHealthSmooth, DeviceKey: "dev-1"})
	if fails := mustProfileFailures(t, store, s.userID, "dev-1"); !fails["1080p60-h264"] {
		t.Fatal("smooth on both sides of an unmeasured window must not record a pass")
	}
}

func TestEvaluateClientHealthHiddenNeverRecords(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	store, coord, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()

	sess := runningProfileSession(t, store, pool, s, "1080p60")

	// A long degraded run, but the sample is hidden → no fail, no state flip.
	seedClientRun(t, coord, sess.ID, clientHealthRun{class: ClientHealthDecode, since: time.Now().Add(-time.Hour)})
	coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{
		Class: ClientHealthDecode, DeviceKey: "dev-1", IsHidden: true,
	})

	got, _ := store.Get(ctx, sess.ID)
	if got.HealthState != HealthHealthy {
		t.Fatalf("hidden must not flip state: got %q want healthy", got.HealthState)
	}
	fails := mustProfileFailures(t, store, s.userID, "dev-1")
	if len(fails) != 0 {
		t.Fatal("a hidden tab must NEVER record a cert fail (#1 false-positive guard)")
	}
}

// appleTVChains rebuilds 1080p60, 1440p60 and 4k60 the way the default catalog
// shapes them: an HEVC top rung over the one shared 1080p60-h264 floor.
func appleTVChains(t *testing.T, pool *pgxpool.Pool) {
	t.Helper()
	floor := chainRung{id: "1080p60-h264", codec: "h264", w: 1920, h: 1080}
	enableChainCodecs(t, pool, "1080p60", "hevc", "h264")
	seedChain(t, pool, "1440p60", []chainRung{{id: "1440p60-hevc", codec: "hevc", w: 2560, h: 1440}, floor})
	seedChain(t, pool, "4k60", []chainRung{{id: "4k60-hevc", codec: "hevc", w: 3840, h: 2160}, floor})
}

// TestH264FailKeepsOtherCodecsLaunchable — the Apple TV case end to end, as a
// non-admin: one 1080p60-h264 decode fail blocks the H.264 rungs it is the floor
// of, leaves the HEVC rungs of 1080p60, 1440p60 and 4k60 eligible, and the
// launch streams HEVC. An explicit codec is judged on that codec alone. A device
// that decodes only H.264 is refused, as before.
func TestH264FailKeepsOtherCodecsLaunchable(t *testing.T) {
	t.Parallel()
	cases := []struct {
		name     string
		hevc     bool
		codec    string // explicit stream.codec; "" is Auto
		wantErr  error
		wantWire string
	}{
		{name: "hevc device, auto", hevc: true, wantWire: "h265"},
		{name: "hevc device, explicit h265", hevc: true, codec: "h265", wantWire: "h265"},
		{name: "hevc device, explicit h264 is judged on h264", hevc: true, codec: "h264", wantErr: ErrProfileIneligible},
		{name: "h264-only device is refused", hevc: false, wantErr: ErrProfileIneligible},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			pool := testDB(t)
			userID, appID, hostID := seed1080pApp(t, pool)
			store := NewStore(pool)
			coord := newTestCoordinator(t, store, newFakeDispatcher(true), testLogger())
			ctx := context.Background()

			appleTVChains(t, pool)
			setHostCodecs(t, pool, hostID, `["h264","h265"]`)
			upsertCodecProbe(t, pool, userID, tc.hevc, false)
			if err := store.RecordProfileOutcome(ctx, userID, "codec-device", "1080p60-h264", "h264", outcomeFail, strptr("decode_degrading")); err != nil {
				t.Fatalf("record fail: %v", err)
			}

			if tc.hevc {
				in := coord.probeEvalInput(ctx, userID, "", appID)
				for _, id := range []string{"1080p60", "1440p60", "4k60"} {
					pe := profile.EvaluateLaunchProfile(mustGetLaunchProfile(t, store, id), in)
					if pe.Eligibility == profile.EligibilityIneligible {
						t.Errorf("%s = ineligible %+v; its HEVC rung must keep it offered", id, pe.Reasons)
					}
					for _, r := range pe.Rungs {
						blocked := r.Eligibility == profile.EligibilityIneligible
						if (r.Profile.Codec == profile.CodecH264) != blocked {
							t.Errorf("%s rung %s = %s %+v; want only the h264 rung blocked", id, r.Profile.ID, r.Eligibility, r.Reasons)
						}
					}
				}
			}

			lp := LaunchParams{AppID: appID, ProfileID: "1080p60"}
			if tc.codec != "" {
				lp.Override.Codec = &tc.codec
			}
			res, err := coord.LaunchByProfile(ctx, userID, lp)
			if tc.wantErr != nil {
				if !errors.Is(err, tc.wantErr) {
					t.Fatalf("launch: got err=%v, want %v", err, tc.wantErr)
				}
				return
			}
			if err != nil {
				t.Fatalf("launch: %v", err)
			}
			if res.Session.Codec != tc.wantWire {
				t.Errorf("session codec = %q, want %q", res.Session.Codec, tc.wantWire)
			}
		})
	}
}

// TestOtherCodecPassNeverClearsAFail — only a pass on the failed rung clears a
// fail. Clamp 4's fallback for a failed rung is usually a sibling codec at the
// same size; if its pass cleared the fail, the next launch would pick the failed
// rung again and loop fail, fallback, pass, unban, fail (review C1). Each
// subtest asserts on its own: the real fallback pass, a pass at another frame
// rate, and a pass stamped the same instant as the fail.
func TestOtherCodecPassNeverClearsAFail(t *testing.T) {
	t.Parallel()
	setup := func(t *testing.T) (*Store, *Coordinator, *pgxpool.Pool, seedIDs, profile.LaunchProfile) {
		pool := testDB(t)
		store, coord, _ := newCoord(t, pool)
		s := seed(t, pool, 4)
		appleTVChains(t, pool)
		seedChain(t, pool, "1080p120", []chainRung{
			{id: "1080p120-hevc", codec: "hevc", w: 1920, h: 1080, fps: 120},
			{id: "1080p120-h264", codec: "h264", w: 1920, h: 1080, fps: 120},
		})
		if err := store.RecordProfileOutcome(context.Background(), s.userID, "dev-1", "1080p60-hevc", "h265",
			outcomeFail, strptr("decode_degrading")); err != nil {
			t.Fatalf("record fail: %v", err)
		}
		return store, coord, pool, s, mustGetLaunchProfile(t, store, "1080p60")
	}
	// nextRung is the rung the next launch of 1080p60 resolves to on an HEVC device.
	nextRung := func(t *testing.T, store *Store, s seedIDs, chain profile.LaunchProfile) string {
		t.Helper()
		rung, dec, err := resolveRung(chain.Rungs, []string{"h264", "h265"}, hostEncoderCaps{},
			&DeviceProbe{HEVC: true}, mustRungFailures(t, store, s.userID, "dev-1", chain), StreamOverride{})
		if err != nil || dec.Floor {
			t.Fatalf("resolve: %s (floor %v, err %v)", rung.ID, dec.Floor, err)
		}
		return rung.ID
	}
	historyRow := func(t *testing.T, pool *pgxpool.Pool, id, codec string) string {
		t.Helper()
		var outcome string
		err := pool.QueryRow(context.Background(), `SELECT outcome FROM user_device_profile_history
			WHERE profile_id = $1 AND codec = $2`, id, codec).Scan(&outcome)
		if err != nil {
			return "none"
		}
		return outcome
	}

	t.Run("the fallback's own pass", func(t *testing.T) {
		store, coord, pool, s, chain := setup(t)
		ctx := context.Background()
		if got := nextRung(t, store, s, chain); got != "1080p60-h264" {
			t.Fatalf("clamp 4 fallback = %s, want 1080p60-h264 on merit", got)
		}

		sess, err := store.ScheduleAndCreate(ctx, launchParams(s))
		if err != nil {
			t.Fatalf("launch: %v", err)
		}
		setSessionRung(t, pool, sess.ID, "1080p60", "1080p60-h264", "h264")
		for _, st := range []State{StateStarting, StateRunning} {
			if _, err := store.Transition(ctx, sess.ID, st, nil, nil); err != nil {
				t.Fatalf("→ %s: %v", st, err)
			}
		}
		seedClientRun(t, coord, sess.ID, clientHealthRun{class: ClientHealthSmooth, since: time.Now().Add(-time.Minute), last: time.Now()})
		coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{Class: ClientHealthSmooth, DeviceKey: "dev-1"})

		if got := historyRow(t, pool, "1080p60", ""); got != outcomePass {
			t.Fatalf("the fallback's smooth run must record the chain pass, got %q", got)
		}
		if got := historyRow(t, pool, "1080p60-hevc", "h265"); got != outcomeFail {
			t.Fatalf("the fallback's pass must keep the hevc fail, row is %q", got)
		}
		if got := nextRung(t, store, s, chain); got != "1080p60-h264" {
			t.Fatalf("next launch = %s, want the failed hevc rung still skipped", got)
		}
	})

	t.Run("a pass at another frame rate", func(t *testing.T) {
		store, _, pool, s, chain := setup(t)
		if err := store.RecordProfilePass(context.Background(), s.userID, "dev-1", "1080p120", "1080p120-hevc", "h265"); err != nil {
			t.Fatalf("record pass: %v", err)
		}
		if got := historyRow(t, pool, "1080p60-hevc", "h265"); got != outcomeFail {
			t.Fatalf("a 120 fps hevc pass must keep the 60 fps hevc fail, row is %q", got)
		}
		if got := nextRung(t, store, s, chain); got != "1080p60-h264" {
			t.Fatalf("next launch = %s, want 1080p60-h264", got)
		}
	})

	t.Run("a pass stamped the same instant", func(t *testing.T) {
		store, _, pool, s, chain := setup(t)
		ctx := context.Background()
		if err := store.RecordProfilePass(ctx, s.userID, "dev-1", "1080p60", "1080p60-h264", "h264"); err != nil {
			t.Fatalf("record pass: %v", err)
		}
		if _, err := pool.Exec(ctx, `UPDATE user_device_profile_history SET updated_at = now()`); err != nil {
			t.Fatalf("equalise timestamps: %v", err)
		}
		if got := historyRow(t, pool, "1080p60-hevc", "h265"); got != outcomeFail {
			t.Fatalf("an equal-timestamp h264 pass must keep the hevc fail, row is %q", got)
		}
		if got := nextRung(t, store, s, chain); got != "1080p60-h264" {
			t.Fatalf("next launch = %s, want 1080p60-h264", got)
		}
	})

	t.Run("the failed rung's own pass clears it", func(t *testing.T) {
		store, _, pool, s, chain := setup(t)
		if err := store.RecordProfilePass(context.Background(), s.userID, "dev-1", "1080p60", "1080p60-hevc", "h265"); err != nil {
			t.Fatalf("record pass: %v", err)
		}
		if got := historyRow(t, pool, "1080p60-hevc", "h265"); got != "none" {
			t.Fatalf("the hevc rung's own pass must clear its fail, row is %q", got)
		}
		if got := nextRung(t, store, s, chain); got != "1080p60-hevc" {
			t.Fatalf("next launch = %s, want 1080p60-hevc back", got)
		}
	})
}

// TestCertSkippedWhenSessionDimsDifferFromRung — a stream.{width,height,fps}
// override keeps the nominal rung id but streams other dimensions; its health
// certifies nothing about that rung, pass or fail, and a smooth run there leaves
// a pre-existing fail intact.
func TestCertSkippedWhenSessionDimsDifferFromRung(t *testing.T) {
	t.Parallel()
	cases := []struct {
		name  string
		set   string
		class string
	}{
		{"size override, fail", "width = 1280, height = 720", ClientHealthDecode},
		{"fps override, fail", "fps = 30", ClientHealthDecode},
		{"size override, smooth", "width = 1280, height = 720", ClientHealthSmooth},
		{"fps override, smooth", "fps = 30", ClientHealthSmooth},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			pool := testDB(t)
			store, coord, _ := newCoord(t, pool)
			s := seed(t, pool, 4)
			ctx := context.Background()

			if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "1080p60-h264", "h264", outcomeFail, strptr("decode_degrading")); err != nil {
				t.Fatalf("record fail: %v", err)
			}
			sess := runningProfileSession(t, store, pool, s, "1080p60")
			if _, err := pool.Exec(ctx, `UPDATE sessions SET `+tc.set+` WHERE id::text = $1`, sess.ID); err != nil {
				t.Fatalf("override: %v", err)
			}
			seedClientRun(t, coord, sess.ID, clientHealthRun{class: tc.class, since: time.Now().Add(-time.Minute), last: time.Now()})
			coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{Class: tc.class, DeviceKey: "dev-1"})

			var n int
			if err := pool.QueryRow(ctx, `SELECT count(*) FROM user_device_profile_history`).Scan(&n); err != nil {
				t.Fatalf("count history: %v", err)
			}
			if n != 1 {
				t.Fatalf("a session not at its rung's size or rate must record nothing, got %d rows", n)
			}
			if fails := mustProfileFailures(t, store, s.userID, "dev-1"); !fails["1080p60-h264"] {
				t.Fatal("the pre-existing fail must stay")
			}
		})
	}
}

// TestLiveStreamChangeRecordsNothing (review R6): a live resize away from the rung
// or a browser decoding another codec makes the session's verdict about some
// other stream, so nothing is written; and a size change restarts the window.
func TestLiveStreamChangeRecordsNothing(t *testing.T) {
	t.Parallel()
	cases := []struct {
		name   string
		change func(t *testing.T, coord *Coordinator, pool *pgxpool.Pool, sessionID string)
	}{
		{"live resize", func(t *testing.T, coord *Coordinator, _ *pgxpool.Pool, id string) {
			coord.display.setSize(id, 1280, 720, 1920, 1080)
		}},
		{"other negotiated codec", func(t *testing.T, _ *Coordinator, pool *pgxpool.Pool, id string) {
			if _, err := pool.Exec(context.Background(), `UPDATE sessions SET negotiated_codec = 'h265' WHERE id::text = $1`, id); err != nil {
				t.Fatalf("set negotiated codec: %v", err)
			}
		}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			pool := testDB(t)
			store, coord, _ := newCoord(t, pool)
			s := seed(t, pool, 4)
			ctx := context.Background()
			sess := runningProfileSession(t, store, pool, s, "1080p60")

			// A run measured on the launch stream, then the stream changes: the
			// window restarts, so the next sample cannot complete a verdict.
			seedClientRun(t, coord, sess.ID, clientHealthRun{class: ClientHealthDecode, since: time.Now().Add(-time.Minute)})
			tc.change(t, coord, pool, sess.ID)
			coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{Class: ClientHealthDecode, DeviceKey: "dev-1"})
			if fails := mustProfileFailures(t, store, s.userID, "dev-1"); len(fails) != 0 {
				t.Fatalf("a run spanning a stream change must not complete, got %v", fails)
			}

			// Sustained on the changed stream: still about another stream, nothing written.
			seedClientRun(t, coord, sess.ID, clientHealthRun{class: ClientHealthDecode, since: time.Now().Add(-time.Minute)})
			coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{Class: ClientHealthDecode, DeviceKey: "dev-1"})
			if fails := mustProfileFailures(t, store, s.userID, "dev-1"); len(fails) != 0 {
				t.Fatalf("a verdict on a stream other than the rung must record nothing, got %v", fails)
			}
		})
	}
}

// TestLegacyFailBansTheSameRungsEverywhere — a pre-UI-P4 (launch profile, codec)
// fail bans that chain's rungs of the codec in eligibility AND in clamp 4 on any
// chain that shares one of those rungs (review F2b).
func TestLegacyFailBansTheSameRungsEverywhere(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	store, _, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()

	seedChain(t, pool, "big", []chainRung{
		{id: "big-av1-2160", codec: "av1", w: 3840, h: 2160},
		{id: "shared-av1-1440", codec: "av1", w: 2560, h: 1440},
		{id: "big-h264", codec: "h264", w: 1920, h: 1080},
	})
	mid := seedChain(t, pool, "mid", []chainRung{
		{id: "shared-av1-1440", codec: "av1", w: 2560, h: 1440},
		{id: "mid-hevc", codec: "hevc", w: 2560, h: 1440},
		{id: "mid-h264", codec: "h264", w: 1920, h: 1080},
	})
	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "big", "av1", outcomeFail, strptr("client_unsupported")); err != nil {
		t.Fatalf("record legacy fail: %v", err)
	}
	fails := mustProfileFailures(t, store, s.userID, "dev-1")
	banned, err := store.RungFailures(ctx, s.userID, "dev-1", mid)
	if err != nil {
		t.Fatalf("rung failures: %v", err)
	}
	for _, id := range []string{"big-av1-2160", "shared-av1-1440"} {
		if !fails[id] || !banned[id] {
			t.Errorf("%s: eligibility %v, clamp 4 %v; want both banned", id, fails[id], banned[id])
		}
	}
	for _, id := range []string{"big", "mid", "mid-hevc", "big-h264", "mid-h264"} {
		if fails[id] || banned[id] {
			t.Errorf("%s must not be banned by an av1 legacy fail", id)
		}
	}
}

// TestFailExpires — a fail stops counting after ClientPerfFailureExpiry, in
// eligibility and in clamp 4 alike, without the row being deleted.
func TestFailExpires(t *testing.T) {
	t.Parallel()
	cases := []struct {
		name  string
		age   time.Duration
		count bool
	}{
		{"just inside the window", ClientPerfFailureExpiry - time.Hour, true},
		{"just past the window", ClientPerfFailureExpiry + time.Hour, false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			pool := testDB(t)
			store, _, _ := newCoord(t, pool)
			s := seed(t, pool, 4)
			ctx := context.Background()
			appleTVChains(t, pool)

			for _, f := range []struct{ id, codec string }{{"1080p60-h264", "h264"}, {"1080p60", ""}} {
				if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", f.id, f.codec, outcomeFail, strptr("decode_degrading")); err != nil {
					t.Fatalf("record fail: %v", err)
				}
			}
			if _, err := pool.Exec(ctx, `UPDATE user_device_profile_history SET updated_at = now() - $1::interval`,
				tc.age.String()); err != nil {
				t.Fatalf("age rows: %v", err)
			}
			fails := mustProfileFailures(t, store, s.userID, "dev-1")
			banned, err := store.RungFailures(ctx, s.userID, "dev-1", mustGetLaunchProfile(t, store, "1080p60"))
			if err != nil {
				t.Fatalf("rung failures: %v", err)
			}
			if fails["1080p60-h264"] != tc.count || fails["1080p60"] != tc.count || banned["1080p60-h264"] != tc.count {
				t.Fatalf("aged %s: profile failures %v, rung failures %v; want counted=%v", tc.age, fails, banned, tc.count)
			}
			// Expired or not, the rows stay for diagnostics.
			var n int
			if err := pool.QueryRow(ctx, `SELECT count(*) FROM user_device_profile_history`).Scan(&n); err != nil {
				t.Fatalf("count history: %v", err)
			}
			if n != 2 {
				t.Fatalf("history rows = %d, want 2 kept", n)
			}
		})
	}
}

// TestPresentationFailRetry (#1830): past PresentationRetryAfter a presentation
// fail stops hiding its chain while a decode fail keeps its ban; a failed retry
// hides the chain again and a smooth one clears it.
func TestPresentationFailRetry(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	store, coord, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()
	appleTVChains(t, pool)
	const chain, rung = "1080p60", "1080p60-h264"

	check := func(when string, wantHidden, wantRetry bool) {
		t.Helper()
		chains, rungs, retryDue, err := store.ProfileFailures(ctx, s.userID, "dev-1")
		if err != nil {
			t.Fatalf("%s: profile failures: %v", when, err)
		}
		if chains[chain] != wantHidden || retryDue[chain] != wantRetry {
			t.Errorf("%s: hidden %v, retry due %v; want %v, %v", when, chains[chain], retryDue[chain], wantHidden, wantRetry)
		}
		if !rungs[rung] || retryDue[rung] {
			t.Errorf("%s: decode fail must stay banned, got rungs %v, retry due %v", when, rungs, retryDue)
		}
	}
	age := func(d time.Duration) {
		t.Helper()
		if _, err := pool.Exec(ctx, `UPDATE user_device_profile_history SET updated_at = now() - $1::interval`, d.String()); err != nil {
			t.Fatalf("age rows: %v", err)
		}
	}
	// One verdict of a real session on the chain, through the evaluator.
	play := func(class string, sustained time.Duration) {
		t.Helper()
		sess := runningProfileSession(t, store, pool, s, chain)
		now := time.Now()
		seedClientRun(t, coord, sess.ID, clientHealthRun{class: class, since: now.Add(-sustained - time.Second), last: now})
		coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{Class: class, DeviceKey: "dev-1"})
	}

	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", rung, "h264", outcomeFail, strptr("decode_degrading")); err != nil {
		t.Fatalf("record decode fail: %v", err)
	}
	play(ClientHealthPresentation, clientDegradeSustainFor)
	check("fresh", true, false)
	age(PresentationRetryAfter - time.Hour)
	check("inside the period", true, false)
	age(PresentationRetryAfter + time.Hour)
	check("past the period", false, true)
	play(ClientHealthPresentation, clientDegradeSustainFor)
	check("failed retry", true, false)
	age(PresentationRetryAfter + time.Hour)
	play(ClientHealthSmooth, clientSmoothSustainFor)
	if chains, _, retryDue, err := store.ProfileFailures(ctx, s.userID, "dev-1"); err != nil || chains[chain] || retryDue[chain] {
		t.Errorf("smooth retry: hidden %v, retry due %v, err %v; want the fail cleared", chains[chain], retryDue[chain], err)
	}
}

// TestEvaluateClientHealthPresentationHostShortGuard (#1828) — a sustained
// presentation_degrading run still flips health_state/reason for the banner,
// but skips the user_device_profile_history write (and logs one Info line) when
// any agent fps/source_fps sample in the last clientDegradeSustainFor is below
// 0.9 × launched fps. Healthy samples in that window still record the fail, and
// decode-side fails are untouched.
func TestEvaluateClientHealthPresentationHostShortGuard(t *testing.T) {
	t.Parallel()
	t.Run("short agent samples suppress history write but keep state flip", func(t *testing.T) {
		pool := testDB(t)
		store := NewStore(pool)
		var logBuf bytes.Buffer
		log := slog.New(slog.NewJSONHandler(&logBuf, &slog.HandlerOptions{Level: slog.LevelInfo}))
		coord := newTestCoordinator(t, store, newFakeDispatcher(true), log)
		s := seed(t, pool, 4)
		ctx := context.Background()

		sess := runningProfileSession(t, store, pool, s, "1080p60")
		nowMs := time.Now().UnixMilli()
		for i, srcFPS := range []float64{60, 4, 59} {
			raw, _ := json.Marshal(map[string]float64{"fps": 60, "source_fps": srcFPS})
			if err := store.Telemetry().Append(ctx, sess.ID, telemetry.SourceAgent, telemetry.SampleInput{
				TsUnixMs: nowMs - int64((3-i)*5000),
				Metrics:  raw,
			}); err != nil {
				t.Fatalf("append agent sample: %v", err)
			}
		}

		seedClientRun(t, coord, sess.ID, clientHealthRun{
			class: ClientHealthPresentation,
			since: time.Now().Add(-clientDegradeSustainFor - time.Second),
		})
		coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{
			Class:     ClientHealthPresentation,
			Reason:    "present judder",
			DeviceKey: "dev-1",
		})

		// State flip and reason stay untouched for the banner.
		got, err := store.Get(ctx, sess.ID)
		if err != nil {
			t.Fatalf("get session: %v", err)
		}
		if got.HealthState != HealthClientPresentationDegrading {
			t.Fatalf("health_state = %q, want %q", got.HealthState, HealthClientPresentationDegrading)
		}
		if deref(got.HealthReason) != "present judder" {
			t.Fatalf("health_reason = %q, want %q", deref(got.HealthReason), "present judder")
		}

		// History write must be suppressed.
		var n int
		if err := pool.QueryRow(ctx, `SELECT count(*) FROM user_device_profile_history`).Scan(&n); err != nil {
			t.Fatalf("count history: %v", err)
		}
		if n != 0 {
			t.Fatalf("short host window wrote %d user_device_profile_history row(s), want 0", n)
		}

		// Exactly one Info log line carrying session_id, device_key, lowest_fps, launched_fps.
		var matched []map[string]any
		for _, line := range strings.Split(strings.TrimSpace(logBuf.String()), "\n") {
			if line == "" {
				continue
			}
			var rec map[string]any
			if err := json.Unmarshal([]byte(line), &rec); err != nil {
				t.Fatalf("decode log line %q: %v", line, err)
			}
			if rec["level"] == "INFO" && strings.Contains(rec["msg"].(string), "suppressing presentation fail") {
				matched = append(matched, rec)
			}
		}
		if len(matched) != 1 {
			t.Fatalf("got %d suppression Info log line(s), want 1; logs:\n%s", len(matched), logBuf.String())
		}
		rec := matched[0]
		if rec["session_id"] != sess.ID || rec["device_key"] != "dev-1" ||
			rec["lowest_fps"] != float64(4) || rec["launched_fps"] != float64(60) {
			t.Fatalf("suppression log fields = %v", rec)
		}
	})

	t.Run("healthy agent samples in window record the fail", func(t *testing.T) {
		pool := testDB(t)
		store, coord, _ := newCoord(t, pool)
		s := seed(t, pool, 4)
		ctx := context.Background()

		sess := runningProfileSession(t, store, pool, s, "1080p60")
		nowMs := time.Now().UnixMilli()
		// A stale short sample outside the 20 s sustain window must not suppress.
		if err := store.Telemetry().Append(ctx, sess.ID, telemetry.SourceAgent, telemetry.SampleInput{
			TsUnixMs: nowMs - int64((clientDegradeSustainFor + 10*time.Second).Milliseconds()),
			Metrics:  json.RawMessage(`{"fps":4,"source_fps":4}`),
		}); err != nil {
			t.Fatalf("append stale sample: %v", err)
		}
		for i := 0; i < 4; i++ {
			if err := store.Telemetry().Append(ctx, sess.ID, telemetry.SourceAgent, telemetry.SampleInput{
				TsUnixMs: nowMs - int64((4-i)*4000),
				Metrics:  json.RawMessage(`{"fps":60,"source_fps":59.5}`),
			}); err != nil {
				t.Fatalf("append healthy sample: %v", err)
			}
		}

		seedClientRun(t, coord, sess.ID, clientHealthRun{
			class: ClientHealthPresentation,
			since: time.Now().Add(-clientDegradeSustainFor - time.Second),
		})
		coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{
			Class:     ClientHealthPresentation,
			DeviceKey: "dev-1",
		})

		fails := mustProfileFailures(t, store, s.userID, "dev-1")
		if !fails["1080p60"] {
			t.Fatalf("healthy host window must record presentation fail on 1080p60, got %v", fails)
		}
	})

	t.Run("decode fail is untouched when host is short", func(t *testing.T) {
		pool := testDB(t)
		store, coord, _ := newCoord(t, pool)
		s := seed(t, pool, 4)
		ctx := context.Background()

		sess := runningProfileSession(t, store, pool, s, "1080p60")
		if err := store.Telemetry().Append(ctx, sess.ID, telemetry.SourceAgent, telemetry.SampleInput{
			TsUnixMs: time.Now().Add(-5 * time.Second).UnixMilli(),
			Metrics:  json.RawMessage(`{"fps":4,"source_fps":4}`),
		}); err != nil {
			t.Fatalf("append short sample: %v", err)
		}

		seedClientRun(t, coord, sess.ID, clientHealthRun{
			class: ClientHealthDecode,
			since: time.Now().Add(-clientDegradeSustainFor - time.Second),
		})
		coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{
			Class:     ClientHealthDecode,
			DeviceKey: "dev-1",
		})

		fails := mustProfileFailures(t, store, s.userID, "dev-1")
		if !fails["1080p60-h264"] {
			t.Fatalf("decode fail must not be suppressed by host-short guard, got %v", fails)
		}
	})
}

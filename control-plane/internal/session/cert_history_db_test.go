package session

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/profile"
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
	fails, err := store.ProfileFailures(ctx, s.userID, "dev-1")
	if err != nil {
		t.Fatalf("failures: %v", err)
	}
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
	fails, err := store.ProfileFailures(ctx, s.userID, "dev-1")
	if err != nil {
		t.Fatalf("profile failures: %v", err)
	}
	if fails["mixed"] {
		t.Error("codec-scoped decode fails must NOT make the launch profile ineligible")
	}

	// (4) A PASS clears BOTH shapes for the codec that ran. An av1 pass clears the
	// rung-level av1 row; the h265 legacy row is untouched.
	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "mixed", "av1", outcomePass, nil); err != nil {
		t.Fatalf("record av1 pass: %v", err)
	}
	banned = mustRungFailures(t, store, s.userID, "dev-1", lp)
	if banned["mixed-av1-2160"] {
		t.Error("a sustained av1 pass must clear the rung-level av1 fail (proof by success)")
	}
	if !banned["mixed-hevc-1080"] {
		t.Error("an av1 pass must NOT clear the h265 legacy fail")
	}

	// (5) An h265 pass clears the legacy row too.
	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "mixed", "h265", outcomePass, nil); err != nil {
		t.Fatalf("record h265 pass: %v", err)
	}
	banned = mustRungFailures(t, store, s.userID, "dev-1", lp)
	if len(banned) != 0 {
		t.Fatalf("expected no bans after passes on both codecs, got %v", banned)
	}
}

// TestProfileLevelFailStillBlocksEligibility — a presentation-side (” codec)
// fail is codec- and resolution-independent and still blanks the whole chain.
func TestProfileLevelFailStillBlocksEligibility(t *testing.T) {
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

	coord.health.mu.Lock()
	coord.health.clientRuns[sess.ID] = &clientHealthRun{class: ClientHealthUnsupported, since: time.Now().Add(-time.Minute)}
	coord.health.mu.Unlock()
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
	pool := testDB(t)
	store, coord, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()

	sess := runningProfileSession(t, store, pool, s, "1080p60")

	// Seed a sustained decode-degrading run, then a degraded sample → fail recorded
	// + client_decode_degrading state.
	coord.health.mu.Lock()
	coord.health.clientRuns[sess.ID] = &clientHealthRun{class: ClientHealthDecode, since: time.Now().Add(-time.Minute)}
	coord.health.mu.Unlock()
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
	coord.health.mu.Lock()
	coord.health.clientRuns[sess.ID] = &clientHealthRun{class: ClientHealthSmooth, since: time.Now().Add(-time.Minute), last: time.Now()}
	coord.health.mu.Unlock()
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
		fails, err := store.ProfileFailures(ctx, s.userID, "dev-1")
		if err != nil {
			t.Fatalf("profile failures: %v", err)
		}
		if !fails[rung] || fails["twoh264"] {
			t.Fatalf("a fail on %s must block that rung, not the chain, got %v", rung, fails)
		}
	}
	banned := mustRungFailures(t, store, s.userID, "dev-1", lp)
	if !banned["twoh264-4k"] || !banned["twoh264-1080"] {
		t.Fatalf("clamp 4 must ban both failed rungs, got %v", banned)
	}

	// A sustained h264 pass on the chain clears both (latest-outcome-wins).
	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "twoh264", "h264", outcomePass, nil); err != nil {
		t.Fatalf("record pass: %v", err)
	}
	if fails := mustProfileFailures(t, store, s.userID, "dev-1"); len(fails) != 0 {
		t.Errorf("a sustained pass must clear the rung fails, got %v", fails)
	}
}

// mustProfileFailures and mustRungFailures fail the test on a store error, so a
// negative assertion can never pass on an empty map from a failed read.
func mustProfileFailures(t *testing.T, store *Store, userID, deviceKey string) map[string]bool {
	t.Helper()
	m, err := store.ProfileFailures(context.Background(), userID, deviceKey)
	if err != nil {
		t.Fatalf("profile failures: %v", err)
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
	pool := testDB(t)
	store, coord, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()

	sess := runningProfileSession(t, store, pool, s, "1080p60")

	// A real sustained decode failure still records its fail.
	coord.health.mu.Lock()
	coord.health.clientRuns[sess.ID] = &clientHealthRun{class: ClientHealthDecode, since: time.Now().Add(-time.Minute)}
	coord.health.mu.Unlock()
	coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{Class: ClientHealthDecode, DeviceKey: "dev-1"})
	if fails := mustProfileFailures(t, store, s.userID, "dev-1"); !fails["1080p60-h264"] {
		t.Fatal("a sustained decode_degrading must record a fail")
	}

	// A smooth run that began 31 s ago, then an unmeasured window.
	coord.health.mu.Lock()
	coord.health.clientRuns[sess.ID] = &clientHealthRun{class: ClientHealthSmooth, since: time.Now().Add(-31 * time.Second), last: time.Now()}
	coord.health.mu.Unlock()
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
	pool := testDB(t)
	store, coord, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()

	sess := runningProfileSession(t, store, pool, s, "1080p60")

	// A long degraded run, but the sample is hidden → no fail, no state flip.
	coord.health.mu.Lock()
	coord.health.clientRuns[sess.ID] = &clientHealthRun{class: ClientHealthDecode, since: time.Now().Add(-time.Hour)}
	coord.health.mu.Unlock()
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

// TestOtherCodecPassNeverClearsAFail — only a pass on the failed codec clears a
// fail. Clamp 4's fallback for a failed rung is usually a sibling codec at the
// same size; if its pass cleared the fail, the next launch would pick the failed
// rung again and loop fail, fallback, pass, unban, fail (review C1). Equal
// timestamps and a sibling at another frame rate change nothing either.
func TestOtherCodecPassNeverClearsAFail(t *testing.T) {
	pool := testDB(t)
	store, coord, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()
	appleTVChains(t, pool)
	seedChain(t, pool, "1080p120", []chainRung{
		{id: "1080p120-hevc", codec: "hevc", w: 1920, h: 1080, fps: 120},
		{id: "1080p120-h264", codec: "h264", w: 1920, h: 1080, fps: 120},
	})

	// 1080p60-hevc failed; the walk falls back to the 1080p60-h264 sibling.
	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "1080p60-hevc", "h265", outcomeFail, strptr("decode_degrading")); err != nil {
		t.Fatalf("record fail: %v", err)
	}
	chain := mustGetLaunchProfile(t, store, "1080p60")
	banned, err := store.RungFailures(ctx, s.userID, "dev-1", chain)
	if err != nil {
		t.Fatalf("rung failures: %v", err)
	}
	if !banned["1080p60-hevc"] {
		t.Fatalf("the failed rung must be banned, got %v", banned)
	}
	rung, dec, err := resolveRung(chain.Rungs, []string{"h264", "h265"}, hostEncoderCaps{},
		&DeviceProbe{HEVC: true}, banned, StreamOverride{})
	if err != nil || rung.ID != "1080p60-h264" || dec.Floor {
		t.Fatalf("clamp 4 fallback = %s (floor %v, err %v), want 1080p60-h264 on merit", rung.ID, dec.Floor, err)
	}

	// The fallback runs smooth through the evaluator, at the rung's own size.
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
	coord.health.mu.Lock()
	coord.health.clientRuns[sess.ID] = &clientHealthRun{class: ClientHealthSmooth, since: time.Now().Add(-time.Minute), last: time.Now()}
	coord.health.mu.Unlock()
	coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{Class: ClientHealthSmooth, DeviceKey: "dev-1"})

	// Passes on other codecs and another frame rate, one stamped the same instant.
	for _, p := range []struct{ id, codec string }{{"1080p120-hevc", "h265"}, {"1080p60-h264", "h264"}} {
		if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", p.id, p.codec, outcomePass, nil); err != nil {
			t.Fatalf("record pass %s: %v", p.id, err)
		}
	}
	if _, err := pool.Exec(ctx, `UPDATE user_device_profile_history SET updated_at = now()`); err != nil {
		t.Fatalf("equalise timestamps: %v", err)
	}

	fails, err := store.ProfileFailures(ctx, s.userID, "dev-1")
	if err != nil {
		t.Fatalf("profile failures: %v", err)
	}
	if !fails["1080p60-hevc"] {
		t.Fatalf("another codec's pass must not clear the hevc fail, got %v", fails)
	}
	banned, err = store.RungFailures(ctx, s.userID, "dev-1", chain)
	if err != nil {
		t.Fatalf("rung failures: %v", err)
	}
	if !banned["1080p60-hevc"] {
		t.Fatalf("clamp 4 must still ban the hevc rung after the fallback passed, got %v", banned)
	}

	// The same codec's pass does clear it.
	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "1080p60", "h265", outcomePass, nil); err != nil {
		t.Fatalf("record hevc pass: %v", err)
	}
	fails, err = store.ProfileFailures(ctx, s.userID, "dev-1")
	if err != nil {
		t.Fatalf("profile failures: %v", err)
	}
	if fails["1080p60-hevc"] {
		t.Fatalf("an hevc pass must clear the hevc fail, got %v", fails)
	}
}

// TestCertSkippedWhenSessionDimsDifferFromRung — a stream.{width,height,fps}
// override keeps the nominal rung id but streams other dimensions; its health
// certifies nothing about that rung, pass or fail.
func TestCertSkippedWhenSessionDimsDifferFromRung(t *testing.T) {
	pool := testDB(t)
	store, coord, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()

	sess := runningProfileSession(t, store, pool, s, "1080p60")
	if _, err := pool.Exec(ctx, `UPDATE sessions SET width = 1280, height = 720 WHERE id::text = $1`, sess.ID); err != nil {
		t.Fatalf("override dims: %v", err)
	}
	coord.health.mu.Lock()
	coord.health.clientRuns[sess.ID] = &clientHealthRun{class: ClientHealthDecode, since: time.Now().Add(-time.Minute)}
	coord.health.mu.Unlock()
	coord.EvaluateClientHealth(ctx, sess.ID, ClientHealthSample{Class: ClientHealthDecode, DeviceKey: "dev-1"})

	var n int
	if err := pool.QueryRow(ctx, `SELECT count(*) FROM user_device_profile_history`).Scan(&n); err != nil {
		t.Fatalf("count history: %v", err)
	}
	if n != 0 {
		t.Fatalf("a session not at its rung's size must record nothing, got %d rows", n)
	}
}

// TestLegacyFailBansTheSameRungsEverywhere — a pre-UI-P4 (launch profile, codec)
// fail bans that chain's rungs of the codec in eligibility AND in clamp 4 on any
// chain that shares one of those rungs (review F2b).
func TestLegacyFailBansTheSameRungsEverywhere(t *testing.T) {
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
	fails, err := store.ProfileFailures(ctx, s.userID, "dev-1")
	if err != nil {
		t.Fatalf("profile failures: %v", err)
	}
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
			fails, err := store.ProfileFailures(ctx, s.userID, "dev-1")
			if err != nil {
				t.Fatalf("profile failures: %v", err)
			}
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

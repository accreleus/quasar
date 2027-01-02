package session

// cert_history_loop_db_test.go — PR #1743 round-2 review: a pass clears only the
// rung that played (R1), the cert cap's hop honours the explicit-codec history
// gate (R2), and a re-codeced rung starts clean (R4). Real launches through
// LaunchByProfile, so the dispatched rung is what a client would get.

import (
	"context"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"
)

// launchRung launches profileID as userID and returns the session, failing the
// test on a launch error. codec "" is Auto.
func launchRung(t *testing.T, coord *Coordinator, userID, appID, profileID, codec string, admin bool) Session {
	t.Helper()
	lp := LaunchParams{AppID: appID, ProfileID: profileID, IsAdmin: admin}
	if codec != "" {
		lp.Override.Codec = &codec
	}
	res, err := coord.LaunchByProfile(context.Background(), userID, lp)
	if err != nil {
		t.Fatalf("launch %s (codec %q, admin %v): %v", profileID, codec, admin, err)
	}
	return res.Session
}

// assertRung checks the session streams rungID at the rung's own dimensions.
func assertRung(t *testing.T, store *Store, sess Session, rungID string, w, h, fps int32) {
	t.Helper()
	if got := deref(sess.StreamProfileID); got != rungID || sess.Width != w || sess.Height != h || sess.FPS != fps {
		t.Fatalf("dispatched %s at %dx%d@%d, want %s at %dx%d@%d",
			got, sess.Width, sess.Height, sess.FPS, rungID, w, h, fps)
	}
}

// smoothPass drives the session to running and through a sustained smooth run.
func smoothPass(t *testing.T, coord *Coordinator, pool *pgxpool.Pool, sessionID, deviceKey string) {
	t.Helper()
	if _, err := pool.Exec(context.Background(), `UPDATE sessions SET state = 'running' WHERE id::text = $1`, sessionID); err != nil {
		t.Fatalf("run session: %v", err)
	}
	seedClientRun(t, coord, sessionID, clientHealthRun{class: ClientHealthSmooth, since: time.Now().Add(-time.Minute), last: time.Now()})
	coord.EvaluateClientHealth(context.Background(), sessionID, ClientHealthSample{Class: ClientHealthSmooth, DeviceKey: deviceKey})
	stopSessionRow(t, pool, sessionID)
}

// TestLowerSameCodecPassKeepsTheHigherFail (R1): 4k60-av1 fails; clamp 4 falls
// to 1440p60-av1, which plays smooth. That pass must not unban 4k60-av1, or the
// next launch tries it again and loops. An admin retest on the failed rung
// itself does clear it.
func TestLowerSameCodecPassKeepsTheHigherFail(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	userID, appID, hostID := seed1080pApp(t, pool)
	store := NewStore(pool)
	coord := newTestCoordinator(t, store, newFakeDispatcher(true), testLogger())
	ctx := context.Background()

	setHostCodecs(t, pool, hostID, `["h264","av1"]`)
	upsertCodecProbe(t, pool, userID, false, true)
	seedChain(t, pool, "uhd", []chainRung{
		{id: "uhd-av1-2160", codec: "av1", w: 3840, h: 2160},
		{id: "uhd-av1-1440", codec: "av1", w: 2560, h: 1440},
		{id: "uhd-h264", codec: "h264", w: 1920, h: 1080},
	})
	if err := store.RecordProfileOutcome(ctx, userID, "codec-device", "uhd-av1-2160", "av1", outcomeFail, strptr("decode_degrading")); err != nil {
		t.Fatalf("record fail: %v", err)
	}

	sess := launchRung(t, coord, userID, appID, "uhd", "", false)
	assertRung(t, store, sess, "uhd-av1-1440", 2560, 1440, 60)
	smoothPass(t, coord, pool, sess.ID, "codec-device")
	if banned := mustRungFailures(t, store, userID, "codec-device", mustGetLaunchProfile(t, store, "uhd")); !banned["uhd-av1-2160"] {
		t.Fatalf("the 1440p AV1 pass cleared the 4K AV1 fail: %v", banned)
	}
	assertRung(t, store, launchRung(t, coord, userID, appID, "uhd", "", false), "uhd-av1-1440", 2560, 1440, 60)

	// The forced retest: an admin launch with the codec takes the first AV1 rung
	// (clamp 0), and its pass is evidence for that rung.
	retest := launchRung(t, coord, userID, appID, "uhd", "av1", true)
	assertRung(t, store, retest, "uhd-av1-2160", 3840, 2160, 60)
	smoothPass(t, coord, pool, retest.ID, "codec-device")
	if banned := mustRungFailures(t, store, userID, "codec-device", mustGetLaunchProfile(t, store, "uhd")); len(banned) != 0 {
		t.Fatalf("a pass on the failed rung must clear it, still banned %v", banned)
	}
	assertRung(t, store, launchRung(t, coord, userID, appID, "uhd", "", false), "uhd-av1-2160", 3840, 2160, 60)
}

// TestCertCapHopHonoursTheCodecGate (R2): an explicit HEVC launch of 1440p120 is
// approved on 1440p120-hevc; an unsafe cert caps it to the 1440p60 chain, whose
// first HEVC rung this device failed. The hop takes the next unfailed HEVC rung,
// or, with none, keeps the approved rung.
func TestCertCapHopHonoursTheCodecGate(t *testing.T) {
	t.Parallel()
	cases := []struct {
		name  string
		lower []chainRung
		want  string
		w, h  int32
		fps   int32
	}{
		{
			name: "next unfailed rung of the codec",
			lower: []chainRung{
				{id: "cap-1440-hevc", codec: "hevc", w: 2560, h: 1440},
				{id: "cap-1080-hevc", codec: "hevc", w: 1920, h: 1080},
				{id: "cap-1080-h264", codec: "h264", w: 1920, h: 1080},
			},
			want: "cap-1080-hevc", w: 1920, h: 1080, fps: 60,
		},
		{
			name: "no unfailed rung keeps the approved one",
			lower: []chainRung{
				{id: "cap-1440-hevc", codec: "hevc", w: 2560, h: 1440},
				{id: "cap-1080-h264", codec: "h264", w: 1920, h: 1080},
			},
			want: "cap-hi-hevc", w: 2560, h: 1440, fps: 120,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			pool := testDB(t)
			userID, appID, hostID := seed1080pApp(t, pool)
			store := NewStore(pool)
			coord := newTestCoordinator(t, store, newFakeDispatcher(true), testLogger())
			ctx := context.Background()

			setHostCodecs(t, pool, hostID, `["h264","h265"]`)
			upsertCodecProbe(t, pool, userID, true, false)
			for _, id := range []string{"1440p120", "1440p60"} {
				if _, err := pool.Exec(ctx, `DELETE FROM launch_profile_rungs WHERE launch_profile_id = $1`, id); err != nil {
					t.Fatalf("clear %s: %v", id, err)
				}
			}
			seedChain(t, pool, "1440p120", []chainRung{
				{id: "cap-hi-hevc", codec: "hevc", w: 2560, h: 1440, fps: 120},
				{id: "cap-hi-h264", codec: "h264", w: 1920, h: 1080},
			})
			seedChain(t, pool, "1440p60", tc.lower)
			if err := store.RecordProfileOutcome(ctx, userID, "codec-device", "cap-1440-hevc", "h265", outcomeFail, strptr("decode_degrading")); err != nil {
				t.Fatalf("record fail: %v", err)
			}
			cert := certSeedRow(hostID, 0, "vulkan", "1440p120", "cap-hi-hevc", 12000, VerdictUnsafe)
			cert.Width, cert.Height, cert.FPS = 2560, 1440, 120
			must(t, store.UpsertEncoderCert(ctx, cert))

			assertRung(t, store, launchRung(t, coord, userID, appID, "1440p120", "h265", false), tc.want, tc.w, tc.h, tc.fps)
		})
	}
}

// TestRecodedRungStartsClean (R4): a decode fail on a rung counts only while the
// rung still carries the codec that failed. An admin re-codecing the rung to
// HEVC makes a different encode, which must not inherit the H.264 ban.
func TestRecodedRungStartsClean(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	store, _, _ := newCoord(t, pool)
	s := seed(t, pool, 4)
	ctx := context.Background()

	seedChain(t, pool, "recode", []chainRung{
		{id: "recode-top", codec: "h264", w: 2560, h: 1440},
		{id: "recode-h264", codec: "h264", w: 1920, h: 1080},
	})
	if err := store.RecordProfileOutcome(ctx, s.userID, "dev-1", "recode-top", "h264", outcomeFail, strptr("decode_degrading")); err != nil {
		t.Fatalf("record fail: %v", err)
	}
	if fails := mustProfileFailures(t, store, s.userID, "dev-1"); !fails["recode-top"] {
		t.Fatalf("the h264 fail must ban the h264 rung, got %v", fails)
	}
	if _, err := pool.Exec(ctx, `UPDATE stream_profiles SET codec = 'hevc' WHERE id = 'recode-top'`); err != nil {
		t.Fatalf("recode rung: %v", err)
	}
	if fails := mustProfileFailures(t, store, s.userID, "dev-1"); fails["recode-top"] {
		t.Fatalf("an h264 fail must not ban the rung once it encodes hevc, got %v", fails)
	}
	if banned := mustRungFailures(t, store, s.userID, "dev-1", mustGetLaunchProfile(t, store, "recode")); banned["recode-top"] {
		t.Fatalf("clamp 4 must not ban the recoded rung, got %v", banned)
	}
}

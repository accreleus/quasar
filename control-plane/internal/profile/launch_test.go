package profile

import "testing"

// launch_test.go — the UI-P4 launch-profile evaluation: the eligible-if-ANY
// inversion, its top-rung-ineligible counterweight, and the nominal block.
//
// NOTE ON WHAT MOVED. The catalog-shape assertions that used to live in
// profile_test.go (every profile has positive geometry, an ABR floor below
// nominal, MinDecodeHeight == Height, H.264 preferred, 720p30 not user-facing,
// …) tested a Go literal that no longer exists. They now test the SEEDED
// DATABASE ROWS instead — see TestSeededLadderShape in
// internal/session/launch_profiles_db_test.go, which is the real data those
// assertions were always about.

func rungAt(height, minDecode int32, codec Codec, id string) Profile {
	return Profile{
		ID: id, DisplayName: id, Codec: codec,
		Width: height * 16 / 9, Height: height, FPS: 60,
		H264Profile:                   "high",
		NominalBitrateKbps:            height * 10,
		MinOfferBandwidthKbps:         height * 12,
		RecommendedOfferBandwidthKbps: height * 15,
		HeadroomFactor:                1.5,
		ABRFloorKbps:                  height * 3,
		MinDecodeHeight:               minDecode,
		HighRefreshDisplay:            DisplayNone,
		BrowserClient:                 BrowserRecommended,
		Playout0Ms:                    50,
		Visibility:                    VisibilityInternal,
	}
}

// chain is "High": AV1 1440p, then H.264 1080p as the floor.
func chain() LaunchProfile {
	return LaunchProfile{
		ID: "high", DisplayName: "High", Visibility: VisibilityUser, SortOrder: 10,
		Rungs: []Profile{
			rungAt(1440, 1440, CodecAV1, "1440p60-av1"),
			rungAt(1080, 1080, CodecH264, "1080p60-h264"),
		},
	}
}

// TestEligibleIfAnyRungIs is the recorded behaviour INVERSION: a 1440p chain no
// longer vanishes for a client that cannot decode 1440p — it is offered and
// resolves to its H.264 1080p floor rung.
func TestEligibleIfAnyRungIs(t *testing.T) {
	in := EvalInput{Probe: &Probe{BandwidthKbps: 500000, RTTMs: 5, MaxDecodeHeight: 1080}}
	pe := EvaluateLaunchProfile(chain(), in)

	if pe.Rungs[0].Eligibility != EligibilityIneligible {
		t.Fatalf("top rung = %s, want ineligible (1440 > 1080 decode ceiling)", pe.Rungs[0].Eligibility)
	}
	if pe.Rungs[1].Eligibility != EligibilityEligible {
		t.Fatalf("floor rung = %s (%+v), want eligible", pe.Rungs[1].Eligibility, pe.Rungs[1].Reasons)
	}
	// Pre-UI-P4 this whole entry would have been ineligible and hidden.
	if pe.Eligibility == EligibilityIneligible {
		t.Errorf("launch profile = ineligible; the inversion requires it be offered via its floor rung")
	}
}

// TestTopRungIneligibleIsRiskyNotEligible is the counterweight to the inversion:
// without it, a "1440p" chain that always streams 1080p could become the
// recommendation.
func TestTopRungIneligibleIsRiskyNotEligible(t *testing.T) {
	in := EvalInput{Probe: &Probe{BandwidthKbps: 500000, RTTMs: 5, MaxDecodeHeight: 1080}}
	pe := EvaluateLaunchProfile(chain(), in)
	if pe.Eligibility != EligibilityRisky {
		t.Fatalf("launch profile = %s, want risky (top rung falls through)", pe.Eligibility)
	}
	if !hasReason(pe, ReasonDecodeHeightTooLow) {
		t.Errorf("expected the top rung's decode_height_too_low reason to be carried up, got %+v", pe.Reasons)
	}

	// A second, fully-eligible chain must win the recommendation. (With `high` as
	// the ONLY entry the answer would be `high` regardless — recommend()'s
	// documented best-effort fallback when nothing is fully eligible, which is
	// pre-existing behaviour and not what this test is about.)
	balanced := LaunchProfile{
		ID: "balanced", DisplayName: "Balanced", Visibility: VisibilityUser, SortOrder: 20,
		Rungs: []Profile{rungAt(1080, 1080, CodecH264, "1080p60-h264")},
	}
	ev := EvaluateLaunchProfiles([]LaunchProfile{chain(), balanced}, in)
	if ev.RecommendedID != "balanced" {
		t.Errorf("RecommendedID = %q, want balanced; recommend() must pick only fully-eligible entries", ev.RecommendedID)
	}
	if ev.Confidence != ConfidenceHigh {
		t.Errorf("Confidence = %q, want high (fresh probe, a fully-eligible entry exists)", ev.Confidence)
	}
}

// TestAllRungsIneligibleIsIneligible: when nothing in the chain is launchable,
// the chain is ineligible.
func TestAllRungsIneligibleIsIneligible(t *testing.T) {
	in := EvalInput{Probe: &Probe{BandwidthKbps: 500000, RTTMs: 5, MaxDecodeHeight: 480}}
	pe := EvaluateLaunchProfile(chain(), in)
	if pe.Eligibility != EligibilityIneligible {
		t.Fatalf("launch profile = %s, want ineligible (no rung survives a 480 decoder)", pe.Eligibility)
	}
}

// TestTopRungEligibleIsEligible: the happy path keeps the pre-UI-P4 verdict.
func TestTopRungEligibleIsEligible(t *testing.T) {
	in := EvalInput{Probe: &Probe{BandwidthKbps: 500000, RTTMs: 5, MaxDecodeHeight: 2160}}
	pe := EvaluateLaunchProfile(chain(), in)
	if pe.Eligibility != EligibilityEligible {
		t.Fatalf("launch profile = %s (%+v), want eligible", pe.Eligibility, pe.Reasons)
	}
}

// TestNominalEchoesTopRung: `nominal` is the TOP rung's numbers, advertised and
// not resolved.
func TestNominalEchoesTopRung(t *testing.T) {
	pe := EvaluateLaunchProfile(chain(), EvalInput{})
	top := chain().Rungs[0]
	want := Nominal{Width: top.Width, Height: top.Height, FPS: top.FPS, BitrateKbps: top.NominalBitrateKbps}
	if pe.Nominal != want {
		t.Errorf("nominal = %+v, want the top rung's %+v", pe.Nominal, want)
	}
}

// TestLaunchProfileLevelHistoricalFailureBlocksTheChain: a PRESENTATION-side
// failure is recorded at launch-profile grain and is codec- and
// resolution-independent, so it hard-fails the whole chain.
func TestLaunchProfileLevelHistoricalFailureBlocksTheChain(t *testing.T) {
	in := EvalInput{
		Probe:              &Probe{BandwidthKbps: 500000, RTTMs: 5, MaxDecodeHeight: 2160},
		HistoricalFailures: map[string]bool{"high": true},
	}
	pe := EvaluateLaunchProfile(chain(), in)
	if pe.Eligibility != EligibilityIneligible {
		t.Fatalf("launch profile = %s, want ineligible on a launch-profile-level failure", pe.Eligibility)
	}
	if !hasReason(pe, ReasonHistoricalClientPerfFailed) {
		t.Errorf("missing historical_client_performance_failed, got %+v", pe.Reasons)
	}
}

// TestPresentationRetryDueIsRiskyNeverRecommended (#1830): a retry-due chain can
// be launched, says why it is risky, and loses the recommendation. It lifts no
// other hard verdict.
func TestPresentationRetryDueIsRiskyNeverRecommended(t *testing.T) {
	in := EvalInput{Probe: &Probe{BandwidthKbps: 500000, RTTMs: 5, MaxDecodeHeight: 2160}}
	clean := evaluate(in)
	id := clean.RecommendedID
	in.HistoricalRetryDue = map[string]bool{id: true}
	ev := evaluate(in)
	pe := evalByID(t, ev, id)
	if pe.Eligibility != EligibilityRisky || len(pe.Reasons) == 0 || pe.Reasons[0].Code != ReasonHistoricalClientPerfFailed {
		t.Errorf("%s = %s %+v, want risky with historical_client_performance_failed first", id, pe.Eligibility, pe.Reasons)
	}
	if ev.RecommendedID == id {
		t.Errorf("retry-due %s is still recommended", id)
	}

	in = EvalInput{
		Probe:              &Probe{BandwidthKbps: 500000, RTTMs: 5, MaxDecodeHeight: 480},
		HistoricalRetryDue: map[string]bool{"high": true},
	}
	if got := EvaluateLaunchProfile(chain(), in); got.Eligibility != EligibilityIneligible {
		t.Errorf("retry-due chain with no launchable rung = %s, want ineligible", got.Eligibility)
	}
}

// TestRungLevelHistoricalFailureIsPerCodec: a decode failure recorded on one
// codec's rung blocks that rung in every chain that lists it, and nothing else.
// The case that motivated it: an Apple TV failed 1080p60-h264 once and was then
// refused 1080p60, 1440p60 and 4k60 outright, although it decodes HEVC in
// hardware. A device that decodes only H.264 is still refused.
func TestRungLevelHistoricalFailureIsPerCodec(t *testing.T) {
	floor := rungAt(1080, 1080, CodecH264, "1080p60-h264")
	chains := []LaunchProfile{
		{ID: "1080p60", Visibility: VisibilityUser, Rungs: []Profile{rungAt(1080, 1080, CodecHEVC, "1080p60-hevc"), floor}},
		{ID: "1440p60", Visibility: VisibilityUser, Rungs: []Profile{rungAt(1440, 1440, CodecHEVC, "1440p60-hevc"), floor}},
		{ID: "4k60", Visibility: VisibilityUser, Rungs: []Profile{rungAt(2160, 2160, CodecHEVC, "4k60-hevc"), floor}},
	}
	cases := []struct {
		name      string
		codecs    map[Codec]bool
		wantChain Eligibility
		wantHEVC  Eligibility
	}{
		{"hevc decoder keeps its hevc rungs", map[Codec]bool{CodecH264: true, CodecHEVC: true}, EligibilityEligible, EligibilityEligible},
		{"h264-only decoder is still refused", map[Codec]bool{CodecH264: true}, EligibilityIneligible, EligibilityIneligible},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			in := EvalInput{
				Probe:                  &Probe{BandwidthKbps: 500000, RTTMs: 5, MaxDecodeHeight: 2160, Codecs: tc.codecs},
				HistoricalRungFailures: map[string]bool{"1080p60-h264": true},
			}
			for _, lp := range chains {
				pe := EvaluateLaunchProfile(lp, in)
				if pe.Eligibility != tc.wantChain {
					t.Errorf("%s = %s (%+v), want %s", lp.ID, pe.Eligibility, pe.Reasons, tc.wantChain)
				}
				if got := pe.Rungs[0].Eligibility; got != tc.wantHEVC {
					t.Errorf("%s hevc rung = %s, want %s", lp.ID, got, tc.wantHEVC)
				}
				h264 := pe.Rungs[1]
				if h264.Eligibility != EligibilityIneligible || !rungHasReason(h264, ReasonHistoricalClientPerfFailed) {
					t.Errorf("%s h264 rung = %s %+v, want ineligible with historical_client_performance_failed",
						lp.ID, h264.Eligibility, h264.Reasons)
				}
			}
		})
	}
}

// TestProbelessChainRefusedWhenEveryH264RungFailed: with no fresh probe the
// launch dispatches only H.264, so a chain whose every H.264 rung failed would
// stream a failed rung as its floor. It is refused instead; one unfailed H.264
// rung keeps it offered, and a probed HEVC device keeps it too.
func TestProbelessChainRefusedWhenEveryH264RungFailed(t *testing.T) {
	lp := LaunchProfile{ID: "1080p60", Visibility: VisibilityUser, Rungs: []Profile{
		rungAt(1080, 1080, CodecHEVC, "1080p60-hevc"), rungAt(1080, 1080, CodecH264, "1080p60-h264"),
	}}
	failed := map[string]bool{"1080p60-h264": true}
	if got := EvaluateLaunchProfile(lp, EvalInput{HistoricalRungFailures: failed}); got.Eligibility != EligibilityIneligible {
		t.Errorf("probe-less, h264 failed = %s, want ineligible", got.Eligibility)
	}
	if got := EvaluateLaunchProfile(lp, EvalInput{}); got.Eligibility == EligibilityIneligible {
		t.Errorf("probe-less, no history = ineligible, want offered")
	}
	probed := &Probe{Codecs: map[Codec]bool{CodecH264: true, CodecHEVC: true}}
	if got := EvaluateLaunchProfile(lp, EvalInput{Probe: probed, HistoricalRungFailures: failed}); got.Eligibility == EligibilityIneligible {
		t.Errorf("hevc probe, h264 failed = ineligible, want offered through hevc")
	}
}

// TestChainAndRungFailuresSharingAnIDStayApart (review R4): a presentation fail
// on a launch profile does not ban a rung that happens to carry the same id, and
// a rung's decode fail does not ban a chain of that id.
func TestChainAndRungFailuresSharingAnIDStayApart(t *testing.T) {
	probe := &Probe{BandwidthKbps: 500000, RTTMs: 5, MaxDecodeHeight: 2160,
		Codecs: map[Codec]bool{CodecH264: true, CodecAV1: true}}
	lp := LaunchProfile{ID: "1440p60-av1", Visibility: VisibilityUser, Rungs: []Profile{
		rungAt(1440, 1440, CodecAV1, "1440p60-av1"), rungAt(1080, 1080, CodecH264, "1080p60-h264"),
	}}

	pe := EvaluateLaunchProfile(chain(), EvalInput{Probe: probe, HistoricalFailures: map[string]bool{"1440p60-av1": true}})
	if pe.Eligibility != EligibilityEligible || pe.Rungs[0].Eligibility != EligibilityEligible {
		t.Errorf("chain-level fail on id 1440p60-av1 banned the rung: chain %s, rung %s", pe.Eligibility, pe.Rungs[0].Eligibility)
	}
	pe = EvaluateLaunchProfile(lp, EvalInput{Probe: probe, HistoricalRungFailures: map[string]bool{"1440p60-av1": true}})
	if pe.Eligibility != EligibilityRisky || pe.Rungs[0].Eligibility != EligibilityIneligible {
		t.Errorf("rung fail on id 1440p60-av1: chain %s (want risky, not refused), rung %s (want ineligible)",
			pe.Eligibility, pe.Rungs[0].Eligibility)
	}
}

func rungHasReason(r RungEval, code ReasonCode) bool {
	for _, x := range r.Reasons {
		if x.Code == code {
			return true
		}
	}
	return false
}

// TestNonUserFacingChainsAreNeverReturned: debug/internal launch profiles are
// never offered, exactly as before.
func TestNonUserFacingChainsAreNeverReturned(t *testing.T) {
	debug := chain()
	debug.ID, debug.Visibility = "debug-chain", VisibilityDebug
	ev := EvaluateLaunchProfiles([]LaunchProfile{chain(), debug}, EvalInput{})
	for _, pe := range ev.Profiles {
		if pe.LaunchProfile.ID == "debug-chain" {
			t.Error("a debug launch profile leaked into the evaluation")
		}
	}
}

// TestEmptyChainIsIneligible: a rung-less chain cannot dispatch anything, so it
// is never offered. Write-time validation and the 0036 fan-out both make this
// unreachable; the engine is defensive rather than optimistic.
func TestEmptyChainIsIneligible(t *testing.T) {
	empty := LaunchProfile{ID: "empty", DisplayName: "Empty", Visibility: VisibilityUser}
	pe := EvaluateLaunchProfile(empty, EvalInput{})
	if pe.Eligibility != EligibilityIneligible {
		t.Errorf("empty chain = %s, want ineligible", pe.Eligibility)
	}
}

// TestRungCodecGate: a rung whose codec the client cannot decode is ineligible,
// and the chain falls through to the next one.
func TestRungCodecGate(t *testing.T) {
	in := EvalInput{Probe: &Probe{
		BandwidthKbps: 500000, RTTMs: 5, MaxDecodeHeight: 2160,
		Codecs: map[Codec]bool{CodecH264: true, CodecAV1: false},
	}}
	pe := EvaluateLaunchProfile(chain(), in)
	if pe.Rungs[0].Eligibility != EligibilityIneligible || !hasReason(pe.Rungs[0], ReasonCodecNotSupported) {
		t.Fatalf("av1 rung = %s (%+v), want ineligible/codec_not_supported", pe.Rungs[0].Eligibility, pe.Rungs[0].Reasons)
	}
	if pe.Rungs[1].Eligibility != EligibilityEligible {
		t.Fatalf("h264 floor rung = %s, want eligible", pe.Rungs[1].Eligibility)
	}
	if pe.Eligibility != EligibilityRisky {
		t.Errorf("chain = %s, want risky (falls through to the floor)", pe.Eligibility)
	}
}

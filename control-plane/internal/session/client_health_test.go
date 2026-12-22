package session

import (
	"encoding/json"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/telemetry"
)

// AS10-11 — the pure client-health consumption state machine. The browser
// classifies; this maps the class into the health machine + cert outcomes, with
// network precedence, the hidden guard, and sustained-run gating.

func TestClientHealth_NetworkStateWins(t *testing.T) {
	now := time.Now()
	// Even a sustained decode-degrading run is suppressed while network-degraded.
	for _, st := range []HealthState{HealthNetworkDegrading, HealthABRAtFloor, HealthUnsustainable, HealthFailed} {
		run := &clientHealthRun{class: ClientHealthDecode, since: now.Add(-time.Minute)}
		d := evaluateClientHealthSample(st, run, ClientHealthDecode, now)
		if d.Run != nil || d.SetState != "" || d.RecordFail != "" {
			t.Fatalf("state %s: network must win (got %+v)", st, d)
		}
	}
}

func TestClientHealth_HiddenNeverFails(t *testing.T) {
	now := time.Now()
	// A long-standing degraded run, then a backgrounded sample → run cleared, no
	// state, no fail recorded. This is the #1 false-positive guard.
	run := &clientHealthRun{class: ClientHealthPresentation, since: now.Add(-time.Hour)}
	d := evaluateClientHealthSample(HealthHealthy, run, ClientHealthBackgrounded, now)
	if d.Run != nil {
		t.Error("hidden must clear the run")
	}
	if d.SetState != "" || d.RecordFail != "" {
		t.Fatalf("hidden must not flip state or record a fail: %+v", d)
	}
}

func TestClientHealth_SustainedDecodeFails(t *testing.T) {
	now := time.Now()
	// A fresh decode-degrading sample starts a run but does NOT act yet.
	d := evaluateClientHealthSample(HealthHealthy, nil, ClientHealthDecode, now)
	if d.SetState != "" || d.RecordFail != "" {
		t.Fatalf("first degraded sample must not act: %+v", d)
	}
	if d.Run == nil || d.Run.class != ClientHealthDecode {
		t.Fatalf("run not started: %+v", d.Run)
	}

	// After the sustain window, it flips state and records a fail.
	run := &clientHealthRun{class: ClientHealthDecode, since: now.Add(-clientDegradeSustainFor - time.Second)}
	d = evaluateClientHealthSample(HealthHealthy, run, ClientHealthDecode, now)
	if d.SetState != HealthClientDecodeDegrading {
		t.Fatalf("sustained decode: got state %q want client_decode_degrading", d.SetState)
	}
	if d.RecordFail != ClientHealthDecode {
		t.Fatalf("sustained decode: got record-fail %q want %q", d.RecordFail, ClientHealthDecode)
	}
}

func TestClientHealth_UnsupportedMapsToDecodeState(t *testing.T) {
	now := time.Now()
	run := &clientHealthRun{class: ClientHealthUnsupported, since: now.Add(-clientDegradeSustainFor - time.Second)}
	d := evaluateClientHealthSample(HealthHealthy, run, ClientHealthUnsupported, now)
	if d.SetState != HealthClientDecodeDegrading {
		t.Fatalf("unsupported should map to client_decode_degrading, got %q", d.SetState)
	}
	if d.RecordFail != ClientHealthUnsupported {
		t.Fatalf("unsupported record-fail %q", d.RecordFail)
	}
}

func TestClientHealth_SustainedPresentationFails(t *testing.T) {
	now := time.Now()
	run := &clientHealthRun{class: ClientHealthPresentation, since: now.Add(-clientDegradeSustainFor - time.Second)}
	d := evaluateClientHealthSample(HealthHealthy, run, ClientHealthPresentation, now)
	if d.SetState != HealthClientPresentationDegrading {
		t.Fatalf("got state %q want client_presentation_degrading", d.SetState)
	}
}

func TestClientHealth_SustainedSmoothRecovers(t *testing.T) {
	now := time.Now()
	// A sustained smooth run while in a client-degraded state → clear to healthy AND
	// certify a pass (latest-outcome-wins clears a prior fail).
	run := &clientHealthRun{class: ClientHealthSmooth, since: now.Add(-clientSmoothSustainFor - time.Second), last: now}
	d := evaluateClientHealthSample(HealthClientDecodeDegrading, run, ClientHealthSmooth, now)
	if !d.ClearToHealthy {
		t.Error("sustained smooth from a client-degraded state must clear to healthy")
	}
	if !d.RecordPass {
		t.Error("sustained smooth must certify a pass")
	}
	if d.RecordFail != "" {
		t.Error("smooth must not record a fail")
	}
}

func TestClientHealth_TransientDoesNotFlip(t *testing.T) {
	now := time.Now()
	// Decode-degrading then smooth before the sustain window → run resets, no fail.
	run := &clientHealthRun{class: ClientHealthDecode, since: now.Add(-5 * time.Second)}
	d := evaluateClientHealthSample(HealthHealthy, run, ClientHealthSmooth, now)
	if d.RecordFail != "" || d.SetState != "" {
		t.Fatalf("a switch to smooth must not fail/flip: %+v", d)
	}
	// The new smooth run is too young to certify a pass yet.
	if d.RecordPass {
		t.Error("young smooth run must not certify a pass yet")
	}
}

// TestCertFailCodec — 0032 codec scoping: decode-side classes indict the
// session codec; presentation is profile-level; unknown classes are profile-level.
func TestCertFailCodec(t *testing.T) {
	cases := []struct {
		class, sessionCodec, want string
	}{
		{ClientHealthUnsupported, "h265", "h265"}, // the gpu-test 2026-07-24 case
		{ClientHealthUnsupported, "h264", "h264"}, // floor fail — blocks the h264 rung only
		{ClientHealthDecode, "av1", "av1"},        // slow software AV1 decode is codec-specific
		{ClientHealthPresentation, "h265", ""},    // display-side: genuinely profile-level
		{"future_class", "h265", ""},
	}
	for _, c := range cases {
		if got := certFailCodec(c.class, c.sessionCodec); got != c.want {
			t.Errorf("certFailCodec(%q, %q) = %q, want %q", c.class, c.sessionCodec, got, c.want)
		}
	}
}

// TestClientHealth_SmoothGapRestartsTheRun: a pass needs consecutive samples. A
// smooth run whose previous sample is older than the gap bound starts over.
func TestClientHealth_SmoothGapRestartsTheRun(t *testing.T) {
	now := time.Now()
	run := &clientHealthRun{class: ClientHealthSmooth, since: now.Add(-time.Minute), last: now.Add(-clientSmoothMaxGap - time.Second)}
	d := evaluateClientHealthSample(HealthHealthy, run, ClientHealthSmooth, now)
	if d.RecordPass {
		t.Fatal("a smooth run with a gap over the bound must not certify a pass")
	}
	if d.Run == nil || !d.Run.since.Equal(now) {
		t.Fatalf("run = %+v, want a fresh run starting now", d.Run)
	}
}

// TestMixedHealthBreaksTheBatch (review R7): any sample whose class or visibility
// differs from the last one is a break inside the batch, not only the last.
func TestMixedHealthBreaksTheBatch(t *testing.T) {
	smooth := statSample{ClientHealth: ClientHealthSmooth, Metrics: json.RawMessage(`{}`)}
	hidden := statSample{ClientHealth: ClientHealthSmooth, Metrics: json.RawMessage(`{"is_hidden":true}`)}
	decode := statSample{ClientHealth: ClientHealthDecode, Metrics: json.RawMessage(`{}`)}
	cases := []struct {
		name    string
		samples []statSample
		want    bool
	}{
		{"empty", nil, false},
		{"one sample", []statSample{smooth}, false},
		{"all smooth", []statSample{smooth, smooth, smooth}, false},
		{"degraded in the middle", []statSample{smooth, decode, smooth}, true},
		{"hidden in the middle", []statSample{smooth, hidden, smooth}, true},
		{"unclassified first", []statSample{{Metrics: json.RawMessage(`{}`)}, smooth}, true},
	}
	for _, tc := range cases {
		if got := mixedHealth(tc.samples); got != tc.want {
			t.Errorf("%s: mixedHealth = %v, want %v", tc.name, got, tc.want)
		}
	}
}

func TestHostShortSuppressesPresentationFail_ShortSample(t *testing.T) {
	cases := []struct {
		name        string
		samples     []telemetry.Sample
		launchedFPS int32
		wantLowest  float64
	}{
		{
			name: "one short source_fps among healthy samples",
			samples: []telemetry.Sample{
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":60,"source_fps":60}`)},
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":60,"source_fps":40}`)},
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":59.5,"source_fps":59.8}`)},
			},
			launchedFPS: 60,
			wantLowest:  40,
		},
		{
			name: "one short encoder fps with healthy source_fps",
			samples: []telemetry.Sample{
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":60,"source_fps":60}`)},
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":40,"source_fps":60}`)},
			},
			launchedFPS: 60,
			wantLowest:  40,
		},
		{
			name: "unmeasured source with a short encoder still suppresses",
			samples: []telemetry.Sample{
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":40,"source_fps":0}`)},
			},
			launchedFPS: 60,
			wantLowest:  40,
		},
		{
			name: "stalled encoder at 0 fps is not treated as absent",
			samples: []telemetry.Sample{
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":0,"source_fps":60}`)},
			},
			launchedFPS: 60,
			wantLowest:  0,
		},
		{
			name: "returns lowest across multiple short samples",
			samples: []telemetry.Sample{
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":45,"source_fps":50}`)},
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":35,"source_fps":4}`)},
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":20,"source_fps":25}`)},
			},
			launchedFPS: 60,
			wantLowest:  4,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			suppress, lowest := hostShortSuppressesPresentationFail(tc.samples, tc.launchedFPS)
			if !suppress {
				t.Fatalf("suppress = false, want true (lowest=%v)", lowest)
			}
			if lowest != tc.wantLowest {
				t.Fatalf("lowest = %v, want %v", lowest, tc.wantLowest)
			}
		})
	}
}

func TestHostShortSuppressesPresentationFail_HealthyWindowRecords(t *testing.T) {
	cases := []struct {
		name        string
		samples     []telemetry.Sample
		launchedFPS int32
		wantLowest  float64
	}{
		{
			name: "at exact 0.9x threshold for 60 fps",
			samples: []telemetry.Sample{
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":60,"source_fps":54}`)},
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":54,"source_fps":60}`)},
			},
			launchedFPS: 60,
			wantLowest:  54,
		},
		{
			name: "at exact 0.9x threshold for 144 fps",
			samples: []telemetry.Sample{
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":129.6,"source_fps":144}`)},
			},
			launchedFPS: 144,
			wantLowest:  129.6,
		},
		{
			name: "above threshold",
			samples: []telemetry.Sample{
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":59.8,"source_fps":59.9}`)},
				{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":60,"source_fps":60}`)},
			},
			launchedFPS: 60,
			wantLowest:  59.8,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			suppress, lowest := hostShortSuppressesPresentationFail(tc.samples, tc.launchedFPS)
			if suppress {
				t.Fatalf("suppress = true (lowest=%v), want false", lowest)
			}
			if lowest != tc.wantLowest {
				t.Fatalf("lowest = %v, want %v", lowest, tc.wantLowest)
			}
		})
	}
}

func TestHostShortSuppressesPresentationFail_NoSamplesRecords(t *testing.T) {
	cases := []struct {
		name    string
		samples []telemetry.Sample
	}{
		{"nil slice", nil},
		{"empty slice", []telemetry.Sample{}},
		{"samples without fps keys", []telemetry.Sample{
			{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"bitrate_kbps":8000}`)},
		}},
		{"source_fps 0 is not measured, encoder healthy", []telemetry.Sample{
			{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":60,"source_fps":0}`)},
		}},
		{"browser samples ignored", []telemetry.Sample{
			{Source: telemetry.SourceBrowser, Metrics: json.RawMessage(`{"fps":4,"source_fps":4}`)},
		}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			suppress, lowest := hostShortSuppressesPresentationFail(tc.samples, 60)
			if suppress {
				t.Fatalf("suppress = true (lowest=%v), want false", lowest)
			}
		})
	}
}

func TestHostShortSuppressesPresentationFail_UnknownLaunchedFPSRecords(t *testing.T) {
	short := []telemetry.Sample{
		{Source: telemetry.SourceAgent, Metrics: json.RawMessage(`{"fps":4,"source_fps":4}`)},
	}
	for _, fps := range []int32{0, -60} {
		suppress, lowest := hostShortSuppressesPresentationFail(short, fps)
		if suppress {
			t.Fatalf("launchedFPS=%d: suppress = true (lowest=%v), want false", fps, lowest)
		}
	}
}

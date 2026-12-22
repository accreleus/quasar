package session

import (
	"encoding/json"
	"math"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/telemetry"
)

// Control-plane consumption of the browser-classified client health (#207). The
// browser is the single classifier (web/src/lib/clientHealth.ts); the server maps
// its reported class into the health machine's client_* states.
//
// Invariants:
//   - Client health NEVER drives server ABR. It feeds only the health state,
//     admin diagnostics and the profile-certification history — there is no path
//     from here to the encoder bitrate or the ABR governor.
//   - Network states win. A client_* state is set only when the session is not
//     already network-degraded or unsustainable.
//   - A hidden or backgrounded tab is NEVER a failure and never flips state: the
//     server treats it as no client signal and clears the run.
//
// The sustained run mirrors the below-floor run: a single degraded sample is not
// acted on, and a sustained smooth run certifies a pass (latest-outcome-wins).
// A pass is the client's own report of decode health, not a server measurement:
// it says the browser classified 30 s of consecutive playback samples smooth.

// The browser-reported classes; must match clientHealth.ts.
const (
	ClientHealthSmooth       = "smooth"
	ClientHealthDecode       = "decode_degrading"
	ClientHealthPresentation = "presentation_degrading"
	ClientHealthBackgrounded = "backgrounded_or_hidden"
	ClientHealthUnsupported  = "client_unsupported"
)

// Sustained-run thresholds. A browser posts on a ~5 s cadence (telemetry.ts), so
// these windows span several samples and a transient hiccup never flips state or
// records a cert failure.
const (
	clientDegradeSustainFor = 20 * time.Second // degraded ⇒ flip state + record a fail
	clientSmoothSustainFor  = 30 * time.Second // smooth ⇒ certify a pass
	// clientSmoothMaxGap is the longest silence a smooth run survives: three
	// posting cadences. Longer, and the window restarts, so a pass is built from
	// consecutive samples rather than two smooth posts minutes apart.
	clientSmoothMaxGap = 15 * time.Second
)

// clientHealthRun is one session's in-memory degradation/recovery run; since
// marks the first sample of the current class, last the latest one.
type clientHealthRun struct {
	class string
	since time.Time
	last  time.Time
	// tuple is the stream the run was measured on; a different one restarts it.
	tuple streamTuple
}

// clientNetworkDegraded marks the states that take precedence over any client
// signal.
func clientNetworkDegraded(s HealthState) bool {
	switch s {
	case HealthNetworkDegrading, HealthABRAtFloor, HealthUnsustainable, HealthFailed:
		return true
	}
	return false
}

// clientHealthToState maps a degraded browser class to its health state.
// decode and unsupported both map to client_decode_degrading; there is no
// separate unsupported state. Returns ("", false) for smooth and backgrounded.
func clientHealthToState(class string) (HealthState, bool) {
	switch class {
	case ClientHealthDecode, ClientHealthUnsupported:
		return HealthClientDecodeDegrading, true
	case ClientHealthPresentation:
		return HealthClientPresentationDegrading, true
	}
	return "", false
}

// certFailCodec returns the codec a certification fail is recorded against
// (migration 0032). Decode-side classes indict the codec the session streamed,
// so the launch resolver skips that codec instead of eligibility hiding the
// whole profile. presentation_degrading is codec-independent and stays a
// profile-level (empty-codec) verdict. A codec='h264' fail blocks only the
// h264 rung it was recorded on (ProfileFailures), like any other codec.
func certFailCodec(class, sessionCodec string) string {
	switch class {
	case ClientHealthUnsupported, ClientHealthDecode:
		return sessionCodec
	}
	return ""
}

// clientDecision is what the coordinator applies after evaluating a sample.
type clientDecision struct {
	// Run is the sustained-run state for the next sample; nil clears it.
	Run *clientHealthRun
	// SetState, when non-empty, is a client_* health state to persist.
	SetState  HealthState
	SetReason string
	// ClearToHealthy: a sustained smooth run resets a client-degraded session.
	ClearToHealthy bool
	// RecordFail, when non-empty, is the failure class to write to cert history.
	RecordFail string
	// RecordPass: a sustained smooth run certifies a pass, clearing any prior
	// cert failure for this profile.
	RecordPass bool
}

// evaluateClientHealthSample is the pure state machine for one browser sample.
//
//   - A network/unsustainable state wins: no client transition, run cleared.
//   - backgrounded_or_hidden is no signal: run cleared, state left alone. This is
//     the hidden guard — never a fail, never a flip.
//   - smooth: once sustained, certify a pass and clear a client_* state.
//   - a degraded class: once sustained, set the mapped state and record a fail.
func evaluateClientHealthSample(current HealthState, run *clientHealthRun, class string, now time.Time) clientDecision {
	if clientNetworkDegraded(current) {
		return clientDecision{Run: nil}
	}
	if class == ClientHealthBackgrounded {
		return clientDecision{Run: nil}
	}

	if run == nil || run.class != class || (class == ClientHealthSmooth && now.Sub(run.last) > clientSmoothMaxGap) {
		run = &clientHealthRun{class: class, since: now}
	}
	run.last = now
	sustainedFor := now.Sub(run.since)

	if class == ClientHealthSmooth {
		d := clientDecision{Run: run}
		if sustainedFor >= clientSmoothSustainFor {
			d.RecordPass = true
			if current == HealthClientDecodeDegrading || current == HealthClientPresentationDegrading {
				d.ClearToHealthy = true
			}
		}
		return d
	}

	state, ok := clientHealthToState(class)
	if !ok {
		return clientDecision{Run: nil} // unknown class from a future browser
	}
	d := clientDecision{Run: run}
	if sustainedFor >= clientDegradeSustainFor {
		d.SetState = state
		d.SetReason = "client " + class
		d.RecordFail = class
	}
	return d
}

// hostShortFPSFloor is the fraction of launched fps (0.9) that every agent
// source_fps and fps sample in the sustained degradation window must meet
// before a presentation_degrading fail is attributed to the client (#1828).
// Kept as an integer ratio so 0.9 × launchedFPS avoids binary64 rounding error
// on standard refresh rates (e.g. 144 × 9 / 10 == 129.6 exact).
const (
	hostShortFPSFloorNum = 9
	hostShortFPSFloorDen = 10
)

type hostShortAgentMetrics struct {
	FPS       *float64 `json:"fps"`
	SourceFPS *float64 `json:"source_fps"`
}

// hostShortSuppressesPresentationFail decides, purely from the agent samples
// in the sustained degradation window and the session's launched fps, whether
// a presentation_degrading cert fail must be suppressed because the host was
// itself short of frames (#1828).
//
// Any agent sample whose source_fps (0 = not measured, ignored) or fps is below 0.9 × launchedFPS
// suppresses the write and returns the lowest fps observed across the window.
// Unknown/zero launchedFPS or a window with no usable agent samples does not
// suppress (record as today).
func hostShortSuppressesPresentationFail(samples []telemetry.Sample, launchedFPS int32) (suppress bool, lowestFPS float64) {
	if launchedFPS <= 0 || len(samples) == 0 {
		return false, 0
	}
	threshold := float64(launchedFPS) * hostShortFPSFloorNum / hostShortFPSFloorDen
	hasValue := false
	for _, s := range samples {
		if s.Source != "" && s.Source != telemetry.SourceAgent {
			continue
		}
		if len(s.Metrics) == 0 {
			continue
		}
		var m hostShortAgentMetrics
		if err := json.Unmarshal(s.Metrics, &m); err != nil {
			continue
		}
		// source_fps 0 means "not measured": the agent sends 0 when its compositor
		// has no app-commit counter (stage-metrics-no-surface-commits). A real
		// stall still shows as a low encoder fps. (On a host WITH the counter, a
		// fully frozen app also reads 0 here; the encoder fps then decides.)
		if m.SourceFPS != nil && *m.SourceFPS == 0 {
			m.SourceFPS = nil
		}
		for _, p := range []*float64{m.SourceFPS, m.FPS} {
			if p == nil || math.IsNaN(*p) {
				continue
			}
			if !hasValue || *p < lowestFPS {
				lowestFPS = *p
				hasValue = true
			}
		}
	}
	if !hasValue {
		return false, 0
	}
	return lowestFPS < threshold, lowestFPS
}

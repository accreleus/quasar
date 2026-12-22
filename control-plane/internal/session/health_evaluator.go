// health_evaluator.go — stream and client health evaluation.
package session

import (
	"context"
	"fmt"
	"log/slog"
	"math"
	"sync"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/profile"
	"github.com/accreleus/quasar/control-plane/internal/telemetry"
)

// hostShortSampleLimit bounds the agent-metrics read used by the #1828
// host-short guard. At the 5 s heartbeat cadence, clientDegradeSustainFor
// (20 s) holds ~4 agent samples; 64 cover about 320 s, far more than the window.
const hostShortSampleLimit = 64

// healthEvaluator owns the server- and client-health run tracking and the
// health-state transitions they drive.
type healthEvaluator struct {
	store       *Store
	log         *slog.Logger
	failSession func(sessionID, reason string, detail *string) // = Coordinator.failSessionWithDetail

	// effectiveSize is the session's live external size (displayState), the launch
	// size until a resize or a ladder step moves it. nil: always the launch size.
	effectiveSize func(sessionID string, launchW, launchH int32) (int32, int32)

	mu         sync.Mutex
	healthRuns map[string]belowFloorRun
	clientRuns map[string]*clientHealthRun
}

// belowFloorRun is a session's open below-floor run and the floor it is counted
// against: a different floor (a ladder step) starts the clock again.
type belowFloorRun struct {
	since     time.Time
	floorKbps int32
}

func newHealthEvaluator(store *Store, log *slog.Logger, failSession func(string, string, *string)) *healthEvaluator {
	return &healthEvaluator{store: store, log: log, failSession: failSession,
		healthRuns: make(map[string]belowFloorRun), clientRuns: make(map[string]*clientHealthRun)}
}

// forget deletes a session's health-run tracking from both maps. Call it at
// EVERY terminal transition: the evaluate paths delete only on their own
// below-floor/recovery edges, so a session ending any other way (reap, fail,
// normal stop) leaks its entries for the life of the process.
func (h *healthEvaluator) forget(sessionID string) {
	h.mu.Lock()
	delete(h.healthRuns, sessionID)
	delete(h.clientRuns, sessionID)
	h.mu.Unlock()
}

// ClientHealthSample is the server's view of the browser's own client-health
// classification. Fields are additive on the stats POST, so an older browser
// yields the zero value (Class ""), meaning "no client signal".
type ClientHealthSample struct {
	// Class is the browser-reported client_health (clientHealth.ts); "" ⇒ no signal.
	Class string
	// Reason is the browser-reported client_health_reason.
	Reason string
	// DeviceKey is the client's localStorage device key; "" ⇒ coarse per-user key.
	DeviceKey string
	// IsHidden: a hidden tab is never a failure.
	IsHidden bool
}

// healthSignal is the rate one session_metrics sample is judged on, and which of the two
// the agent reported: its ABR setpoint, or — when the sample carries one — the governor's
// unclamped link rate (amendment 79). The two differ exactly where it matters: a session
// pinned at the lowest rung's floor has a setpoint that can never rise above that floor,
// while its link rate is above it whenever the link carries more.
type healthSignal struct {
	kbps     float64
	linkRate bool
}

// String names the judged value as an operator reads it in a log line or a failure detail.
func (s healthSignal) String() string {
	if s.linkRate {
		return "link rate"
	}
	return "setpoint"
}

// streamHealthRate is the signal a sample carries: the unclamped link rate when the agent
// reported one (a WebTransport session in smooth, amendment 79), else its CBR setpoint. ok
// is false when the sample measured neither — ABR disarmed, or an older agent — which is
// not an observation of the floor at all.
func streamHealthRate(m agentws.SessionMetricsMsg) (sig healthSignal, ok bool) {
	if m.AbrLinkRateKbps != nil && *m.AbrLinkRateKbps > 0 {
		return healthSignal{kbps: *m.AbrLinkRateKbps, linkRate: true}, true
	}
	if m.AbrSetpointKbps != nil {
		return healthSignal{kbps: *m.AbrSetpointKbps}, true
	}
	return healthSignal{}, false
}

// evaluateHealth computes stream health from the latest ABR rate against the floor of the
// rung the session is on now, persists a change, and fails a session unsustainable too
// long. reportedFloorKbps is the sample's abr_floor_kbps (nil ⇒ the launch floor,
// agent-api.md §session_metrics). The state machine is Evaluate; this does the I/O, in its
// own goroutine off the metrics hot path, logging errors rather than propagating them.
func (h *healthEvaluator) evaluateHealth(ctx context.Context, sessionID string, sig healthSignal, reportedFloorKbps *float64) {
	sess, err := h.store.Get(ctx, sessionID)
	if err != nil {
		return
	}
	// No resolved rung, a read error or a zero floor all skip.
	if sess.StreamProfileID == nil {
		return
	}
	// The floor of the rung the session is on (amendment 75): judging the launch
	// floor failed sessions streaming fine on a lower rung (#1375). A sample with no
	// reported floor, or one out of range, falls back to the resolved rung's, read
	// from the database so an admin-tuned per-rung floor is followed.
	var floorKbps int32
	if f := reportedFloorKbps; f != nil && *f > 0 && *f <= math.MaxInt32 {
		floorKbps = int32(*f)
	} else if floorKbps, err = h.store.RungABRFloor(ctx, *sess.StreamProfileID); err != nil {
		h.log.Warn("read rung abr floor failed, skipping health evaluation",
			"session_id", sessionID, "stream_profile_id", *sess.StreamProfileID, "err", err)
		return
	}
	if floorKbps <= 0 {
		return
	}

	h.mu.Lock()
	run := h.healthRuns[sessionID]
	if run.floorKbps != floorKbps {
		run = belowFloorRun{}
	}
	res := Evaluate(HealthSample{
		Current:         sess.HealthState,
		BelowFloorSince: run.since,
		SetpointKbps:    sig.kbps,
		HasSetpoint:     true,
		FloorKbps:       floorKbps,
		Now:             time.Now(),
	})
	if res.BelowFloorSince.IsZero() {
		delete(h.healthRuns, sessionID)
	} else {
		h.healthRuns[sessionID] = belowFloorRun{since: res.BelowFloorSince, floorKbps: floorKbps}
	}
	h.mu.Unlock()

	// Persist only on an actual change, so health_state_changed_at does not churn
	// on every steady-state sample.
	//
	// Two-writer guard: EvaluateClientHealth also writes health_state. This path
	// returns HealthHealthy for any above-floor sample, which would clobber a live
	// client_* banner on the next agent metric. Suppress only that no-op overwrite
	// — the client evaluator owns clearing its own state. Network
	// degradation/unsustainable still override a client_* state below.
	if res.State == HealthHealthy && isClientState(sess.HealthState) {
		return
	}
	if res.State != sess.HealthState {
		var reason *string
		if res.Reason != "" {
			r := res.Reason
			reason = &r
		}
		if err := h.store.UpdateHealthState(ctx, sessionID, res.State, reason); err != nil {
			h.log.Warn("update session health failed", "session_id", sessionID, "err", err)
		} else {
			h.log.Info("session health changed",
				"session_id", sessionID, "health_state", res.State, "reason", res.Reason,
				"judged", sig.String(), "judged_kbps", sig.kbps, "floor_kbps", floorKbps)
		}
	}

	// The only action health takes: fail an unsustainable session. Resolution and
	// fps are never silently switched or renegotiated; the web client prompts the
	// user to relaunch at a lower profile.
	if res.ShouldFail {
		h.mu.Lock()
		delete(h.healthRuns, sessionID)
		h.mu.Unlock()
		// state_detail carries the reason too (mirroring host_lost) so the client
		// banner can read it, not just error_message.
		reason := fmt.Sprintf("unsustainable: %s (%s %.0f kbps, floor %d kbps)", res.Reason, sig.String(), sig.kbps, floorKbps)
		h.failSession(sessionID, reason, &reason)
	}
}

// EvaluateClientHealth maps the browser's reported class into the health
// machine's client_* states (network states win) and records or clears the
// profile-certification history feeding eligibility's HistoricalFailures.
//
// It must never touch ABR: its only writes are health_state and the
// user_device_profile_history row. A backgrounded tab is the main
// false-positive guard — treated as no signal, clearing the run with no state
// flip and no cert failure.
func (h *healthEvaluator) EvaluateClientHealth(ctx context.Context, sessionID string, sample ClientHealthSample) {
	if sample.Class == "" {
		// An unmeasured window ends the run like a hidden tab, so a smooth on each
		// side of it cannot add up to a pass. A client that never sends a class has no run.
		h.mu.Lock()
		delete(h.clientRuns, sessionID)
		h.mu.Unlock()
		return
	}

	sess, err := h.store.Get(ctx, sessionID)
	if err != nil {
		return
	}
	// Only a running session with a launched profile can certify one.
	if sess.State != StateRunning || sess.ProfileID == nil {
		return
	}

	// Fold a hidden tab into the backgrounded class so the state machine clears
	// the run rather than ever failing.
	class := sample.Class
	if sample.IsHidden {
		class = ClientHealthBackgrounded
	}

	// A verdict describes one stream: a live resize, a ladder step or a codec the
	// browser reports decoding instead restarts the window, so a run never spans two.
	tuple := h.effectiveTuple(sess)

	now := time.Now()
	h.mu.Lock()
	run := h.clientRuns[sessionID]
	if run != nil && run.tuple != tuple {
		run = nil
	}
	dec := evaluateClientHealthSample(sess.HealthState, run, class, now)
	if dec.Run == nil {
		delete(h.clientRuns, sessionID)
	} else {
		dec.Run.tuple = tuple
		h.clientRuns[sessionID] = dec.Run
	}
	h.mu.Unlock()

	if dec.SetState != "" && dec.SetState != sess.HealthState {
		reason := dec.SetReason
		if sample.Reason != "" {
			reason = sample.Reason
		}
		if err := h.store.UpdateHealthState(ctx, sessionID, dec.SetState, &reason); err != nil {
			h.log.Warn("update client health state failed", "session_id", sessionID, "err", err)
		} else {
			h.log.Info("session client health changed",
				"session_id", sessionID, "health_state", dec.SetState, "reason", reason)
		}
	}
	// Sustained recovery: reset a client-degraded session back to healthy.
	if dec.ClearToHealthy && sess.HealthState != HealthHealthy {
		if err := h.store.UpdateHealthState(ctx, sessionID, HealthHealthy, nil); err != nil {
			h.log.Warn("clear client health state failed", "session_id", sessionID, "err", err)
		}
	}

	// Record or clear profile-certification history, latest-outcome-wins, keyed by
	// this session's device ("" is the coarse per-user key). Both fails and passes
	// carry the session's wire codec (migration 0032), so a codec-specific decode
	// failure never blanks a profile that works on another.
	//
	// Grain split (§4.4): a decode-side fail is written against the resolved rung
	// id, since decode failure is resolution-dependent too and a 4K AV1 failure
	// must not ban the 1080p AV1 rung of the same chain. A presentation-side fail
	// keeps the launch-profile-level row, which is what feeds the chain verdict.
	// A pass writes the chain-level presentation pass and clears only the decode
	// fail of the rung that played (Store.RecordProfilePass), so a lower rung's
	// smooth run never unbans the higher rung it fell back from. No resolved rung
	// (legacy/console) falls back to the launch-profile row for both.
	//
	// Return before resolving the key: it costs a read, and most samples record
	// nothing.
	if dec.RecordFail == "" && !dec.RecordPass {
		return
	}
	launchProfileID := *sess.ProfileID
	rungID := deref(sess.StreamProfileID)
	// A row certifies a rung, so it is written only when the session streamed that
	// rung: its size and frame rate, at the effective (live) size, in the rung's
	// codec. A stream.{width,height,fps} override or a live resize keeps the
	// nominal rung id but streams other dimensions, and would otherwise certify a
	// rung it never ran.
	if rungID != "" {
		rung, err := h.store.GetStreamProfile(ctx, rungID)
		if err != nil {
			h.log.Warn("cert history: rung load failed, recording nothing", "session_id", sessionID, "err", err)
			return
		}
		if why := rungMismatch(rung, sess, tuple); why != "" {
			h.log.Debug("cert history: session stream differs from its rung, recording nothing",
				"session_id", sessionID, "rung", rung.ID, "differs", why)
			return
		}
	}
	deviceKey := h.outcomeDeviceKey(ctx, sess, sample)
	if dec.RecordFail != "" {
		fr := dec.RecordFail
		codec := certFailCodec(dec.RecordFail, sess.Codec)
		if fr == ClientHealthPresentation && codec == "" {
			if suppress, lowestFPS := h.hostShortInWindow(ctx, sessionID, sess.FPS, now); suppress {
				h.log.Info("cert history: suppressing presentation fail, host short of frames",
					"session_id", sessionID,
					"device_key", deviceKey,
					"lowest_fps", lowestFPS,
					"launched_fps", sess.FPS)
				return
			}
		}
		historyID := launchProfileID
		if codec != "" && rungID != "" {
			historyID = rungID
		}
		if err := h.store.RecordProfileOutcome(ctx, sess.UserID, deviceKey, historyID, codec, outcomeFail, &fr); err != nil {
			h.log.Warn("record profile fail failed", "session_id", sessionID, "err", err)
		}
	} else if dec.RecordPass {
		if err := h.store.RecordProfilePass(ctx, sess.UserID, deviceKey, launchProfileID, rungID, sess.Codec); err != nil {
			h.log.Warn("record profile pass failed", "session_id", sessionID, "err", err)
		}
	}
}

// hostShortInWindow reads the session's agent metrics over the last
// clientDegradeSustainFor ending at now and delegates the suppression decision
// to hostShortSuppressesPresentationFail. A read failure or absent telemetry
// store falls back to recording as today.
func (h *healthEvaluator) hostShortInWindow(ctx context.Context, sessionID string, launchedFPS int32, now time.Time) (bool, float64) {
	if launchedFPS <= 0 || h.store.Telemetry() == nil {
		return false, 0
	}
	src := telemetry.SourceAgent
	recent, _, err := h.store.Telemetry().Recent(ctx, sessionID, hostShortSampleLimit, &src, "")
	if err != nil {
		h.log.Warn("cert history: read agent metrics for host-short guard failed", "session_id", sessionID, "err", err)
		return false, 0
	}
	fromMs := now.Add(-clientDegradeSustainFor).UnixMilli()
	inWindow := recent[:0]
	for _, s := range recent {
		if s.TsUnixMs >= fromMs {
			inWindow = append(inWindow, s)
		}
	}
	return hostShortSuppressesPresentationFail(inWindow, launchedFPS)
}

// streamTuple is what one client-health verdict is about: the size actually
// streamed, the frame rate and the codec the browser decodes.
type streamTuple struct {
	width, height, fps int32
	codec              string
}

// effectiveTuple is the session's live stream: the external size from the
// display cache (a PATCH /display or a ladder step), the launch frame rate, and
// the browser-reported codec, else the resolved one.
//
// shortcut: an fps-only ladder step is not visible here (displayState tracks
// size, not rate); upgrade when the agent reports the live frame rate.
func (h *healthEvaluator) effectiveTuple(sess Session) streamTuple {
	w, ht := sess.Width, sess.Height
	if h.effectiveSize != nil {
		w, ht = h.effectiveSize(sess.ID, sess.Width, sess.Height)
	}
	codec := sess.Codec
	if nc := deref(sess.NegotiatedCodec); nc != "" {
		codec = nc
	}
	return streamTuple{width: w, height: ht, fps: sess.FPS, codec: codec}
}

// rungMismatch names the first way the live stream differs from the rung, or "".
func rungMismatch(rung profile.Profile, sess Session, t streamTuple) string {
	switch wire, ok := catalogToWire(rung.Codec); {
	case rung.Width != sess.Width || rung.Height != sess.Height || rung.FPS != sess.FPS:
		return "launch_size"
	case rung.Width != t.width || rung.Height != t.height:
		return "live_size"
	case !ok || wire != sess.Codec || t.codec != sess.Codec:
		return "codec"
	}
	return ""
}

// outcomeDeviceKey is the key this session's history is written under: the device
// it launched from, which is the device the launch resolver reads that history
// back for. The sample's self-declared device_key is used only for an unbound
// session — where a binding exists it wins, so a client cannot write history
// against a device it is not.
func (h *healthEvaluator) outcomeDeviceKey(ctx context.Context, sess Session, sample ClientHealthSample) string {
	deviceID := deref(sess.DeviceID)
	if deviceID == "" {
		return sample.DeviceKey
	}
	scope, err := h.store.ResolveDeviceScope(ctx, sess.UserID, deviceID, scopeSiteHealth)
	if err != nil || scope.Fallback {
		return sample.DeviceKey
	}
	return scope.DeviceKey
}

// logGPUUtilization makes the chosen GPU's accounting observable in the logs.
//
// VRAM is the LIVE free/total from telemetry (#383 §5), not the reserved sum:
// declared VRAM left admission and the reserved column is permanently 0 for new
// sessions, so it would print "0/16384" forever. Encode slots, the actual
// reservation, still log reserved/total. An unsampled GPU logs "unknown" rather
// than a misleading zero. A read error is logged, never fatal to the launch.
func (h *healthEvaluator) logGPUUtilization(ctx context.Context, hostID, gpuID string) {
	if hostID == "" || gpuID == "" {
		return
	}
	avs, err := h.store.GPUAvailability(ctx, hostID)
	if err != nil {
		h.log.Warn("read gpu utilization", "host_id", hostID, "err", err)
		return
	}
	for _, a := range avs {
		if a.GPUID == gpuID {
			free := "unknown"
			if a.VramMBFree != nil {
				free = fmt.Sprintf("%d", *a.VramMBFree)
			}
			h.log.Info("gpu utilization",
				"gpu_index", a.GPUIndex,
				"vram_mb_free", fmt.Sprintf("%s/%d", free, a.VramMBTotal),
				"encode_slots", fmt.Sprintf("%d/%d", a.SlotsReserved, a.SlotsTotal),
				"active_sessions", a.ActiveSessions)
			return
		}
	}
}

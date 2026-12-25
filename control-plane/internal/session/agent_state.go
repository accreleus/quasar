// agent_state.go — AgentState/AgentMetrics callbacks and terminal-metrics hygiene.
package session

import (
	"context"
	"encoding/json"
	"errors"

	"github.com/accreleus/quasar/control-plane/internal/agentws"

	"github.com/accreleus/quasar/control-plane/internal/telemetry"
)

// AgentSignalingFailure scopes a saturated agent-to-browser relay to its session.
// Stop the remote runner best-effort, then fail the authoritative row so its GPU
// reservation is released. A forged cross-host session id is ignored.
func (c *Coordinator) AgentSignalingFailure(ctx context.Context, hostID, sessionID string, bye bool, reason string) {
	hs, err := c.store.GetSessionHostState(ctx, sessionID)
	if err != nil || hs.HostID == nil || *hs.HostID != hostID || hs.State.IsTerminal() {
		return
	}
	// Already ending, and its agent reports `stopped` itself: a stop or a fail here would
	// end the row before the app has stopped (#753: a game exit's `bye` to a stuck socket).
	if hs.State == StateStopping {
		c.log.Info("signaling relay failed on a stopping session; frame dropped",
			"session_id", sessionID, "reason", reason)
		return
	}
	// A `bye` is the agent ending the session itself, and its report follows: a
	// held game exit sends no `stopping` first (agent-api.md §session_state), so
	// this row is still running.
	if bye {
		c.log.Info("signaling relay failed on the agent's bye; frame dropped",
			"session_id", sessionID, "reason", reason)
		return
	}
	cmd := agentws.SessionStopCmd{Type: "session_stop", ID: newCmdID(), SessionID: sessionID, Reason: "signaling_relay_failed"}
	if err := c.dispatcher.Send(hostID, cmd); err != nil {
		c.log.Warn("signaling-failure stop dispatch failed", "session_id", sessionID, "err", err)
	}
	c.failSessionIf(sessionID, nil, "signaling relay failed: "+reason, nil, EndReasonSignalingFailed)
}

// AgentState maps an agent session_state callback onto the state machine. The
// agent is authoritative for progress; an illegal transition is logged and
// dropped (it does not corrupt the row).
func (c *Coordinator) AgentState(ctx context.Context, hostID string, m agentws.SessionStateMsg) {
	to := State(m.State)
	switch to {
	case StateStarting, StateRunning, StateStopping, StateStopped, StateFailed:
		// ok
	default:
		c.log.Warn("ignoring unknown agent session state", "state", m.State, "session_id", m.SessionID)
		return
	}
	if to.IsTerminal() {
		// The terminal event waits for SetFailureDetail below (control-api.md §events).
		c.events.holdTerminal(m.SessionID)
		defer c.events.release(m.SessionID)
	}
	// A held runtime still mounts the home, so this `stopped` is no cleanup
	// proof (agent-api.md §session_state, runtime_held): it parks the runtime or
	// releases it, and a release keeps the claim and holds until the agent's
	// qualified `stopped` for the id, which takes the path below.
	if to == StateStopped && m.RuntimeHeld {
		c.endHeldRuntime(ctx, hostID, m)
		return
	}
	cleared := 0
	if to.IsTerminal() && m.HomeCleanupQualified {
		// A qualified late terminal is useful even after a synthetic reaper or
		// session-row deletion. The store checks the reporting host and clears
		// only matching hold columns; it never changes public session history.
		n, err := c.store.clearQualifiedHomeHolds(ctx, hostID, m.SessionID)
		if err != nil {
			c.recordUnappliedProof(hostID, m.SessionID)
			c.log.Error("apply home cleanup proof failed", "err", err)
		} else {
			c.clearUnappliedProof(hostID, m.SessionID)
		}
		cleared = n
	}
	hs, err := c.store.GetSessionHostState(ctx, m.SessionID)
	if err != nil || hs.HostID == nil || *hs.HostID != hostID {
		c.log.Warn("ignoring session state from non-owner host", "session_id", m.SessionID)
		return
	}
	// A terminal row may still have a held home awaiting cleanup proof. That
	// proof was handled above; replaying the lifecycle transition would repeat
	// audit, console and home-usage side effects for an already-ended session.
	if hs.State.IsTerminal() {
		// The host's own end report frees what the row still held, as a
		// heartbeat without the session does. A held runtime returned above.
		var held []string
		if to.IsTerminal() && !m.RuntimeHeld {
			held, err = c.store.ReleaseTeardownHold(ctx, hostID, m.SessionID)
			c.teardownReleased(hostID, held, err)
		}
		// A console relaunch refused as settling (ErrConsoleHomeSettling) waits
		// on this proof, and no capacity report may follow it (#477). A live
		// row's own terminal transition fires the re-evaluation instead, and a
		// released hold has just run its own, which records no end.
		if cleared > 0 && len(held) == 0 {
			c.fireConsoleReeval(&hostID, m.SessionID)
		}
		return
	}
	if to == StateStarting && len(m.HomeSeed) != 0 {
		seed, valid := canonicalHomeSeed(m.HomeSeed)
		if !valid {
			c.log.Warn("invalid_home_seed", "session_id", m.SessionID)
		} else if err := c.store.SetInitialHomeSeed(ctx, m.SessionID, hostID, seed); err != nil {
			c.log.Error("record home seed failed", "session_id", m.SessionID, "err", err)
		} else {
			c.wakeSession(m.SessionID)
		}
	}

	// A swap in flight rides within `running` via state_detail, so it must be
	// handled before the generic transition, which treats running→running as a
	// no-op and would drop the detail change and the app_id commit.
	if c.swapper.handleSwapCallback(ctx, m) {
		return
	}

	var detail, errMsg *string
	if m.Detail != "" {
		detail = &m.Detail
	}
	if m.Error != nil && *m.Error != "" {
		errMsg = m.Error
	}

	sess, probeAdopted, err := c.store.transitionFromHost(ctx, m.SessionID, hostID, to, detail, errMsg, m.ReasonCode, agentEndReason(m.EndReason), m.LibraryDrive, m.HomeCleanupQualified)
	if errors.Is(err, ErrInvalidTransition) {
		c.log.Warn("agent reported illegal transition", "session_id", m.SessionID, "to", to, "err", err)
		return
	}
	if err != nil {
		c.log.Error("apply agent state failed", "session_id", m.SessionID, "to", to, "err", err)
		return
	}
	if probeAdopted != "" {
		c.sendAdoptedRuntimeStop(hostID, probeAdopted, m.HomeCleanupQualified)
	}
	c.log.Info("session state", "session_id", sess.ID, "state", sess.State)
	if len(m.LaunchProgress) != 0 && sess.State == StateRunning && deref(sess.StateDetail) == appDetailBooting {
		if progress, ok := validLaunchProgress(m.LaunchProgress); !ok {
			c.log.Warn("invalid_launch_progress", "session_id", sess.ID)
		} else if err := c.store.SetLaunchProgress(ctx, sess.ID, hostID, progress); err != nil {
			c.log.Warn("launch progress write failed", "session_id", sess.ID, "err", err)
		}
	}
	c.latchLegacyReveal(ctx, m, sess)
	if !sess.State.IsTerminal() {
		c.wakeSession(sess.ID)
	}
	if sess.State == StateStopping {
		// The agent's own teardown (idle timeout): without this it has no record
		// and AgentHeartbeat would repeat an `error` stop over it at once.
		c.noteStopRequested(sess.ID)
	}

	// failure_code committed with the transition; the log tail is a separate
	// update so a hundred lines of app log never sit inside the row lock the
	// scheduler contends on. The code is repeated here (idempotent) to cover a
	// same-state `failed` report, which the transition records no code for.
	//
	// Guarded on the POST-transition state, never on what the agent reported:
	// Transition coerces a `failed` report on an already-`stopping` row to
	// `stopped` and clears error_message, so keying off the message would
	// re-attach failure_code and render an operator stop as an app crash.
	//
	// A drive code is the transition's alone: accepted, the row keeps no agent text; discarded,
	// the report is handled as if it carried none (control-api.md §Library drives, "At launch").
	code, tail := m.ReasonCode, m.AppLogTail
	if isDriveFailureCode(code) {
		code = nil
		if isDriveFailureCode(sess.FailureCode) {
			code, tail = sess.FailureCode, nil
		}
	}
	if sess.State == StateFailed && !isDriveFailureCode(code) && (code != nil || tail != nil) {
		if err := c.store.SetFailureDetail(ctx, sess.ID, code, tail); err != nil {
			c.log.Warn("failure detail write failed", "session_id", sess.ID, "err", err)
		}
	}
	// Keyed on the POST-transition state for the same reason the block above is:
	// a `failed` report on an already-`stopping` row is coerced to `stopped`, and
	// auditing what the agent said would call an operator stop an app crash.
	if sess.State == StateFailed {
		c.recordSessionFailed(ctx, sess, "agent", code, "")
		if deref(sess.FailureCode) == failureDriveUnavailable {
			c.recordDriveRefused(hostID, sess.ID, m.LibraryDrive)
		}
	}

	if sess.State.IsTerminal() {
		c.afterTerminal(sess, "agent")
	}
}

// sendAdoptedRuntimeStop sends one session_stop for an ended adopted runtime on
// the current cleanup-capable agent epoch, strictly after transitionFromHost
// commits. A declined (retired) id answers with its cleanup proof so
// adopt_session_id clears; an adopted id is a no-op (agent-api.md:1297-1300).
// Runs inside Registry.withCurrent, so it reads capability without re-entering
// withCurrent; register's fallback scan covers a lost send.
func (c *Coordinator) sendAdoptedRuntimeStop(hostID, runtimeID string, msgQualified bool) {
	capable := msgQualified
	if provider, ok := c.dispatcher.(interface {
		CurrentHomeCommandEpoch(string) (agentws.HomeCommandEpoch, bool)
	}); ok {
		epoch, connected := provider.CurrentHomeCommandEpoch(hostID)
		if !connected || epoch == nil || !epoch.SupportsHomeCleanup() {
			return
		}
		capable = true
	}
	if !capable {
		return
	}
	cmd := agentws.SessionStopCmd{Type: "session_stop", ID: newCmdID(), SessionID: runtimeID, Reason: "error"}
	if err := c.dispatcher.Send(hostID, cmd); err != nil {
		c.log.Warn("adopted runtime stop dispatch failed", "host_id", hostID, "session_id", runtimeID, "err", err)
	}
}

// afterTerminal is the bookkeeping for a terminal transition the agent reported
// or, for a launch no command reached, endUnsentStop made.
func (c *Coordinator) afterTerminal(sess Session, reasonSource string) {
	// The line exists so an operator can grep for how and why a session ended,
	// state_detail included.
	c.log.Info("session ended",
		"session_id", sess.ID,
		"state", sess.State,
		"state_detail", deref(sess.StateDetail),
		"reason_source", reasonSource,
	)
	// No telemetry prune: terminal FREEZES telemetry for the post-mortem
	// retention (internal/telemetry) and the janitor sweeps it.
	//
	// Drop every per-session in-memory map, or a normally-completed session
	// leaks an entry in each.
	c.health.forget(sess.ID)
	c.display.forget(sess.ID)
	c.swapper.forget(sess.ID) // #405: any orphaned pending swap
	c.forgetAppLaunchState(sess.ID)
	// #402: a headless session never registers a browser, so the relay's
	// signaling buffer has no other eviction path.
	c.forgetTerminalSession(sess.ID)
	// Re-eval console auto-start now rather than at the next capacity report:
	// a static display never produces one on its own.
	c.fireConsoleReeval(sess.HostID, sess.ID)
	// Stamp the home's last_used_at. Best-effort, a no-op for a non-managed app.
	if c.homes != nil && sess.HostID != nil {
		uid, aid, hid := sess.UserID, sess.AppID, *sess.HostID
		go func() {
			if err := c.homes.TouchUsed(context.Background(), uid, aid, hid); err != nil {
				c.log.Warn("home touch failed", "session_id", sess.ID, "err", err)
			}
		}()
	}
}

// AgentMetrics ingests a session_metrics sample under the per-host trust
// boundary: an agent on host A must never write host B's metrics. A mismatch, a
// session not running here, an unknown session or a malformed sample is dropped
// silently — telemetry never resurrects or alters a session, and a bad sample
// must not fatal the WS (agent-api.md). Fire-and-forget. Implements agentws.Events.
func (c *Coordinator) AgentMetrics(ctx context.Context, hostID string, m agentws.SessionMetricsMsg) {
	if m.SessionID == "" {
		return
	}
	hs, err := c.store.GetSessionHostState(ctx, m.SessionID)
	if err != nil {
		return // unknown session or read error: never stored (agent-api.md)
	}
	// Trust boundary: the session must be placed on THIS host.
	if hs.HostID == nil || *hs.HostID != hostID {
		c.log.Warn("dropping cross-host session_metrics",
			"session_id", m.SessionID, "reporting_host", hostID, "session_host", deref(hs.HostID))
		return
	}
	// A sample after the session is terminal is dropped (agent-api.md), but
	// `stopping` is accepted: an operator DELETE moves the row there BEFORE the
	// agent tears down, and the pre-terminal bytes_used sample lands in exactly
	// that window.
	if hs.State != StateRunning && hs.State != StateStopping {
		return
	}

	// Fold the external-resolution readback into the cache BEFORE the fallible
	// insert: the cache validates the next display request and is what the Session
	// resource serializes, so it must not be hostage to a metrics write.
	c.changeDisplay(m.SessionID, func() {
		c.display.observe(m.SessionID, m.StreamWidth, m.StreamHeight, m.ExternalResizeSupported, m.ExternalOwner,
			m.RenderWidth, m.RenderHeight, m.UIScale, hs.Width, hs.Height)
		c.display.observeConsoleMode(m.SessionID, m.ConsoleMode)
	})

	c.noteAppLaunchState(ctx, m.SessionID, m.AppLaunchState)
	metrics := buildAgentMetrics(m)
	// Append only; retention is the telemetry janitor's job. An ingest that also
	// issued a DELETE ran ~0.4 near-always-empty deletes a second per session on
	// the hot path.
	if err := c.store.Telemetry().Append(ctx, m.SessionID, telemetry.SourceAgent,
		telemetry.SampleInput{TsUnixMs: m.TsUnixMs, Metrics: metrics}); err != nil {
		c.log.Warn("insert agent metric failed", "session_id", m.SessionID, "err", err)
		return
	}
	// Stream health from the ABR setpoint against the current rung's floor, or from the
	// governor's unclamped link rate when the sample carries one (amendment 79). Own
	// goroutine, failures logged not propagated: it must add no latency to the
	// metrics hot path.
	if hs.State == StateRunning {
		if sig, ok := streamHealthRate(m); ok {
			sid := m.SessionID
			go c.health.evaluateHealth(context.Background(), sid, sig, m.AbrFloorKbps)
		}
	}

	// Home usage, when the pre-terminal sample carries bytes_used. Best-effort
	// goroutine: a miss must not block or fail the metrics path.
	if m.BytesUsed != nil && c.homes != nil {
		bu := *m.BytesUsed
		sid := m.SessionID
		go func() {
			if err := c.homes.ReportBytesUsed(context.Background(), sid, bu); err != nil {
				c.log.Warn("report home bytes_used failed", "session_id", sid, "err", err)
			}
		}()
	}
}

// AgentTraceEvent ingests an agent session_trace_event under the same per-host
// trust boundary as AgentMetrics (AgentTraceEventAllowed). A failed insert is
// logged and must never fatal the WS; a cross-host or not-running session is
// dropped silently. Implements agentws.Events.
func (c *Coordinator) AgentTraceEvent(ctx context.Context, hostID string, m agentws.SessionTraceEventMsg) {
	if m.SessionID == "" || m.Event == "" {
		return
	}
	allowed, err := c.store.AgentTraceEventAllowed(ctx, hostID, m.SessionID)
	if err != nil {
		c.log.Warn("agent_trace_event ownership check failed",
			"session_id", m.SessionID, "host_id", hostID, "err", err)
		return
	}
	if !allowed {
		c.log.Debug("dropping agent_trace_event: not owned/running on this host",
			"session_id", m.SessionID, "host_id", hostID, "event", m.Event)
		return
	}
	if err := c.store.Telemetry().AppendEvent(ctx, m.SessionID, telemetry.SourceAgent,
		telemetry.EventInput{TsUnixMs: m.TsUnixMs, Type: m.Event, Payload: m.Payload}); err != nil {
		c.log.Warn("insert agent trace event failed",
			"session_id", m.SessionID, "event", m.Event, "err", err)
		return
	}
	if m.Event == "codec.switched" {
		var p struct {
			To     string `json:"to"`
			Reason string `json:"reason"`
		}
		if json.Unmarshal(m.Payload, &p) != nil || !fallbackReasonRE.MatchString(p.Reason) {
			return
		}
		if err := c.store.ApplyPyroWaveSwitch(ctx, m.SessionID, p.To == wireCodecPyroWave, p.Reason); err != nil {
			c.log.Warn("pyrowave: recording codec.switched failed", "session_id", m.SessionID, "err", err)
		}
	}
}

// buildAgentMetrics flattens an agent session_metrics message into the schema.md
// `metrics` JSONB object. Unset fields are omitted (a reporter sends what it has).
func buildAgentMetrics(m agentws.SessionMetricsMsg) json.RawMessage {
	obj := make(map[string]any, 6)
	if m.FPS != nil {
		obj["fps"] = *m.FPS
	}
	if m.BitrateKbps != nil {
		obj["bitrate_kbps"] = *m.BitrateKbps
	}
	if m.EncodeMs != nil {
		obj["encode_ms"] = *m.EncodeMs
	}
	for key, value := range map[string]*float64{
		"encode_ms_p50":                m.EncodeMsP50,
		"encode_ms_p95":                m.EncodeMsP95,
		"encode_ms_max":                m.EncodeMsMax,
		"source_fps":                   m.SourceFPS,
		"compositor_fps":               m.CompositorFPS,
		"compositor_pts_delta_p50_ms":  m.CompositorPTSDeltaP50Ms,
		"compositor_pts_delta_p95_ms":  m.CompositorPTSDeltaP95Ms,
		"interpipe_queue_dwell_p50_ms": m.InterpipeQueueDwellP50Ms,
		"interpipe_queue_dwell_p95_ms": m.InterpipeQueueDwellP95Ms,
		"rtp_fps":                      m.RTPFPS,
		"rtp_bitrate_kbps":             m.RTPBitrateKbps,
		// Host-stage latency probe (QUASAR_LATENCY_PROBE). A nil pointer is omitted
		// by the loop, so a probe-off agent writes the same metrics object.
		"probe_capture_to_enc_in_p50_ms":         m.ProbeCaptureToEncInP50Ms,
		"probe_capture_to_enc_in_p95_ms":         m.ProbeCaptureToEncInP95Ms,
		"probe_enc_out_to_send_p50_ms":           m.ProbeEncOutToSendP50Ms,
		"probe_enc_out_to_send_p95_ms":           m.ProbeEncOutToSendP95Ms,
		"probe_pay_to_send_p50_ms":               m.ProbePayToSendP50Ms,
		"probe_pay_to_send_p95_ms":               m.ProbePayToSendP95Ms,
		"probe_pts_to_emit_p50_ms":               m.ProbePTSToEmitP50Ms,
		"probe_pts_to_emit_p95_ms":               m.ProbePTSToEmitP95Ms,
		"probe_compositor_frame_interval_p95_ms": m.ProbeCompositorFrameIntervalP95Ms,
		"probe_send_desyncs":                     m.ProbeSendDesyncs,
		"probe_pts_unmatched":                    m.ProbePTSUnmatched,
	} {
		if value != nil {
			obj[key] = *value
		}
	}
	for key, value := range map[string]*int64{
		"interpipe_queue_level_max": m.InterpipeQueueLevelMax,
		"interpipe_queue_drops":     m.InterpipeQueueDrops,
	} {
		if value != nil {
			obj[key] = *value
		}
	}
	if m.FramesEncoded != nil {
		obj["frames_encoded"] = *m.FramesEncoded
	}
	if m.FramesDropped != nil {
		obj["frames_dropped"] = *m.FramesDropped
	}
	if m.AbrSetpointKbps != nil {
		obj["abr_setpoint_kbps"] = *m.AbrSetpointKbps
	}
	if m.GccEstimateKbps != nil {
		obj["gcc_estimate_kbps"] = *m.GccEstimateKbps
	}
	if m.AbrLinkRateKbps != nil {
		obj["abr_link_rate_kbps"] = *m.AbrLinkRateKbps
	}
	if m.WTFecOverheadPct != nil {
		obj["wt_fec_overhead_pct"] = *m.WTFecOverheadPct
	}
	if m.WTFecKbps != nil {
		obj["wt_fec_kbps"] = *m.WTFecKbps
	}
	if m.EncoderForcedKeyframes != nil {
		obj["encoder_forced_keyframes"] = *m.EncoderForcedKeyframes
	}
	// The ladder-followed ABR floor, present only off the launch floor.
	if m.AbrFloorKbps != nil {
		obj["abr_floor_kbps"] = *m.AbrFloorKbps
	}
	// The agent's reported ABR mode and adaptation-classifier label, stored
	// verbatim so the diagnostic bundle needs no heuristic derivation. An older
	// agent sends "" (omitted by its skip_if_empty convention), which stays absent
	// rather than being stored as an empty string.
	if m.AbrMode != "" {
		obj["abr_mode"] = m.AbrMode
	}
	if m.AdaptationState != "" {
		obj["adaptation_state"] = m.AdaptationState
	}
	// The live render size / UI scale readback, present only when the agent
	// reports a non-default value (agent-api.md §session_metrics).
	if m.RenderWidth != nil {
		obj["render_width"] = *m.RenderWidth
	}
	if m.RenderHeight != nil {
		obj["render_height"] = *m.RenderHeight
	}
	if m.UIScale != nil {
		obj["ui_scale"] = *m.UIScale
	}
	// The live EXTERNAL (encoded) size, present only when it differs from the
	// launch size, plus the encoder's live-resize capability. The bundle needs
	// what was actually encoded in a window; sessions.width/height only ever says
	// what the session launched at.
	if m.StreamWidth != nil {
		obj["stream_width"] = *m.StreamWidth
	}
	if m.StreamHeight != nil {
		obj["stream_height"] = *m.StreamHeight
	}
	if m.ExternalResizeSupported != nil {
		obj["external_resize_supported"] = *m.ExternalResizeSupported
	}
	// The ladder's live per-session state, verbatim, for the same reason.
	if m.LadderSpeedBias != nil {
		obj["ladder_speed_bias"] = *m.LadderSpeedBias
	}
	if m.LadderResRung != nil {
		obj["ladder_res_rung"] = *m.LadderResRung
	}
	if m.LadderFps != nil {
		obj["ladder_fps"] = *m.LadderFps
	}
	if m.ExternalOwner != "" {
		obj["external_owner"] = m.ExternalOwner
	}
	// #445: the console session's physical display mode, verbatim, so the
	// diagnostic bundle can tell which mode a window was rendered at.
	if m.ConsoleMode != nil {
		obj["console_mode"] = *m.ConsoleMode
	}
	b, err := json.Marshal(obj)
	if err != nil {
		return json.RawMessage("{}")
	}
	return b
}

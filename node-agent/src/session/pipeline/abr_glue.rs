//! GStreamer glue for the AS-03 adaptive-bitrate loop: arms `rtpgccbwe` on the
//! webrtcbin send path (or takes a WebTransport client's feedback estimate,
//! [`feedback_abr`]), runs the pure `abr::Governor` on each estimate, and applies
//! retargets to the live encoder (bitrate + single-frame VBV/CPB). Decision logic is
//! the pure half in `crate::session::abr`.

use std::sync::{Arc, Mutex};

use gstreamer as gst;
use gstreamer::prelude::*;

use crate::session::abr;
use crate::session::ladder;
use crate::session::metrics::SessionMetrics;
use crate::session::runner::TraceEvent;
use crate::session::{AbrMode, EncoderChoice, SessionConfig};

use super::encoders::{cpb_size_kbits, is_mutable_playing, nvenc_vbv_kbits};
use super::scale_stage::ScaleStage;
use super::TraceTx;
use crate::session::Codec;

/// WebRTC's estimator, by its `AbrLoop::source` name.
const RTPGCCBWE: &str = "rtpgccbwe";

/// The armed ABR control loop: one [`abr::Governor`] plus the retarget side-effects
/// (encoder write + setpoint telemetry), driven from both observation sources — the
/// `notify::estimated-bitrate` handler (fires only while the estimate changes) and the
/// heartbeat-drain tick (stall rescue, ~5 s). `metrics` is weak: the tick hook lives
/// inside `SessionMetrics`, so a strong ref here would be a leak cycle.
///
/// SPT-02 `mode`: `Off` still attaches rtpgccbwe (so `transport.gcc_estimate_kbps`
/// flows for A/B) but discards every retarget — zero `abr.retarget` events.
struct AbrLoop {
    governor: Mutex<abr::Governor>,
    encoder: gst::Element,
    choice: EncoderChoice,
    /// Logging only; retarget property names key on `choice`, not codec.
    codec: Codec,
    /// The rate the encoder is CURRENTLY producing — divisor of the single-frame VBV/CPB
    /// budget (`cpb = kbps / fps`, SO-02). Atomic, not `cfg.stream.fps`: the D7 fps rung
    /// moves it live, and a stale 120 after a 120 → 60 step sizes every CPB wrong by 2x.
    fps: std::sync::atomic::AtomicU32,
    metrics: std::sync::Weak<SessionMetrics>,
    first_estimate: std::sync::atomic::AtomicBool,
    mode: AbrMode,
    trace_tx: Option<TraceTx>,
    session_id: String,
    /// The session's `rtpgccbwe`, so a floor move can lower the ESTIMATOR's `min-bitrate`
    /// too. Set once inside the `request-aux-sender` closure.
    ///
    /// Weak, and load-bearing: that element's notify closure holds a strong
    /// `Arc<AbrLoop>`, so a strong handle back is a GObject ref cycle GLib never collects
    /// (the ~505 MiB/session leak — `.claude/rules/gstreamer-gotchas.md`).
    bwe: Mutex<Option<glib::WeakRef<gst::Element>>>,
    /// One-shot latch for the "estimator handle is gone" warning.
    bwe_warned: std::sync::atomic::AtomicBool,
    /// The estimator feeding [`AbrLoop::observe`], for the log.
    source: &'static str,
    /// Unique per loop: only the loop `SessionMetrics::abr_owner` names writes the
    /// encoder, so a takeover across transports leaves one writer.
    id: u64,
    /// The rungs the last [`start`] armed, for [`AbrLoop::step_rung`].
    rungs: Mutex<Option<Arc<Rungs>>>,
    /// The governor runs the per-report loop (`AbrConfig::per_report`).
    per_report: bool,
}

/// `AbrLoop::id`s; 0 is "no owner".
static NEXT_LOOP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl AbrLoop {
    fn owns_encoder(&self) -> bool {
        self.metrics
            .upgrade()
            .is_some_and(|m| m.abr_owner() == self.id)
    }

    /// No loop owns the session's encoder.
    fn orphaned(&self) -> bool {
        self.metrics.upgrade().is_some_and(|m| m.abr_owner() == 0)
    }

    /// Run `act` only while this loop still owns the encoder, with the ownership check and
    /// the write it authorises one critical section against a takeover (#1489, #1582).
    /// `None` when the metrics are gone or a takeover claimed the encoder.
    fn as_owner<T>(&self, act: impl FnOnce() -> T) -> Option<T> {
        let m = self.metrics.upgrade()?;
        let _guard = m.lock_abr_write();
        if m.abr_owner() != self.id {
            return None;
        }
        Some(act())
    }

    /// [`Self::as_owner`] for a write that has no result: `true` when it landed.
    fn write_as_owner(&self, write: impl FnOnce()) -> bool {
        self.as_owner(write).is_some()
    }

    fn fps(&self) -> u32 {
        self.fps.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// D7: adopt a new encoded frame rate and re-derive the CPB at the current setpoint;
    /// the rate change alone leaves `cpb = kbps / fps` stale.
    ///
    /// Runs BEFORE the caps event reaches the encoder, so for one frame the CPB is sized
    /// for the new rate while the old rate is still emitting — the safe side of the race
    /// in both directions. Waiting for the caps event instead means real frames at the new
    /// rate against a CPB wrong by 2x.
    fn retune_for_fps(&self, fps: u32) {
        self.fps
            .store(fps.max(1), std::sync::atomic::Ordering::Relaxed);
        if self.mode == AbrMode::Off {
            return;
        }
        let kbps = self.governor.lock().unwrap().setpoint_kbps();
        let fps = self.fps();
        if !self.write_as_owner(|| write_encoder_bitrate(&self.encoder, self.choice, kbps, fps)) {
            return;
        }
        tracing::info!(
            "SPT-08 fps rung: CPB re-derived for {} fps at {} kbps (cpb {} kbit)",
            fps,
            kbps,
            cpb_size_kbits(kbps, fps)
        );
    }

    /// Amendment 5: move the governor's floor to follow the ladder rung; returns the floor
    /// now in effect. When the raise pushed the setpoint up the encoder is written
    /// immediately — deferring to the next observation would leave it at the smaller
    /// picture's bitrate while the ladder has already restored the bigger one. No-op in
    /// `Off` mode.
    fn set_floor(&self, floor_kbps: u32) -> u32 {
        if self.mode == AbrMode::Off || !self.owns_encoder() {
            return floor_kbps;
        }
        let (old, raised, now) = {
            let mut gov = self.governor.lock().unwrap();
            let old = gov.floor_kbps();
            let raised = gov.set_floor_kbps(floor_kbps);
            (old, raised, gov.floor_kbps())
        };
        if now != old {
            tracing::info!(
                "SPT-08 ladder: ABR floor {old} → {now} kbps (following the rung; \
                 the floor is a function of the picture being sent, not of the launch size)"
            );
        }
        if let Some(setpoint) = raised {
            if self.write_as_owner(|| {
                write_encoder_bitrate(&self.encoder, self.choice, setpoint, self.fps())
            }) {
                if let Some(m) = self.metrics.upgrade() {
                    m.set_abr_setpoint(setpoint);
                }
                tracing::info!(
                    "SPT-08 ladder: the setpoint was below the restored floor — raised to \
                     {setpoint} kbps (cpb {} kbit)",
                    cpb_size_kbits(setpoint, self.fps())
                );
            }
        }
        // …and move the ESTIMATOR's own lower bound with it: the governor can only be as
        // free as the estimate it is fed. Run D (2026-08-17) without this walked the
        // governor floor 4000 → 1306 kbps while GCC stayed pinned at exactly the 4000 kbps
        // `min-bitrate` set at arm time — a null result.
        if now != old {
            match self.bwe.lock().unwrap().as_ref().and_then(|w| w.upgrade()) {
                Some(bwe) => {
                    if bwe.find_property("min-bitrate").is_some() {
                        bwe.set_property("min-bitrate", now.saturating_mul(1000));
                    }
                }
                // WebTransport feedback has no estimator element to bound.
                None if self.source != RTPGCCBWE => {}
                // Warn once per session: without the estimator bound this degrades to the
                // run-D null result, indistinguishable in a report from a dead ladder.
                None => {
                    if !self
                        .bwe_warned
                        .swap(true, std::sync::atomic::Ordering::Relaxed)
                    {
                        tracing::warn!(
                            token = "abr-estimator-handle-gone",
                            "SPT-08 ladder: the ABR floor moved to {now} kbps but the \
                             rtpgccbwe handle is gone — the ESTIMATOR's min-bitrate stays at \
                             its arm-time value, so the setpoint cannot actually follow the \
                             rung below it (the amendment-5 mechanism is degraded for this \
                             session)"
                        );
                    }
                }
            }
        }
        now
    }

    /// Feed one estimate (kbps) through the governor; apply any retarget to the encoder
    /// and publish it. `from_notify` marks real-feedback observations vs tick re-observes.
    /// `share`: WebTransport FEC's repair share (`abr::Governor::set_share`), 0 on WebRTC;
    /// `queue`: the estimate is WebTransport legacy's queue bound (`abr::Governor::set_queue_bound`).
    /// Returns `true` when a bitrate write lowered the encoder's setpoint.
    fn observe(
        &self,
        est_kbps: f64,
        share: f64,
        queue: bool,
        from_notify: bool,
        now: std::time::Instant,
    ) -> bool {
        if !self.owns_encoder() {
            return false;
        }
        if from_notify
            && !self
                .first_estimate
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            tracing::info!(
                "AS-03 ABR live: first {} estimate {est_kbps:.0} kbps (feedback loop closed)",
                self.source
            );
        }
        // SPT-01: the raw pre-smoothing, pre-deadband estimate; its gap to the setpoint is
        // the governor's contribution.
        if from_notify {
            if let Some(m) = self.metrics.upgrade() {
                m.set_gcc_estimate(est_kbps);
            }
        }
        let (prev_setpoint, retarget, fec_bound) = {
            let mut gov = self.governor.lock().unwrap();
            let prev = gov.setpoint_kbps();
            // One write: a share that lowered the ceiling, or the estimate's move after it. Only
            // a real estimate carries the share; the stall-rescue tick's 0 is none.
            let cut = from_notify.then(|| gov.set_share(share, now)).flatten();
            if from_notify {
                gov.set_queue_bound(queue);
            }
            let step = gov.observe(est_kbps, now);
            (prev, step.or(cut), step.is_none() && cut.is_some())
        };
        // In `Off` the governor still tracks, but its output is discarded. `Protective`
        // and `Smooth` both retarget; they differ only in the pure governor's down policy.
        if let Some(new_kbps) = retarget.filter(|_| self.mode != AbrMode::Off) {
            return self.retarget(prev_setpoint, new_kbps, est_kbps, fec_bound)
                && new_kbps < prev_setpoint;
        }
        false
    }

    /// Write a new setpoint to the encoder and publish it (log, metric, `abr.retarget`).
    /// Writes only while this loop still owns the encoder, with the check inside the ABR
    /// write lock: an observe that passed `owns_encoder` before a takeover cleared it must
    /// not write after the reset put launch back (#1489).
    /// `fec_bound`: written only because the FEC share lowered the ceiling, not for the estimate.
    /// Returns `true` when the encoder bitrate write ran.
    fn retarget(&self, prev_setpoint: u32, new_kbps: u32, est_kbps: f64, fec_bound: bool) -> bool {
        let Some(m) = self.metrics.upgrade() else {
            return false;
        };
        {
            let _guard = m.lock_abr_write();
            if m.abr_owner() != self.id {
                return false;
            }
            write_encoder_bitrate(&self.encoder, self.choice, new_kbps, self.fps());
            m.set_abr_setpoint(new_kbps);
        }
        tracing::info!(
            "AS-03 ABR retarget ({:?}/{}): estimate {:.0} kbps → setpoint {} kbps (cpb {} kbit)",
            self.choice,
            self.codec.as_str(),
            est_kbps,
            new_kbps,
            cpb_size_kbits(new_kbps, self.fps())
        );
        if let Some(ref tx) = self.trace_tx {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            let reason = if fec_bound {
                "fec_bound"
            } else if new_kbps < prev_setpoint {
                "gcc_downshift"
            } else {
                "recover"
            };
            let payload = serde_json::json!({
                "from_kbps": prev_setpoint,
                "to_kbps": new_kbps,
                "reason": reason,
            });
            tx.try_emit(
                self.session_id.clone(),
                TraceEvent {
                    ts_unix_ms: ts,
                    event: "abr.retarget",
                    payload,
                },
            );
        }
        true
    }

    /// Per-report loop (#1376), once per WebTransport receiver report, after its estimate
    /// (`webtransport::Rate::measured`), never for the silence decay: the governor's down
    /// path, then the resolution rung. A reading taken while a step is in flight or within
    /// `LadderPlanner::STEP_SETTLE` of a step or a manual resize is the encoder restart's
    /// pause and keyframe burst, not the link, so it counts as none.
    /// Returns `true` when a bitrate write lowered the encoder's setpoint.
    fn report(&self, reading: Option<f64>, now: std::time::Instant) -> bool {
        if !self.per_report || self.mode == AbrMode::Off || !self.owns_encoder() {
            return false;
        }
        let rungs = self.rungs.lock().unwrap().clone();
        let settling = rungs.is_some_and(|r| {
            let st = r.state.lock().unwrap();
            st.in_flight || st.planner.settling(now)
        });
        let (prev, cut, rate) = {
            let mut gov = self.governor.lock().unwrap();
            let prev = gov.setpoint_kbps();
            let cut = gov.observe_report(reading.filter(|_| !settling), now);
            (prev, cut, gov.rate_kbps())
        };
        // Amendment 79: what the reports say the link carries, unclamped by the floor —
        // the only value that can tell a floor-pinned session on a good link (this rate
        // above the floor) from one whose link carries less.
        if let Some(m) = self.metrics.upgrade() {
            #[cfg(test)]
            start_pause::run(&self.session_id, start_pause::Step::BeforeRateStore);
            m.set_abr_link_rate(self.id, rate);
        }
        let mut wrote_down = false;
        if let Some(kbps) = cut {
            if self.retarget(prev, kbps, reading.unwrap_or_default(), false) && kbps < prev {
                wrote_down = true;
            }
        }
        wrote_down |= self.step_rung(now);
        wrote_down
    }

    /// Per-report loop, once per WebTransport receiver report before its reading: the hold's line
    /// (`webtransport::Rate::held`) bounds the governor's rate and setpoint at once, settling or
    /// not, and holds the resolution rung (`LadderPlanner::set_held`).
    /// Returns `true` when a bitrate write lowered the encoder's setpoint.
    fn hold(&self, line: Option<f64>, now: std::time::Instant) -> bool {
        if !self.per_report || self.mode == AbrMode::Off || !self.owns_encoder() {
            return false;
        }
        // Lock order as `step_rung`'s: rungs, then the governor.
        if let Some(rungs) = self.rungs.lock().unwrap().clone() {
            rungs
                .state
                .lock()
                .unwrap()
                .planner
                .set_held(line.is_some(), now);
        }
        let Some(line) = line else {
            self.governor.lock().unwrap().hold_off(now);
            return false;
        };
        let (prev, cut) = {
            let mut gov = self.governor.lock().unwrap();
            (gov.setpoint_kbps(), gov.hold_to(line, now))
        };
        if let Some(kbps) = cut {
            return self.retarget(prev, kbps, line, false) && kbps < prev;
        }
        false
    }

    /// Per-report loop (#1376): the resolution rung from the governor's rate
    /// ([`ladder::LadderPlanner::observe_rate`]), with the floor, the setpoint and the
    /// encoder's bitrate moved in the same action. WebRTC never calls this.
    /// Returns `true` when a bitrate write lowered the encoder's setpoint.
    fn step_rung(&self, now: std::time::Instant) -> bool {
        let Some(rungs) = self.rungs.lock().unwrap().clone() else {
            return false;
        };
        // Lock order as the window hook's: rungs, then the governor.
        let mut guard = rungs.state.lock().unwrap();
        let st = &mut *guard;
        let live = rungs.lever.current();
        if st.in_flight {
            // A step not negotiated yet: the encoder is restarting.
            if live != st.planner.res_size() {
                return false;
            }
            st.in_flight = false;
        }
        if live != st.live {
            // Every size change restarts the encoder, ours once it lands and a manual one,
            // which `sync_res` adopts when it is a rung.
            st.live = live;
            st.planner.sync_res(live);
            st.planner.mark_resized(now);
        }
        st.planner.set_res_retired(st.res_disabled);
        st.planner.set_fps_retired(st.fps_disabled);
        st.planner.set_pinned(rungs.lever.pinned());
        let rate = self.governor.lock().unwrap().rate_kbps();
        let Some(planned) = st.planner.observe_rate(rate, now) else {
            return false;
        };
        #[cfg(test)]
        start_pause::run(&self.session_id, start_pause::Step::BeforeRungWrite);
        // #1582: re-check ownership under the ABR write lock before the rung write. A
        // takeover that cleared the owner after `report`'s early check must not let this
        // step land on the launch point that takeover just wrote back.
        let Some(actuated) = self.as_owner(|| actuate(st, &*rungs.lever, planned)) else {
            return false;
        };
        let Some(ladder::PlannedStep::Resolution(d)) = actuated else {
            return false;
        };
        let (w, h) = st.planner.res_size();
        let floor_now = self.set_floor(
            rungs
                .floors
                .floor_for(w as i64 * h as i64, st.planner.fps_rung() > 0),
        );
        drop(guard);
        let (prev, cut) = {
            let mut gov = self.governor.lock().unwrap();
            (gov.setpoint_kbps(), gov.cut_to(rate, now))
        };
        let mut wrote_down = false;
        if let Some(kbps) = cut {
            if self.retarget(prev, kbps, rate, false) && kbps < prev {
                wrote_down = true;
            }
        }
        let setpoint = self.governor.lock().unwrap().setpoint_kbps();
        // #1599: a takeover that claimed the encoder between the rung write (as_owner, above)
        // and here would otherwise receive this step's floor/rung echo over the launch point
        // it just wrote. Check and publish under the same write lock take_over writes the
        // launch point under, so the check cannot go stale before the two atomic stores.
        #[cfg(test)]
        start_pause::run(&self.session_id, start_pause::Step::BeforeEchoPublish);
        if let Some(m) = self.metrics.upgrade() {
            let _guard = m.lock_abr_write();
            if m.abr_owner() == self.id {
                m.set_abr_floor(if floor_now == rungs.launch_floor_kbps {
                    0
                } else {
                    floor_now
                });
                m.set_ladder_res_rung(d.to);
            }
        }
        tracing::info!(
            "SPT-08 ladder step: resolution rung {} → {} ({}), {w}x{h}, rate {rate:.0} kbps; \
             floor {floor_now} kbps, setpoint {setpoint} kbps",
            d.from,
            d.to,
            d.reason.as_str()
        );
        if let Some(ref tx) = self.trace_tx {
            emit_ladder_step(
                tx,
                &self.session_id,
                "resolution",
                d.from as i64,
                d.to as i64,
                d.reason.as_str(),
                StepRates {
                    setpoint_kbps: setpoint as f64,
                    floor_kbps: floor_now as f64,
                },
            );
        }
        wrote_down
    }
}

/// #1376: the least time between two per-report bitrate writes on `encoder` (see `arm`).
fn report_write_gap(
    encoder: EncoderChoice,
    min_interval: std::time::Duration,
) -> std::time::Duration {
    match encoder {
        EncoderChoice::Nvenc | EncoderChoice::Va => {
            min_interval.max(std::time::Duration::from_secs(1))
        }
        EncoderChoice::Vulkan | EncoderChoice::Openh264 => std::time::Duration::ZERO,
    }
}

/// `webtransport::Rate::keyed`: a bitrate write costs `encoder` a keyframe (`report_write_gap`).
fn keyed(encoder: EncoderChoice) -> bool {
    !report_write_gap(encoder, std::time::Duration::ZERO).is_zero()
}

/// `webtransport::Rate::audio_pacing`: where a bitrate write costs a keyframe, only on request and
/// under `smooth` (#1694): `protective`'s window loop ignores the queue bound the drain needs.
fn audio_pacing(
    setting: crate::session::settings::WtAudioPacing,
    encoder: EncoderChoice,
    mode: AbrMode,
) -> bool {
    use crate::session::settings::WtAudioPacing::{Keyed, Off};
    match keyed(encoder) {
        true => setting == Keyed && mode == AbrMode::Smooth,
        false => setting != Off,
    }
}

/// Whether `encoder` accepts the live writes a retarget needs (bitrate, plus the
/// single-frame VBV/CPB cap on hardware). AS-00: a retarget that cannot also retune CPB
/// must not be applied, so a missing or read-only property disarms the governor and the
/// encoder stays at static CBR. VA drivers vary; this guard is load-bearing.
fn encoder_abr_writable(encoder: &gst::Element, choice: EncoderChoice) -> bool {
    let writable = |name: &str| {
        encoder
            .find_property(name)
            .map(|p| p.flags().contains(glib::ParamFlags::WRITABLE))
            .unwrap_or(false)
    };
    match choice {
        // Software CBR has no separate VBV property to desync: bitrate-only is safe.
        EncoderChoice::Openh264 => writable("bitrate"),
        EncoderChoice::Va => writable("bitrate") && writable("cpb-size"),
        EncoderChoice::Nvenc => writable("bitrate") && writable("vbv-buffer-size"),
        // VK-05: vulkanh264enc has no VBV/CPB property (gst-inspect 1.28.4), so
        // bitrate-only. The live-bitrate patch is H.264-only, so vulkanh265enc's `bitrate`
        // can be present but not MUTABLE_PLAYING — require live writability, not presence,
        // or an h265 Vulkan session writes an inert setpoint instead of disarming.
        EncoderChoice::Vulkan => is_mutable_playing(encoder, "bitrate"),
    }
}

/// #1805: NVENC VBV-update rule when `QUASAR_NVENC_SOFT_RETARGET` is on.
///
/// In GStreamer 1.28.8 nvcodec (`gstnv{h264,h265,av1}encoder.cpp`), writing
/// `vbv-buffer-size` sets `rc_param_updated` (`RECONFIGURE_FULL`: drain + new session +
/// IDR), whereas writing `bitrate` alone takes `RECONFIGURE_BITRATE`
/// (`NvEncReconfigureEncoder`, no IDR).
///
/// Leave `current_vbv` untouched while it stays in `[target_cpb, 3 * target_cpb]`:
/// - `current_vbv >= target_cpb`: never below one frame at the new rate (prevents VBV
///   starvation on ramp-up and `NV_ENC_ERR_INVALID_PARAM`).
/// - `current_vbv <= 3 * target_cpb`: worst-case step-down burst is capped at 3 frames
///   (50 ms at 60 fps, 25 ms at 120 fps).
///
/// Outside that band (or when `current_vbv == 0`), return to the two frames the encoder
/// starts with, so neither a launch nor a re-centre sits on an edge of the band.
fn nvenc_vbv_for_retarget(current_vbv: u32, target_cpb: u32) -> Option<u32> {
    let target = target_cpb.max(1);
    if (target..=target.saturating_mul(3)).contains(&current_vbv) {
        return None;
    }
    Some(target.saturating_mul(2))
}

/// Apply a retarget: the new CBR `kbps` plus the VBV/CPB cap (one frame on VA, two on NVENC,
/// SO-02), in the encoder's native unit. Every write is
/// writability-guarded so a read-only property never panics. The rate-control mode is
/// never touched — CBR stays CBR.
fn write_encoder_bitrate(encoder: &gst::Element, choice: EncoderChoice, kbps: u32, fps: u32) {
    write_encoder_bitrate_with(
        encoder,
        choice,
        kbps,
        fps,
        crate::session::settings::nvenc_soft_retarget(),
    );
}

/// Pure-knob core of [`write_encoder_bitrate`]: `nvenc_soft_retarget` selects whether
/// NVENC keeps `vbv-buffer-size` untouched within `[cpb, 3 * cpb]` (`QUASAR_NVENC_SOFT_RETARGET`,
/// #1805).
fn write_encoder_bitrate_with(
    encoder: &gst::Element,
    choice: EncoderChoice,
    kbps: u32,
    fps: u32,
    nvenc_soft_retarget: bool,
) {
    let set_u32 = |name: &str, v: u32| {
        if encoder
            .find_property(name)
            .map(|p| p.flags().contains(glib::ParamFlags::WRITABLE))
            .unwrap_or(false)
        {
            encoder.set_property(name, v);
        }
    };
    let set_str = |name: &str, v: &str| {
        if encoder
            .find_property(name)
            .map(|p| p.flags().contains(glib::ParamFlags::WRITABLE))
            .unwrap_or(false)
        {
            encoder.set_property_from_str(name, v);
        }
    };
    // LAB ONLY (#1810): a probe walk owns the encoder's rate.
    if crate::session::settings::probe_1810().is_some() {
        return;
    }
    let cpb = cpb_size_kbits(kbps, fps);
    match choice {
        EncoderChoice::Openh264 => set_u32("bitrate", kbps.saturating_mul(1000)), // bit/s
        // #1809: each of these writes alone restarts the GOP with an IDR in GStreamer 1.28.8
        // (`reconf`), so leaving `cpb-size` out saves no keyframe. Keep it: the element
        // answers this too-small value with 2 s of the NEW bitrate, and without the write it
        // keeps 2 s of the old one, which is 20 s after a 10x step down.
        EncoderChoice::Va => {
            set_u32("bitrate", kbps); // kbit/s
            set_u32("cpb-size", cpb); // kbits
        }
        EncoderChoice::Nvenc => {
            // nvcudah264enc wants property_from_str, matching make_nvenc_encoder.
            set_str("bitrate", &kbps.to_string()); // kbit/s
            let vbv = nvenc_vbv_kbits(kbps, fps);
            let vbv_write = if nvenc_soft_retarget {
                let current_vbv = encoder
                    .find_property("vbv-buffer-size")
                    .filter(|p| p.flags().contains(glib::ParamFlags::READABLE))
                    .and_then(|_| encoder.property_value("vbv-buffer-size").get::<u32>().ok());
                match current_vbv {
                    Some(cur) => nvenc_vbv_for_retarget(cur, cpb),
                    None => Some(vbv),
                }
            } else {
                Some(vbv)
            };
            if let Some(vbv) = vbv_write {
                set_str("vbv-buffer-size", &vbv.to_string()); // kbits
            }
        }
        // No VBV/CPB property to retune.
        EncoderChoice::Vulkan => set_u32("bitrate", kbps),
    }
}

/// SPT-08 rung 2: whether `encoder` accepts the live speed-bias write (VA `target-usage`,
/// NVENC `preset`). Probed once at engage time so a read-only property never reaches the
/// panicking `set_property_from_str` path.
fn encoder_speed_bias_writable(encoder: &gst::Element, choice: EncoderChoice) -> bool {
    let writable = |name: &str| {
        encoder
            .find_property(name)
            .map(|p| p.flags().contains(glib::ParamFlags::WRITABLE))
            .unwrap_or(false)
    };
    match choice {
        EncoderChoice::Va => writable("target-usage"),
        EncoderChoice::Nvenc => writable("preset"),
        // No live speed lever: the rung is inert and the ladder defers to bitrate.
        // openh264's `complexity` is fixed "low" at build; no Vulkan equivalent verified.
        EncoderChoice::Openh264 => false,
        EncoderChoice::Vulkan => false,
    }
}

/// SPT-08 rung 2: bias the live encoder one step faster per rung (`bias` 0 = baseline).
/// A plain property write — no caps, graph, or renegotiation change; writability-guarded,
/// and the rate-control mode is never touched.
/// - VA `target-usage` 1 (quality) … 7 (speed): `base_target_usage` + rung, clamped to 7.
/// - NVENC `preset` p1 (fastest) … p7: p4 − rung, clamped to p1.
fn write_encoder_speed_bias(
    encoder: &gst::Element,
    choice: EncoderChoice,
    bias: u8,
    base_target_usage: u32,
) {
    let set_u32 = |name: &str, v: u32| {
        if encoder
            .find_property(name)
            .map(|p| p.flags().contains(glib::ParamFlags::WRITABLE))
            .unwrap_or(false)
        {
            encoder.set_property(name, v);
        }
    };
    let set_str = |name: &str, v: &str| {
        if encoder
            .find_property(name)
            .map(|p| p.flags().contains(glib::ParamFlags::WRITABLE))
            .unwrap_or(false)
        {
            encoder.set_property_from_str(name, v);
        }
    };
    match choice {
        EncoderChoice::Va => {
            let tu = (base_target_usage + bias as u32).clamp(1, 7);
            set_u32("target-usage", tu);
            tracing::info!("SPT-08 ladder: VA target-usage → {tu} (speed-bias rung {bias})");
        }
        EncoderChoice::Nvenc => {
            const NVENC_BASE_PRESET: u8 = 4;
            let p = NVENC_BASE_PRESET.saturating_sub(bias).max(1);
            set_str("preset", &format!("p{p}"));
            tracing::info!("SPT-08 ladder: NVENC preset → p{p} (speed-bias rung {bias})");
        }
        EncoderChoice::Openh264 => { /* inert */ }
        EncoderChoice::Vulkan => { /* inert */ }
    }
}

/// SPT-04 / #328: is this window's encoder saturation FRESH (chase the raw dip) or steady
/// state (smooth it)? `state` is `(was-saturated-last-window, EWMA baseline of encode p95
/// ms)`. Fresh requires saturated plus either a transition into saturation or a p95 rising
/// past the baseline by the up-ramp's 10% margin; the EWMA (alpha 0.3) always advances, so
/// steady-state saturation settles the baseline and stops reading as rising.
fn encoder_saturation_fresh(
    saturated: bool,
    encode_p95: Option<f64>,
    state: (bool, Option<f64>),
) -> (bool, (bool, Option<f64>)) {
    let (prev_saturated, baseline) = state;
    let rising = match (encode_p95, baseline) {
        (Some(p95), Some(b)) => p95 > b * 1.10,
        _ => false,
    };
    let new_baseline = match (encode_p95, baseline) {
        (Some(p95), Some(b)) => Some(0.3 * p95 + 0.7 * b),
        (Some(p95), None) => Some(p95),
        (None, b) => b,
    };
    let transition = saturated && !prev_saturated;
    let fresh = saturated && (transition || rising);
    (fresh, (saturated, new_baseline))
}

/// Per-session state of the SPT-08 resolution/fps rungs, carried between windows.
/// Bundled so the decide-and-actuate step is a free function testable against a fake
/// lever; the `on_window` closure itself needs a live webrtcbin.
struct ResRungState {
    /// Both rungs plus the ordering policy (`fps_enabled = false` makes it exactly the
    /// resolution rung).
    planner: ladder::LadderPlanner,
    /// Sticky: the RESOLUTION lever refused a step, so that rung is retired for the
    /// session (a refusing lever cannot start working mid-session). Not the lever's
    /// `pinned` flag, which belongs to the human — the per-window `set_pinned` would clear
    /// it and telemetry would mislabel an agent failure as a user pin.
    res_disabled: bool,
    /// The same for the FPS lever, and a SEPARATE flag: the two fail independently (an
    /// image without `videorate` has a working resolution lever and no rate lever), and
    /// one shared flag silently took the whole ladder down with it.
    fps_disabled: bool,
    /// Set by a step: `set_rung` is asynchronous, so `lever.current()` can still report the
    /// previous size and a resync would drag the machine back onto the rung it just left.
    /// Cleared by the next window, or by [`AbrLoop::step_rung`] once the size has landed.
    in_flight: bool,
    /// The size [`AbrLoop::step_rung`] last saw negotiated.
    live: (i32, i32),
}

/// The rungs one [`start`] armed, shared by its window hook and [`AbrLoop::step_rung`].
struct Rungs {
    state: Mutex<ResRungState>,
    lever: Arc<EncodeResolutionLever>,
    floors: ladder::FloorFollow,
    launch_floor_kbps: u32,
}

/// One window of the resolution rung: resync to the live size, decide, actuate. `None`
/// when the machine held, was pinned/disabled, or the lever refused.
///
/// The resync is load-bearing: a manual `session_display_update` (D4) moves the size
/// underneath the machine, and without it a user who PATCHes back to the launch size gets
/// the next window stepping from the stale index. Sync ONLY when the live size differs —
/// `sync_rung` resets both dwell counters, so an unconditional call makes a contiguous
/// dwell impossible and the rung never fires.
fn observe_resolution_rung(
    st: &mut ResRungState,
    lever: &dyn ResolutionLever,
    human_pinned: bool,
    state: crate::session::adaptation::AdaptationState,
    setpoint_kbps: f64,
    floor_kbps: f64,
    now: std::time::Instant,
) -> Option<ladder::PlannedStep> {
    if st.in_flight {
        // Last window's step may not have renegotiated yet; skip the resync rather than
        // adopt the pre-step size.
        st.in_flight = false;
    } else {
        let live = lever.current();
        if st.planner.res_size() != live {
            tracing::info!(
                "SPT-08 resolution rung: the external size moved outside the ladder \
                 (now {}x{}) — resyncing the machine",
                live.0,
                live.1
            );
            st.planner.sync_res(live);
        }
    }
    // A human pin freezes the whole picture; a refused lever is retired individually so
    // the other rung keeps stepping.
    st.planner.set_res_retired(st.res_disabled);
    st.planner.set_fps_retired(st.fps_disabled);
    st.planner.set_pinned(human_pinned);
    let planned = st.planner.observe(state, setpoint_kbps, floor_kbps, now)?;
    actuate(st, lever, planned)
}

/// Apply a step the planner already committed. `None` when the lever refused it; that
/// lever is then retired for the session.
fn actuate(
    st: &mut ResRungState,
    lever: &dyn ResolutionLever,
    planned: ladder::PlannedStep,
) -> Option<ladder::PlannedStep> {
    let (what, actuated) = match planned {
        ladder::PlannedStep::Resolution(_) => {
            let (w, h) = st.planner.res_size();
            (format!("{w}x{h}"), lever.set_rung(w, h))
        }
        ladder::PlannedStep::Fps(_) => {
            let fps = st.planner.fps();
            (format!("{fps} fps"), lever.set_fps(fps))
        }
    };
    match actuated {
        Ok(_) => {
            st.in_flight = true;
            Some(planned)
        }
        Err(e) => {
            // A refusing lever never gets a second chance (retrying every window spams the
            // log and desyncs the machine). Retire ONLY the lever that refused.
            let which = match planned {
                ladder::PlannedStep::Resolution(_) => {
                    st.res_disabled = true;
                    "resolution"
                }
                ladder::PlannedStep::Fps(_) => {
                    st.fps_disabled = true;
                    "fps"
                }
            };
            tracing::warn!(
                token = "abr-rung-retired",
                "SPT-08 ladder: the {which} lever refused {what} ({e:#}) — the {which} rung is \
                 retired for this session; the other rung is unaffected"
            );
            None
        }
    }
}

/// Amendment 5: the absolute floor for this session. Only a host/env floor qualifies
/// (`QUASAR_ABR_FLOOR_KBPS` / the `abr_floor_kbps` host setting); the profile's
/// `stream.abr_floor_kbps` describes the picture that profile renders, so it is the launch
/// rung's floor and travels with the rung ([`ladder::FloorFollow`]).
///
/// MUST read the two inputs separately, never the merged
/// [`SessionConfig::abr_floor_kbps`] in which a non-zero wire floor wins — that made the
/// host floor unreachable on every profile-launched session. Guarded by
/// `only_a_host_floor_is_absolute`.
fn operator_floor(cfg: &SessionConfig) -> Option<u32> {
    cfg.host_abr_floor_kbps.filter(|&n| n > 0)
}

/// D6 `abr.ladder.step` context: the governor's bitrate at an actuated rung change.
/// Both numbers are needed — a setpoint that did not move after a step is a choice above
/// the floor and a pin at it, and since amendment 5 the floor is not a session constant.
#[derive(Debug, Clone, Copy)]
struct StepRates {
    setpoint_kbps: f64,
    floor_kbps: f64,
}

fn emit_ladder_step(
    trace_tx: &TraceTx,
    session_id: &str,
    rung: &str,
    from: i64,
    to: i64,
    reason: &str,
    rates: StepRates,
) {
    let StepRates {
        setpoint_kbps,
        floor_kbps,
    } = rates;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    trace_tx.try_emit(
        session_id.to_string(),
        TraceEvent {
            ts_unix_ms: ts,
            event: "abr.ladder.step",
            payload: serde_json::json!({
                "rung": rung, "from": from, "to": to,
                "reason": reason, "setpoint_kbps": setpoint_kbps.round() as i64,
                // The floor IN EFFECT after this step (see `StepRates`).
                "floor_kbps": floor_kbps.round() as i64,
            }),
        },
    );
}

const WEBRTC_PACER_PROPS: [&str; 4] = [
    "pacing-factor",
    "max-carry-ticks",
    "max-queue-ms",
    "rtx-lead",
];

/// Applies the configured `QUASAR_WEBRTC_PACER` properties to `rtpgccbwe`, checking that all
/// four properties exist first so an older plugin image never gets a partial override or a
/// false "applied" log. Returns `true` when all four properties were written.
pub(super) fn apply_webrtc_pacer(
    bwe: &gst::Element,
    pacer: crate::session::settings::WebRtcPacer,
    session_id: &str,
) -> bool {
    let missing: Vec<&str> = WEBRTC_PACER_PROPS
        .into_iter()
        .filter(|name| bwe.find_property(name).is_none())
        .collect();
    if !missing.is_empty() {
        if pacer != crate::session::settings::WebRtcPacer::default() {
            tracing::warn!(
                token = "abr-webrtc-pacer-unsupported",
                session_id = %session_id,
                missing = ?missing,
                pacing_factor = pacer.pacing_factor,
                max_carry_ticks = pacer.max_carry_ticks,
                max_queue_ms = pacer.max_queue_ms,
                rtx_lead = pacer.rtx_lead,
                "AS-03: rtpgccbwe lacks pacer properties; skipping QUASAR_WEBRTC_PACER override"
            );
        }
        return false;
    }
    bwe.set_property("pacing-factor", pacer.pacing_factor);
    bwe.set_property("max-carry-ticks", pacer.max_carry_ticks);
    bwe.set_property("max-queue-ms", pacer.max_queue_ms);
    bwe.set_property("rtx-lead", pacer.rtx_lead);
    if pacer != crate::session::settings::WebRtcPacer::default() {
        tracing::info!(
            token = "abr-webrtc-pacer",
            session_id = %session_id,
            pacing_factor = pacer.pacing_factor,
            covers_fec = pacer.covers_fec,
            max_carry_ticks = pacer.max_carry_ticks,
            max_queue_ms = pacer.max_queue_ms,
            rtx_lead = pacer.rtx_lead,
            "AS-03: applying QUASAR_WEBRTC_PACER override"
        );
    }
    true
}

/// `rtpulpfecenc`'s `pt` for a peer that took no ULPFEC: it then sends no FEC, whatever its
/// `percentage`.
const FEC_PT_NONE: u32 = 255;
/// The upper bound of `rtpgccbwe`'s `pacing-factor`.
const MAX_PACING_FACTOR: f64 = 10.0;

/// The `pacing-factor` that leaves media the headroom `pacer` gives it once the FEC packets
/// share the pacer.
fn pacing_factor_with_fec(
    pacer: crate::session::settings::WebRtcPacer,
    fec_pt: u32,
    fec_percentage: u32,
) -> f64 {
    if !pacer.covers_fec || fec_pt == FEC_PT_NONE || fec_percentage == 0 {
        return pacer.pacing_factor;
    }
    // A share of packets, each as long as the longest it protects: at low bitrates, where a frame
    // is a few packets and the last is short, FEC is more of the bytes than this.
    (pacer.pacing_factor * f64::from(100 + fec_percentage) / 100.0).min(MAX_PACING_FACTOR)
}

/// Keeps one transport's pacing rate above media plus FEC (#1756): `webrtcbin` puts its FEC
/// encoder in front of `rtpgccbwe`, so the pacer carries both.
///
/// Read from the encoder, never from the transceiver's `fec-percentage` alone: that is 100 with
/// FEC off, and stays set for a peer that took no ULPFEC. Both handles are weak: closures on
/// the elements hold this.
struct FecPacing {
    configured: crate::session::settings::WebRtcPacer,
    session_id: String,
    pacer: Mutex<Option<glib::WeakRef<gst::Element>>>,
    fec: Mutex<Option<glib::WeakRef<gst::Element>>>,
}

impl FecPacing {
    /// Follow the FEC encoder `webrtcbin` adds, before or after it asks for the pacer. Of two,
    /// the last added wins; there is one per RTP transceiver, and this transport sends only video.
    fn watch(self: &Arc<Self>, webrtc: &gst::Element) {
        let Some(bin) = webrtc.downcast_ref::<gst::Bin>() else {
            return;
        };
        let this = self.clone();
        bin.connect_deep_element_added(move |_, _, element| {
            if element.factory().is_none_or(|f| f.name() != "rtpulpfecenc") {
                return;
            }
            *this.fec.lock().unwrap() = Some(element.downgrade());
            for property in ["pt", "percentage"] {
                let this = this.clone();
                element.connect_notify(Some(property), move |_, _| this.apply());
            }
            this.apply();
        });
    }

    fn apply(&self) {
        // Held across the write: of two changes at once, the last to write has read both.
        let pacer = self.pacer.lock().unwrap();
        let fec = self.fec.lock().unwrap().as_ref().and_then(|e| e.upgrade());
        let (Some(pacer), Some(fec)) = (pacer.as_ref().and_then(|e| e.upgrade()), fec) else {
            return;
        };
        let percentage = fec.property::<u32>("percentage");
        let factor = pacing_factor_with_fec(self.configured, fec.property("pt"), percentage);
        if pacer.property::<f64>("pacing-factor") == factor {
            return;
        }
        pacer.set_property("pacing-factor", factor);
        tracing::info!(
            token = "abr-webrtc-pacer-fec",
            session_id = %self.session_id,
            configured_pacing_factor = self.configured.pacing_factor,
            pacing_factor = factor,
            fec_percentage = percentage,
            "{}",
            if factor == self.configured.pacing_factor {
                "WebRTC pacing rate back to the configured factor: no FEC is sent"
            } else {
                "WebRTC pacing rate raised to cover media plus FEC"
            }
        );
    }
}

/// Resends may take this share of the bitrate (#1963). `rtprtxsend` answers every request and
/// has no limit of its own: on a full link its resends are lost and asked for again, and they
/// keep the link full with the encoder at its floor.
const RTX_SHARE: f64 = 0.25;
/// Unused share is saved up for this long, so the repairs of a 200 ms outage leave at once.
const RTX_CREDIT: std::time::Duration = std::time::Duration::from_secs(1);

/// The resends one transport may still make, in bits. Starts full.
struct RtxBudget {
    bits: f64,
    at: std::time::Instant,
}

impl RtxBudget {
    fn new(now: std::time::Instant) -> Self {
        RtxBudget {
            bits: f64::INFINITY,
            at: now,
        }
    }

    /// Whether a resend of `packet_bits` fits at `kbps`; takes it when it does.
    fn take(&mut self, kbps: u32, packet_bits: f64, now: std::time::Instant) -> bool {
        let rate = f64::from(kbps) * 1000.0 * RTX_SHARE;
        let earned = rate * now.saturating_duration_since(self.at).as_secs_f64();
        self.at = now;
        self.bits = (self.bits + earned).min(rate * RTX_CREDIT.as_secs_f64());
        if self.bits < packet_bits {
            return false;
        }
        self.bits -= packet_bits;
        true
    }
}

/// Drop the retransmission requests that would take resends past [`RTX_SHARE`] of `kbps()`.
/// The request does not say how large the packet is, so each counts as a full one. The browser
/// asks again for what it still misses.
fn limit_resends(
    bwe: &gst::Element,
    rtp_mtu: u32,
    session_id: String,
    kbps: impl Fn() -> u32 + Send + Sync + 'static,
) {
    // LAB ONLY (#1963)
    if !crate::session::settings::arm_1810('r') {
        return;
    }
    let Some(pad) = bwe.static_pad("src") else {
        return;
    };
    let packet_bits = f64::from(rtp_mtu) * 8.0;
    let budget = Mutex::new(RtxBudget::new(std::time::Instant::now()));
    let said = std::sync::Once::new();
    pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
        let asks = info.event().is_some_and(|e| {
            e.structure()
                .is_some_and(|s| s.name() == "GstRTPRetransmissionRequest")
        });
        let now = std::time::Instant::now();
        if !asks || budget.lock().unwrap().take(kbps(), packet_bits, now) {
            return gst::PadProbeReturn::Ok;
        }
        said.call_once(|| {
            tracing::info!(
                token = "abr-resends-limited",
                session_id = %session_id,
                "the browser asks for more resends than {:.0} % of the bitrate; the rest are \
                 left out (said once per transport)",
                RTX_SHARE * 100.0
            );
        });
        gst::PadProbeReturn::Drop
    });
}

/// Arm the AS-03 ABR governor on `webrtc`'s send path, retargeting `encoder`. Knobs:
/// `QUASAR_ABR`, `QUASAR_ABR_MODE`.
///
/// No-op (static CBR) when the mode selects disarm, when `rtpgccbwe` is absent from the
/// image, or when the encoder won't take live bitrate+CPB writes — each disarm logs once.
/// Otherwise `request-aux-sender` hands webrtcbin a per-session `rtpgccbwe` bound to
/// `[floor, ceiling]` and each `estimated-bitrate` notification runs the governor.
#[allow(clippy::too_many_arguments)]
pub(super) fn enable_abr(
    webrtc: &gst::Element,
    encoder: &gst::Element,
    cfg: &SessionConfig,
    session_metrics: Arc<SessionMetrics>,
    trace_tx: TraceTx,
    session_id: String,
    // The session's external-resolution lever, or `None` when this encode path has no
    // live-resize (Vulkan) — then the resolution rung is inert and says so once.
    lever: Option<Arc<EncodeResolutionLever>>,
    encoder_gate: Arc<super::webrtc_transport::VideoEncoderGate>,
) -> Option<u64> {
    let mode = cfg.abr_mode;
    // #502: a rung armed on this host that this session's mode cannot run is the last
    // silent ladder gate — say it before any early return, in the log of the session that
    // was expected to step.
    if let Some(why) = cfg.ladder_gate_warning() {
        tracing::warn!(token = "abr-disarmed", "{why}");
    }
    let host = cfg.ladder;
    let session = host.for_session(cfg.webtransport);
    let origin = |set: bool, changed: bool| match (set, changed) {
        (true, _) => "set on the host",
        (false, true) => "WebTransport default",
        (false, false) => "default",
    };
    tracing::info!(
        token = "abr-ladder-effective",
        "SPT-08 ladder for this session: resolution rung {} ({}), order {} ({}), \
         fps rung {}, floor follows rung {}, abr_mode {}, transport {}",
        if session.resolution_enabled {
            "on"
        } else {
            "off"
        },
        origin(
            host.resolution_set,
            session.resolution_enabled != host.resolution_enabled
        ),
        session.order.as_str(),
        origin(host.order_set, session.order != host.order),
        if session.fps_enabled { "on" } else { "off" },
        session.floor_follows_rung,
        mode.as_str(),
        if cfg.webtransport {
            "webtransport"
        } else {
            "webrtc"
        },
    );
    if gst::ElementFactory::find("rtpgccbwe").is_none() {
        tracing::warn!(
            token = "abr-rtpgccbwe-missing",
            "AS-03 ABR ({}) requested but `rtpgccbwe` is not registered (gst-plugins-rs \
             `rtp` plugin missing from the image) — GCC telemetry unavailable; encoder \
             stays at static CBR",
            mode.as_str()
        );
        return None;
    }
    let pacer = cfg.webrtc_pacer;
    let fec_pacing = Arc::new(FecPacing {
        configured: pacer,
        session_id: session_id.clone(),
        pacer: Mutex::new(None),
        fec: Mutex::new(None),
    });
    let (abr_loop, plan) = arm(
        encoder,
        cfg,
        session_metrics,
        trace_tx,
        session_id,
        lever,
        RTPGCCBWE,
    )?;
    let loop_id = abr_loop.id;
    let choice = cfg.encoder;
    let codec = cfg.stream.codec;
    let fps = abr_loop.fps();
    let rtp_mtu = cfg.rtp_mtu;
    let floor_bps = (plan.launch_floor_kbps as u64).saturating_mul(1000);
    let ceiling_bps = (plan.ceiling_kbps as u64).saturating_mul(1000);

    fec_pacing.watch(webrtc);
    // webrtcbin emits request-aux-sender once per send RTP session (one transport under
    // max-bundle). Guard to exactly one rtpgccbwe so two estimators can never fight over
    // the same encoder.
    let created = Arc::new(std::sync::atomic::AtomicBool::new(false));
    webrtc.connect("request-aux-sender", false, move |_values| {
        if created.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return None; // already wired — let webrtcbin use its default for any extra session
        }
        let bwe = match gst::ElementFactory::make("rtpgccbwe").build() {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(
                    token = "abr-rtpgccbwe-build-failed","AS-03: rtpgccbwe build failed: {e}; ABR disarmed for this session");
                return None;
            }
        };
        if apply_webrtc_pacer(&bwe, pacer, &fec_pacing.session_id) {
            *fec_pacing.pacer.lock().unwrap() = Some(bwe.downgrade());
            fec_pacing.apply();
        }
        let rate_loop = abr_loop.clone();
        limit_resends(&bwe, rtp_mtu, fec_pacing.session_id.clone(), move || {
            // `Off` leaves the encoder at the launch rate whatever the governor says.
            match rate_loop.mode {
                AbrMode::Off => (ceiling_bps / 1000) as u32,
                _ => rate_loop.governor.lock().unwrap().setpoint_kbps(),
            }
        });
        // Keep the estimator's own search within the tier bounds (bps); guarded in case a
        // future plugin rev renames these.
        if bwe.find_property("min-bitrate").is_some() {
            bwe.set_property("min-bitrate", floor_bps as u32);
        }
        if bwe.find_property("max-bitrate").is_some() {
            bwe.set_property("max-bitrate", ceiling_bps as u32);
        }
        // Seed the initial estimate AT THE CEILING. Unseeded, rtpgccbwe starts at
        // min-bitrate and ramps, throttling every session to the floor for its first ~30 s
        // on a clean LAN (measured). Seeded, it only walks down on real congestion.
        if bwe.find_property("estimated-bitrate").is_some() {
            bwe.set_property("estimated-bitrate", ceiling_bps as u32);
        }

        // Weak handle, so a ladder-driven floor move can lower `min-bitrate` too (see
        // `AbrLoop::set_floor`). Weak because the notify closure below holds a strong
        // `Arc<AbrLoop>` — a strong handle back is a ref cycle.
        *abr_loop.bwe.lock().unwrap() = Some(bwe.downgrade());

        // Fast path: react within the 2 s hysteresis while estimates are changing.
        let notify_loop = abr_loop.clone();
        bwe.connect_notify(Some("estimated-bitrate"), move |bwe, _pspec| {
            // `estimated-bitrate` is bits/s; the governor works in kbps.
            let est_bps: u32 = bwe.property("estimated-bitrate");
            let lowered = notify_loop.observe(
                est_bps as f64 / 1000.0,
                0.0,
                false,
                true,
                std::time::Instant::now(),
            );
            if lowered
                && notify_loop.mode == AbrMode::Smooth
                && crate::session::settings::arm_1810('c')
            {
                let bwe = bwe.downgrade();
                reobserve_later(&notify_loop, move || {
                    let est_bps: u32 = bwe.upgrade()?.property("estimated-bitrate");
                    Some(est_bps as f64 / 1000.0)
                });
            }
        });
        // Weak ref inside the deferred starter so holding it on `encoder_gate` before an
        // answer accepts video never cycles with `webrtcbin` (its parent bin).
        let tick_bwe = bwe.downgrade();
        let abr_loop = abr_loop.clone();
        let plan = plan.clone();
        encoder_gate.arm_abr(move |gate| {
            if gate.is_retired() {
                return;
            }
            let Some(tick_bwe) = tick_bwe.upgrade() else {
                return;
            };
            let armed = start(
                &abr_loop,
                &plan,
                Box::new(move || tick_bwe.property::<u32>("estimated-bitrate") as f64 / 1000.0),
                Claim::Take,
            );
            // Only when it really took the encoder and registered its hooks: a start can be
            // refused (a teardown won the race), and then no ABR exists to claim.
            if armed {
                tracing::info!(
                    "AS-03 ABR armed (mode={}): rtpgccbwe → {:?} encoder, codec={}, bounds [{}, {}] kbps @ {} fps",
                    mode.as_str(),
                    choice,
                    codec.as_str(),
                    floor_bps / 1000,
                    ceiling_bps / 1000,
                    fps
                );
            }
        });
        Some(bwe.to_value())
    });
    Some(loop_id)
}

/// Feed the governor `estimate()` again once [`abr::CONFIRM_AFTER`] has passed since a step
/// down: an estimator pinned at its floor notifies nobody, and the next drain tick can be 5 s
/// away (#1810). Runs on the system clock's thread and holds the loop weakly, so a session
/// that ends first leaves nothing behind.
fn reobserve_later(
    abr_loop: &Arc<AbrLoop>,
    estimate: impl FnOnce() -> Option<f64> + Send + 'static,
) {
    let clock = gst::SystemClock::obtain();
    let wait = gst::ClockTime::try_from(abr::CONFIRM_AFTER).expect("one second");
    let abr_loop = Arc::downgrade(abr_loop);
    let scheduled = clock
        .new_single_shot_id(clock.time() + wait)
        .wait_async(move |_, _, _| {
            if let (Some(abr_loop), Some(est)) = (abr_loop.upgrade(), estimate()) {
                abr_loop.observe(est, 0.0, false, false, std::time::Instant::now());
            }
        });
    if let Err(e) = scheduled {
        tracing::debug!("ABR re-observe not scheduled ({e:?}); the drain tick covers it");
    }
}

/// The resolution/fps rungs' lever, config and sizes, when either rung is armed.
type RungSeed = (
    Arc<EncodeResolutionLever>,
    ladder::LadderConfig,
    Vec<(i32, i32)>,
);

/// What [`arm`] resolved for the hooks [`start`] registers: the ladder's rungs, levers and
/// floor policy, built once per transport.
#[derive(Clone)]
struct Plan {
    mode: AbrMode,
    choice: EncoderChoice,
    ladder_cfg: Option<ladder::LadderConfig>,
    ladder_encoder: gst::Element,
    base_target_usage: u32,
    res_rung_seed: Option<RungSeed>,
    floor_follow: ladder::FloorFollow,
    launch_fps: i32,
    ceiling_kbps: u32,
    launch_floor_kbps: u32,
    trace_tx: TraceTx,
    session_id: String,
    /// What a takeover from another loop writes back ([`take_over`]).
    launch_cfg: Arc<SessionConfig>,
    abr_cfg: abr::AbrConfig,
    lever: Option<Arc<EncodeResolutionLever>>,
}

/// Build one transport's governor loop on `encoder`; `None` when the encoder takes no live
/// writes. `source` names the estimator in the log. Nothing runs until [`start`].
fn arm(
    encoder: &gst::Element,
    cfg: &SessionConfig,
    session_metrics: Arc<SessionMetrics>,
    trace_tx: TraceTx,
    session_id: String,
    lever: Option<Arc<EncodeResolutionLever>>,
    source: &'static str,
) -> Option<(Arc<AbrLoop>, Plan)> {
    let mode = cfg.abr_mode;
    // Both modes need ceiling/floor/fps: `Off` still bounds the rtpgccbwe estimator and
    // still runs a Governor so the tick stall-rescue can re-observe (its output is
    // discarded in `AbrLoop::observe`).
    let mut abr_cfg = match cfg.abr_config() {
        Some(c) => c,
        None => {
            let ceiling = cfg.stream.bitrate_kbps;
            let fps = cfg.stream.fps.max(1) as u32;
            abr::AbrConfig::new(ceiling.saturating_sub(1).max(500), ceiling, fps)
        }
    };
    // #1376: WebTransport's receiver reports drive `smooth` per report. A live bitrate
    // write re-initialises NVENC (the VBV write is an rc-param change) and VA (any
    // rate-control write), each with a keyframe, so those are written at most once per
    // `min_interval` and never more than once a second, whatever that knob says; the Vulkan
    // encoders' write is rate-control only (`deploy/patches/vulkan/README.md`, rc-fix), and
    // openh264enc's (`gstopenh264enc.cpp` `handle_frame`) is a `SetOption` that
    // `WelsEncoderParamAdjust` applies without the reset that would force an IDR.
    if source != RTPGCCBWE && mode == AbrMode::Smooth {
        abr_cfg.per_report = Some(report_write_gap(cfg.encoder, abr_cfg.min_interval));
        abr_cfg.legacy_readings =
            crate::session::settings::wt_capacity() == crate::session::settings::WtCapacity::Legacy;
    }

    if mode != AbrMode::Off && !encoder_abr_writable(encoder, cfg.encoder) {
        tracing::warn!(
            token = "abr-encoder-not-retargetable",
            "AS-03 ABR ({}) requested but the {:?} encoder will not accept live \
             bitrate+CPB writes — disarming; encoder stays at static CBR",
            mode.as_str(),
            cfg.encoder
        );
        return None;
    }

    let choice = cfg.encoder;
    let fps = abr_cfg.fps;
    // SPT-08 ladder config: `Some` in Smooth mode whenever any rung is armed (#502;
    // `abr_ladder=false` only retires the speed-bias rung, via `max_bias = 0`).
    let ladder_cfg = cfg.ladder_config();
    // Amendment 5 floor policy, built once so it is a `Copy` value the `on_window` closure
    // can hold and is anchored on the same launch floor the governor was built with. With
    // no ladder config `FloorFollow::floor_for` returns the launch floor verbatim.
    let launch_floor_kbps = abr_cfg.floor_kbps;
    let floor_follow = ladder::FloorFollow {
        enabled: ladder_cfg.map(|lc| lc.floor_follows_rung).unwrap_or(false),
        launch_floor_kbps,
        operator_floor_kbps: operator_floor(cfg),
        ceiling_kbps: abr_cfg.ceiling_kbps,
        launch_px: cfg.stream.width as i64 * cfg.stream.height as i64,
        exponent: ladder_cfg
            .map(|lc| lc.res.exponent)
            .unwrap_or(ladder::ResolutionPolicy::DEFAULT_EXPONENT),
    };
    // D7: the fps rung's rung-0 and ceiling. Not `abr_cfg.fps`, which is the governor's
    // CPB divisor and moves with the rung.
    let launch_fps = cfg.stream.fps;
    let ladder_encoder = encoder.clone();
    let base_target_usage = cfg.target_usage;
    // SPT-08 rung 4: resolve once here, so an invalid policy or a lever-less path is
    // reported at arm time rather than silently per-window.
    //
    // Either rung is enough to build it: the planner carries both levers, and gating on
    // `resolution_enabled` alone made `abr_ladder_fps=1` a silent no-op. Fps-only seeds
    // the resolution lever RETIRED (`res_disabled`) so every window falls through to fps.
    let res_rung_seed = ladder_cfg
        .filter(|lc| lc.resolution_enabled || lc.fps_enabled)
        .and_then(|lc| match lever.clone() {
            None => {
                tracing::info!(
                    "SPT-08 resolution/fps rungs requested but this session has no live-resize \
                     lever ({:?}) — both rungs inert for the session",
                    cfg.encoder
                );
                None
            }
            Some(l) => {
                let rungs = l.available_rungs();
                // The resolution policy also feeds the fps rung (same comfort table and
                // dwell thresholds), so an invalid policy disables both, fps-only included.
                match lc.res.validate(&rungs, abr_cfg.ceiling_kbps) {
                    Ok(()) => Some((l, lc, rungs)),
                    Err(why) => {
                        tracing::warn!(
                            token = "abr-resolution-policy-invalid",
                            "SPT-08 resolution + fps rungs DISABLED for this session: invalid \
                             resolution policy ({why})"
                        );
                        None
                    }
                }
            }
        });
    // Cloned before `trace_tx` / `session_id` move into the `AbrLoop` below.
    let trace_tx_for_ladder = trace_tx.clone();
    let session_id_for_ladder = session_id.clone();
    // Publish the ceiling as the initial setpoint when no other loop currently owns the
    // encoder (launch or post-reset), so building a replacement WebRTC transport while
    // WebTransport owns ABR does not overwrite the active owner's live setpoint (#1781 S1).
    if session_metrics.abr_owner() == 0 {
        session_metrics.set_abr_setpoint(abr_cfg.ceiling_kbps);
    }
    let codec = cfg.stream.codec;
    let abr_loop = Arc::new(AbrLoop {
        governor: Mutex::new(abr::Governor::new(abr_cfg, std::time::Instant::now())),
        encoder: encoder.clone(),
        choice,
        codec,
        fps: std::sync::atomic::AtomicU32::new(fps),
        metrics: Arc::downgrade(&session_metrics),
        first_estimate: std::sync::atomic::AtomicBool::new(false),
        mode,
        trace_tx: Some(trace_tx),
        session_id,
        bwe: Mutex::new(None),
        bwe_warned: std::sync::atomic::AtomicBool::new(false),
        source,
        id: NEXT_LOOP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        rungs: Mutex::new(None),
        per_report: abr_cfg.per_report.is_some(),
    });

    let plan = Plan {
        mode,
        choice,
        ladder_cfg,
        ladder_encoder,
        base_target_usage,
        res_rung_seed,
        floor_follow,
        launch_fps,
        ceiling_kbps: abr_cfg.ceiling_kbps,
        launch_floor_kbps,
        trace_tx: trace_tx_for_ladder,
        session_id: session_id_for_ladder,
        launch_cfg: Arc::new(cfg.clone()),
        abr_cfg,
        lever,
    };
    Some((abr_loop, plan))
}

/// A step inside [`start`] (and [`AbrLoop::step_rung`]) a test can hold the thread at, once,
/// so that a second owner or a teardown lands in the middle of it (#1295, #1582, #1599). The
/// windows are too narrow to hit by timing: `BeforeClaim` is the gap between a re-take's
/// `orphaned()` read and its claim, `BeforeHooks` the one between the claim and the hooks that
/// hold the encoder, `BeforeRungWrite` the one between the rung planner's decision and the
/// lever write, `BeforeEchoPublish` the one between that write and the step's floor/rung echo
/// publish, and `BeforeLaunchWrite` the one in [`take_over`] after it dropped the previous
/// loop's window hook and before it writes the launch point. Armed for one session id only,
/// so the other tests in this binary never reach it. Armings are kept per (step, session):
/// tests run in parallel, and a single slot let one test's `arm` overwrite another's before
/// its `start` reached the step.
#[cfg(test)]
pub(crate) mod start_pause {
    use std::sync::Mutex;

    #[derive(Clone, Copy, PartialEq, Eq)]
    // Each step is named for the point it pauses before.
    #[allow(clippy::enum_variant_names)]
    pub(crate) enum Step {
        BeforeClaim,
        BeforeHooks,
        /// [`super::AbrLoop::report`], after its owner check and before it stores the link rate.
        BeforeRateStore,
        /// [`super::AbrLoop::step_rung`], after the planner planned a rung step and before
        /// the lever write (#1582).
        BeforeRungWrite,
        /// [`super::AbrLoop::step_rung`], after the rung write and the floor move but before
        /// it publishes the floor/rung echo to the metrics (#1599).
        BeforeEchoPublish,
        /// [`super::take_over`], after dropping the previous loop's window hook and before
        /// writing the launch point (#1582).
        BeforeLaunchWrite,
    }

    type Hook = Box<dyn Fn() + Send + Sync>;

    static ARMED: Mutex<Vec<(Step, String, Hook)>> = Mutex::new(Vec::new());

    /// Run `hook` once, when [`super::start`] for `session_id` reaches `step`.
    pub(crate) fn arm(session_id: &str, step: Step, hook: impl Fn() + Send + Sync + 'static) {
        let mut armed = ARMED.lock().unwrap();
        armed.retain(|(at, for_session, _)| !(*at == step && for_session == session_id));
        armed.push((step, session_id.to_string(), Box::new(hook)));
    }

    pub(super) fn run(session_id: &str, step: Step) {
        let hook = {
            let mut armed = ARMED.lock().unwrap();
            armed
                .iter()
                .position(|(at, for_session, _)| *at == step && for_session == session_id)
                .map(|i| armed.remove(i).2)
        };
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// How a [`start`] takes the encoder.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Claim {
    /// An explicit start — a transport's first estimate, or a client's: the last one to
    /// start drives the encoder.
    Take,
    /// The re-take of an encoder nobody owns ([`AbrLoop::orphaned`]). A loop that started
    /// in the window between that read and this claim owns it now, and this one must let
    /// it be (#1295).
    IfFree,
}

/// Register the loop's per-window hooks: the stall-rescue tick, which re-observes
/// `estimate()`, and in Smooth mode the adaptation hint and the ladder; and make this loop
/// the encoder's one writer. Hooks and owner are both single on `SessionMetrics`, so the
/// transport that starts last drives the encoder.
///
/// Its governor must match the encoder when it starts. It does not after another loop
/// owned the encoder, or when this loop drove it and then lost it to nobody (a transport
/// replacement put the encoder back at launch): both start from the launch point.
fn start(
    abr_loop: &Arc<AbrLoop>,
    plan: &Plan,
    estimate: Box<dyn Fn() -> f64 + Send + Sync>,
    claim: Claim,
) -> bool {
    let Some(m) = abr_loop.metrics.upgrade() else {
        return false;
    };
    #[cfg(test)]
    start_pause::run(&abr_loop.session_id, start_pause::Step::BeforeClaim);
    let previous = match claim {
        Claim::Take => {
            let previous = m.abr_owner();
            m.claim_abr(abr_loop.id);
            previous
        }
        // #1295: a loop that started in the window between the `orphaned()` read that sent
        // us here and this claim owns the encoder now, and must keep it. Losing is not an
        // error: nothing is registered, nothing is written.
        Claim::IfFree => {
            if !m.claim_abr_if_free(abr_loop.id) {
                return false;
            }
            // Won from 0: nobody owned it, so there is no other loop's write to undo.
            0
        }
    };
    let drove = abr_loop
        .first_estimate
        .load(std::sync::atomic::Ordering::Relaxed);
    if previous != abr_loop.id && (previous != 0 || drove) {
        take_over(abr_loop, plan, &m);
    }
    #[cfg(test)]
    start_pause::run(&abr_loop.session_id, start_pause::Step::BeforeHooks);
    let Plan {
        mode,
        choice,
        ladder_cfg,
        ladder_encoder,
        base_target_usage,
        res_rung_seed,
        floor_follow,
        launch_fps,
        ceiling_kbps,
        launch_floor_kbps,
        trace_tx: trace_tx_for_ladder,
        session_id: session_id_for_ladder,
        abr_cfg,
        ..
    } = plan.clone();
    // Stall rescue: an estimator may notify only on CHANGE (`rtpgccbwe` does), and GCC pins its estimate under
    // sustained loss and at max-bitrate, so a notification-only governor strands
    // mid-descent or mid-recovery (both measured). Re-observe on the existing
    // heartbeat-drain (~5 s); the hook dies with `SessionMetrics`, so there is no
    // per-session thread and no teardown plumbing.
    let tick_loop = abr_loop.clone();
    if !m.set_on_drain(
        abr_loop.id,
        Box::new(move || {
            tick_loop.observe(estimate(), 0.0, false, false, std::time::Instant::now());
        }),
    ) {
        // Refused only when a teardown (or another loop) took the encoder while this one was
        // claiming it: the hooks were already cleared, and one installed now would rebuild
        // the encoder → probe → metrics → hook → encoder cycle the teardown broke, keeping
        // the encoder alive for good (#1295). Nothing is left to register or drive.
        //
        // Deliberately no window hook either from here on: the caller reports "not armed".
        return false;
    }

    // SPT-04: in Smooth mode derive the governor's per-window AdaptationHint from the
    // SPT-03 classifier label plus a rolling encode-time baseline, for the NEXT
    // observe. #328: a steady Renoir at its ceiling trips `encoder_saturated` every
    // window, so saturation counts as fresh only on a transition or a rising p95.
    if mode == AbrMode::Smooth {
        let hint_loop = abr_loop.clone();
        // SPT-08: the ladder MUST share this same `on_window` closure — the slot is
        // single-registration, last wins, so a second hook would silently replace this
        // one. The speed-bias rung engages only when the rung is armed (`max_bias > 0`)
        // and the encoder takes the live write; bitrate stays the governor's, and the
        // resolution/fps rungs are seeded below independently of this rung.
        let ladder_state = ladder_cfg
            .filter(|lc| lc.max_bias > 0)
            .filter(|_| encoder_speed_bias_writable(&ladder_encoder, choice))
            .map(|lc| {
                tracing::info!(
                    "SPT-08 ladder engaged ({:?}): encoder speed-bias rung active \
                     (max {} steps); fps rung {}, resolution rung {} (deferred — not actuated)",
                    choice,
                    lc.max_bias,
                    if lc.fps_enabled { "requested" } else { "off" },
                    if lc.resolution_enabled {
                        "requested"
                    } else {
                        "off"
                    },
                );
                Mutex::new(ladder::Ladder::new(lc))
            });
        let res_state = res_rung_seed.clone().map(|(lever, lc, rungs)| {
            let policy = lc.res;
            let mut planner = ladder::LadderPlanner::new(
                &lc,
                rungs.clone(),
                launch_fps,
                ceiling_kbps,
                std::time::Instant::now(),
            );
            if abr_cfg.per_report.is_some() {
                planner.set_per_report();
            }
            tracing::info!(
                "SPT-08 ladder rungs ENGAGED: resolution rung {}, {} rungs {:?}, k={}, \
                 engage {}×B for {} windows, recover {}×B for {} windows, min step {}s, \
                 floor {}p; fps rung {} (order {})",
                if lc.resolution_enabled {
                    "on"
                } else {
                    "OFF (retired — fps-only)"
                },
                rungs.len(),
                rungs,
                policy.exponent,
                policy.engage_frac,
                policy.engage_dwell,
                policy.recover_frac,
                policy.recover_dwell,
                policy.min_step_s,
                policy.min_height,
                if planner.fps_rung_active() {
                    format!("ENGAGED ({launch_fps} → {})", launch_fps / 2)
                } else if lc.fps_enabled {
                    format!("inert ({launch_fps} fps admits no halving)")
                } else {
                    "off".to_string()
                },
                lc.order.as_str(),
            );
            tracing::info!(
                "SPT-08 ladder: ABR floor follows the rung = {} (launch floor {} kbps, \
                 operator floor {:?})",
                floor_follow.enabled,
                floor_follow.launch_floor_kbps,
                floor_follow.operator_floor_kbps,
            );
            Arc::new(Rungs {
                state: Mutex::new(ResRungState {
                    planner,
                    // Retirement, not a pin, is what makes a rung ineligible for
                    // selection, so an fps-only `hybrid` window falls through to fps.
                    res_disabled: !lc.resolution_enabled,
                    fps_disabled: false,
                    in_flight: false,
                    live: lever.current(),
                }),
                lever,
                floors: floor_follow,
                launch_floor_kbps,
            })
        });
        *abr_loop.rungs.lock().unwrap() = res_state.clone();
        // The last actuated speed-bias rung: `Ladder` returns only the new level, and
        // the trace event needs a real `from` plus a direction-derived reason.
        let last_bias = std::sync::atomic::AtomicU8::new(0);
        let res_trace_tx = trace_tx_for_ladder.clone();
        let res_session_id = session_id_for_ladder.clone();
        if let Some(m) = hint_loop.metrics.upgrade() {
            // (was-saturated-last-window, EWMA baseline of encode p95 ms).
            let roll = Arc::new(Mutex::new((false, None::<f64>)));
            // The outer request-aux-sender closure is `Fn` and must keep its own
            // `ladder_encoder`.
            let window_encoder = ladder_encoder.clone();
            let owner = hint_loop.id;
            let window_hook = Box::new(move |state, encode_p95| {
                use crate::session::adaptation::AdaptationState;
                let saturated = matches!(state, AdaptationState::EncoderSaturated);
                let fresh = {
                    let mut st = roll.lock().unwrap();
                    let (f, new_state) = encoder_saturation_fresh(saturated, encode_p95, *st);
                    *st = new_state;
                    f
                };
                let hint = abr::AdaptationHint {
                    network_congested: matches!(state, AdaptationState::NetworkCongested),
                    encoder_saturation_fresh: fresh,
                };
                hint_loop.governor.lock().unwrap().set_adaptation_hint(hint);
                // Read once for both rungs: the resolution rung's input signal and both
                // rungs' trace context. Neither rung ever writes bitrate.
                let setpoint = hint_loop.governor.lock().unwrap().setpoint_kbps() as f64;

                // Runs after the hint feed so the governor's bitrate lever is set
                // first. The bias rung escalates only on `EncoderSaturated`, never on
                // a network dip.
                if let Some(ref lad) = ladder_state {
                    if let Some(bias) = lad.lock().unwrap().observe(state) {
                        let wrote = hint_loop.write_as_owner(|| {
                            write_encoder_speed_bias(
                                &window_encoder,
                                choice,
                                bias,
                                base_target_usage,
                            )
                        });
                        if wrote {
                            if let Some(m) = hint_loop.metrics.upgrade() {
                                m.set_ladder_bias(bias);
                            }
                            let prev = last_bias.swap(bias, std::sync::atomic::Ordering::Relaxed);
                            emit_ladder_step(
                                &res_trace_tx,
                                &res_session_id,
                                "bias",
                                prev as i64,
                                bias as i64,
                                if bias > prev { "engage" } else { "recover" },
                                StepRates {
                                    setpoint_kbps: setpoint,
                                    floor_kbps: hint_loop.governor.lock().unwrap().floor_kbps()
                                        as f64,
                                },
                            );
                        }
                    }
                }

                // Rung 4: pixels, decided off the governor's setpoint. After the bias
                // rung; the two are independent signals (encoder saturation vs
                // bandwidth) and may both engage in one window.
                if let Some(ref rungs) = res_state {
                    let (rung, lever) = (&rungs.state, &rungs.lever);
                    let mut st = rung.lock().unwrap();
                    // The rung's "governor pinned at its floor" emergency test must
                    // read the LIVE floor: it moves with the rung, and a stale higher
                    // value fires the emergency on a setpoint nowhere near pinned.
                    let live_floor = hint_loop.governor.lock().unwrap().floor_kbps() as f64;
                    // #1582: the rung write runs under the ABR write lock with the owner
                    // re-checked there. An old hook that survived a takeover (or ran before
                    // the new loop replaced it) cannot step a rung after the launch point.
                    let decision = hint_loop
                        .as_owner(|| {
                            observe_resolution_rung(
                                &mut st,
                                &**lever,
                                lever.pinned(),
                                state,
                                setpoint,
                                live_floor,
                                std::time::Instant::now(),
                            )
                        })
                        .flatten();
                    // Re-derive the floor from wherever the rung ENDED this window,
                    // unconditionally: a manual `session_display_update` moves the size
                    // underneath the machine and the resync above adopts it, a rung
                    // change with no `PlannedStep` to hang the update off.
                    let (rung_w, rung_h) = st.planner.res_size();
                    let floor_now = hint_loop.set_floor(
                        floor_follow
                            .floor_for(rung_w as i64 * rung_h as i64, st.planner.fps_rung() > 0),
                    ) as f64;
                    if let Some(m) = hint_loop.metrics.upgrade() {
                        // Omit-when-default: 0 ⇒ "at the launch floor".
                        m.set_abr_floor(if floor_now as u32 == launch_floor_kbps {
                            0
                        } else {
                            floor_now as u32
                        });
                    }
                    // Every window, not only on a step — same resync reason as above:
                    // otherwise the echo reports the stale rung until the next step.
                    if let Some(m) = hint_loop.metrics.upgrade() {
                        m.set_ladder_res_rung(st.planner.res_rung());
                    }
                    match decision {
                        Some(ladder::PlannedStep::Resolution(d)) => {
                            let (w, h) = st.planner.res_size();
                            drop(st);
                            tracing::info!(
                                "SPT-08 ladder step: resolution rung {} → {} ({}), \
                                 {w}x{h}, setpoint {setpoint:.0} kbps",
                                d.from,
                                d.to,
                                d.reason.as_str()
                            );
                            if let Some(m) = hint_loop.metrics.upgrade() {
                                m.set_ladder_res_rung(d.to);
                            }
                            emit_ladder_step(
                                &res_trace_tx,
                                &res_session_id,
                                "resolution",
                                d.from as i64,
                                d.to as i64,
                                d.reason.as_str(),
                                StepRates {
                                    setpoint_kbps: setpoint,
                                    floor_kbps: floor_now,
                                },
                            );
                        }
                        // D7: `from`/`to` are frame RATES here, not indices.
                        Some(ladder::PlannedStep::Fps(d)) => {
                            drop(st);
                            tracing::info!(
                                "SPT-08 ladder step: fps rung {} → {} fps ({}), \
                                 setpoint {setpoint:.0} kbps",
                                d.from,
                                d.to,
                                d.reason.as_str()
                            );
                            // `cpb = kbps / fps`: a rate write alone leaves the
                            // per-frame VBV budget wrong by 2x.
                            hint_loop.retune_for_fps(d.to as u32);
                            if let Some(m) = hint_loop.metrics.upgrade() {
                                // Omit-when-default: 0 ⇒ "at the launch rate".
                                m.set_ladder_fps(if d.to as i32 == launch_fps {
                                    0
                                } else {
                                    d.to as i32
                                });
                                // Move the CLASSIFIER's expectation with it: its
                                // host-fps-steady guard trips `Unknown` below
                                // `target × 0.83`, an `Unknown` window resets both
                                // rungs' dwell counters, and a stale target therefore
                                // freezes the ladder at the rung it just took
                                // (measured live 2026-08-16).
                                m.set_target_fps(d.to as u32);
                            }
                            emit_ladder_step(
                                &res_trace_tx,
                                &res_session_id,
                                "fps",
                                d.from as i64,
                                d.to as i64,
                                d.reason.as_str(),
                                StepRates {
                                    setpoint_kbps: setpoint,
                                    floor_kbps: floor_now,
                                },
                            );
                        }
                        None => {}
                    }
                }
            });
            // As the drain hook above: refused only when a teardown won the race, and then no
            // hook may hold the encoder it cleared (#1295). Nothing follows this
            // registration, so a refusal and a return are the same thing.
            // A refused window registration leaves the drain hook from above installed
            // (owner gone, so it no longer drives, but it holds the encoder until the
            // session's `end_hooks`). Harmless today, and why `start` reports whether it
            // really armed.
            let _ = m.set_on_window(owner, window_hook);
        }
    }
    true
}

/// The ABR a WebTransport client's receiver feedback drives
/// (`protocol/transport-webtransport.md` §Feedback): a loop of its own on the session's
/// encoder, beside the WebRTC fallback's, started by each client's first estimate. The
/// governor and ladder are the same code either way. `None` when the encoder takes no live
/// writes.
pub(crate) fn feedback_abr(
    encoder: &gst::Element,
    cfg: &SessionConfig,
    session_metrics: Arc<SessionMetrics>,
    trace_tx: TraceTx,
    session_id: String,
    lever: Option<Arc<EncodeResolutionLever>>,
) -> Option<crate::webtransport::Rate> {
    feedback_abr_armed(encoder, cfg, session_metrics, trace_tx, session_id, lever)
        .map(|(rate, _)| rate)
}

/// [`feedback_abr`] and the loop behind it, for tests that interleave the loop's own
/// writes with a takeover (#1489).
fn feedback_abr_armed(
    encoder: &gst::Element,
    cfg: &SessionConfig,
    session_metrics: Arc<SessionMetrics>,
    trace_tx: TraceTx,
    session_id: String,
    lever: Option<Arc<EncodeResolutionLever>>,
) -> Option<(crate::webtransport::Rate, Arc<AbrLoop>)> {
    // Amendment 85: the FEC counters live on the same metrics the ABR publishes.
    let fec_metrics = session_metrics.clone();
    // The WebRTC fallback's `enable_abr` already said any `ladder_gate_warning`.
    let (abr_loop, plan) = arm(
        encoder,
        cfg,
        session_metrics,
        trace_tx,
        session_id,
        lever.filter(|l| l.stage().supported),
        "webtransport feedback",
    )?;
    let ceiling_kbps = plan.ceiling_kbps as f64;
    let latest = Arc::new(std::sync::atomic::AtomicU64::new(ceiling_kbps.to_bits()));
    let mode = cfg.abr_mode;
    let observe_loop = abr_loop.clone();
    let floor_loop = abr_loop.clone();
    let setpoint_loop = abr_loop.clone();
    let report_loop = abr_loop.clone();
    let hold_loop = abr_loop.clone();
    let handle = abr_loop.clone();
    let observed = latest.clone();
    // #1294: what the takeover itself does to this session's encoder. A loop — a WebRTC
    // peer's, or this client's predecessor — can still own it when the next client takes
    // the session, and §Feedback lets a client send no feedback at all: then nothing would
    // ever take the encoder back from wherever the displaced link left it. So the displace
    // happens at the handover, keyed on ownership (`Rate::owns`), not on whoever the holder
    // still was — a WebRTC peer whose PC failed left its loop owning the encoder.
    let owner = abr_loop.clone();
    let reset_loop = abr_loop.clone();
    let reset_cfg = plan.launch_cfg.clone();
    let reset_lever = plan.lever.clone();
    // Two ways in: the client's own start (`Claim::Take` — it holds the session now, so it
    // takes the encoder from a WebRTC loop that started since) and the re-take of one nobody
    // owns, which must not take it from a loop that started meanwhile (#1295).
    let starter = |claim: Claim| -> Arc<dyn Fn() + Send + Sync> {
        let abr_loop = abr_loop.clone();
        let plan = plan.clone();
        let latest = latest.clone();
        Arc::new(move || {
            let latest = latest.clone();
            let armed = start(
                &abr_loop,
                &plan,
                Box::new(move || f64::from_bits(latest.load(std::sync::atomic::Ordering::Relaxed))),
                claim,
            );
            // An `IfFree` re-take can lose to a loop that started meanwhile, and a session
            // that ended refuses the hooks: neither armed anything, and saying it did would
            // be a lie in exactly the log line an operator reads.
            if armed {
                tracing::info!(
                    "AS-03 ABR armed (mode={}): WebTransport receiver feedback → encoder, \
                     bounds [{}, {}] kbps",
                    mode.as_str(),
                    plan.launch_floor_kbps,
                    plan.ceiling_kbps
                );
            }
        })
    };
    let begin = starter(Claim::Take);
    let retake = starter(Claim::IfFree);
    Some((
        crate::webtransport::Rate {
            ceiling_kbps,
            // The governor's lock, alone and released: `observe` takes it again after.
            floor_kbps: Box::new(move || {
                f64::from(floor_loop.governor.lock().unwrap().floor_kbps())
            }),
            setpoint_kbps: Box::new(move || {
                f64::from(setpoint_loop.governor.lock().unwrap().setpoint_kbps())
            }),
            capacity: crate::session::settings::wt_capacity(),
            audio_pacing: audio_pacing(
                crate::session::settings::wt_audio_pacing(),
                cfg.encoder,
                mode,
            ),
            keyed: keyed(cfg.encoder),
            retargets: mode != AbrMode::Off,
            // Each client starts afresh: it takes the encoder over (a WebRTC peer that started
            // since owns it until then) and registers new hooks.
            start: Box::new(move || begin()),
            owns: Box::new(move || owner.metrics.upgrade().is_some_and(|m| m.abr_owner() != 0)),
            displaced: Box::new(move || {
                if let Some(metrics) = reset_loop.metrics.upgrade() {
                    reset_to_launch(
                        &reset_loop.encoder,
                        &reset_cfg,
                        reset_lever.as_deref(),
                        &metrics,
                    );
                }
            }),
            observe: Box::new(move |kbps, share, queue| {
                observed.store(kbps.to_bits(), std::sync::atomic::Ordering::Relaxed);
                // One ABR owner per encoder; an owner that lost the encoder re-takes it from
                // the launch point on its next estimate. Lost to nobody, that is: a WebRTC
                // answer replaced the video transport (`reset_to_launch`) and that peer never
                // connected. A live owner is never taken from here, only by a client's `start`.
                if observe_loop.orphaned() {
                    retake();
                }
                observe_loop.observe(kbps, share, queue, true, std::time::Instant::now())
            }),
            measured: Box::new(move |reading| {
                report_loop.report(reading, std::time::Instant::now())
            }),
            held: Box::new(move |line| hold_loop.hold(line, std::time::Instant::now())),
            fec: Box::new(move |event| match event {
                crate::webtransport::FecEvent::Attached { client, fec } => {
                    fec_metrics.attach_fec(client, fec);
                }
                crate::webtransport::FecEvent::Detached { client } => {
                    fec_metrics.detach_fec(client)
                }
                crate::webtransport::FecEvent::Sent { video, repair } => {
                    fec_metrics.record_fec_bytes(video, repair);
                }
            }),
        },
        handle,
    ))
}

/// Another transport's loop owned the encoder and left its bitrate, bias and rungs on it,
/// while this loop's governor sits at the ceiling, inside its deadband: it would never
/// write them back. Start both at launch.
fn take_over(abr_loop: &AbrLoop, plan: &Plan, metrics: &SessionMetrics) {
    *abr_loop.governor.lock().unwrap() =
        abr::Governor::new(plan.abr_cfg, std::time::Instant::now());
    abr_loop
        .fps
        .store(plan.abr_cfg.fps, std::sync::atomic::Ordering::Relaxed);
    metrics.set_abr_setpoint(plan.abr_cfg.ceiling_kbps);
    // #1582: the previous loop's window hook is still in the slot here — `start` installs
    // the new loop's only after this function returns — and it can step a rung after the
    // launch point is written. Drop it FIRST. `clear_hooks` cannot be used: it also zeroes
    // the owner this loop just claimed.
    metrics.drop_window_hook();
    #[cfg(test)]
    start_pause::run(&abr_loop.session_id, start_pause::Step::BeforeLaunchWrite);
    let written = {
        let _guard = metrics.lock_abr_write();
        write_launch_point(
            &abr_loop.encoder,
            &plan.launch_cfg,
            plan.lever.as_deref(),
            metrics,
        )
    };
    tracing::info!(
        token = "abr-encoder-taken-over",
        "{} took the encoder over from another transport's ABR; written: {written}",
        abr_loop.source
    );
}

/// Put the encoder back at its launch operating point for a transport that replaces
/// another (#535). [`enable_abr`] starts the new transport's governor at the ceiling and
/// its ladder at rung 0; without this the encoder keeps the last peer's degraded bitrate,
/// speed bias and rungs until GCC's estimate moves, which on a clean path is never.
///
/// Also the WebTransport handover (#1294): a client taking the session from a WebRTC peer
/// displaces that peer's loop here, at the takeover, rather than at its own first estimate.
///
/// The encoder element and its pipeline stay; these property and caps writes are all a
/// replacement does to it, and the log line names each. A size change is an encoder
/// session restart on the Vulkan path, as any rung step is.
///
/// Drops the old loop's hooks first: they hold its estimator and would keep retargeting.
pub(super) fn reset_to_launch(
    encoder: &gst::Element,
    cfg: &SessionConfig,
    lever: Option<&EncodeResolutionLever>,
    metrics: &SessionMetrics,
) {
    // Clear the owner first: every write re-checks it under `lock_abr_write`, so a
    // retarget that started before this cannot land after the launch point below.
    metrics.clear_hooks();
    let written = {
        let _guard = metrics.lock_abr_write();
        write_launch_point(encoder, cfg, lever, metrics)
    };
    tracing::info!(
        token = "transport-replaced-encoder-kept",
        "encoder {} kept across the transport replacement; written: {written}",
        encoder.name()
    );
}

/// Write `kbps` to the encoder live, with its CPB, for an adoption's new stream
/// (amendment 59). `false` when this encoder cannot take it live.
pub(super) fn write_bitrate_live(
    encoder: &gst::Element,
    cfg: &SessionConfig,
    kbps: u32,
    fps: i32,
) -> bool {
    if !encoder_abr_writable(encoder, cfg.encoder) {
        return false;
    }
    write_encoder_bitrate(encoder, cfg.encoder, kbps, fps.max(1) as u32);
    true
}

/// What [`reset_to_launch`] writes, and its account of it.
fn write_launch_point(
    encoder: &gst::Element,
    cfg: &SessionConfig,
    lever: Option<&EncodeResolutionLever>,
    metrics: &SessionMetrics,
) -> String {
    // Amendment 79: the link rate belongs to the per-report loop that published it, so a
    // transport that replaces it must not leave that rate for health to judge.
    metrics.clear_abr_link_rate();
    if cfg.abr_mode == AbrMode::Off || !encoder_abr_writable(encoder, cfg.encoder) {
        return "nothing (nothing ever moved it)".into();
    }
    let fps = cfg.stream.fps.max(1) as u32;
    write_encoder_bitrate(encoder, cfg.encoder, cfg.stream.bitrate_kbps, fps);
    // #1462: publish the launch setpoint beside the bitrate. With the link rate cleared
    // above, health falls back to the setpoint; leaving the old loop's (possibly
    // floor-pinned) value published lets the control plane end a healthy stream whose new
    // client sends no ABR feedback.
    metrics.set_abr_setpoint(cfg.stream.bitrate_kbps);
    let bias = encoder_speed_bias_writable(encoder, cfg.encoder);
    if bias {
        write_encoder_speed_bias(encoder, cfg.encoder, 0, cfg.target_usage);
    }
    metrics.set_ladder_bias(0);
    metrics.set_abr_floor(0);
    let (mut fps_moved, mut size) = (false, "not written (no scale stage)");
    if let Some(lever) = lever.filter(|l| l.stage().supported) {
        // `Err` is a stage with no fps rung.
        fps_moved = lever.set_fps(cfg.stream.fps).unwrap_or(false);
        metrics.set_ladder_fps(0);
        metrics.set_target_fps(fps);
        // A size a human pinned is theirs, not the ladder's.
        size = if lever.pinned() {
            "kept (pinned)"
        } else {
            metrics.set_ladder_res_rung(0);
            match lever.set_rung(cfg.stream.width, cfg.stream.height) {
                Ok(true) => "restored to launch",
                Ok(false) => "already at launch",
                Err(_) => "restore refused",
            }
        };
    }
    format!(
        "bitrate and CPB for {} kbit/s at {fps} fps, speed bias {}, fps {}, size {size}",
        cfg.stream.bitrate_kbps,
        if bias { "reset" } else { "not written" },
        if fps_moved {
            "restored to launch"
        } else {
            "unchanged"
        },
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// Adaptive external resolution: the resolution lever, as an interface
// ─────────────────────────────────────────────────────────────────────────────

/// The second knob a congestion controller can turn: frame size, not bitrate.
/// `LadderConfig::resolution_enabled` is off by default for WebRTC and on for a session
/// assigned WebTransport (`LadderSettings::for_session`); the other caller is the
/// runner's `session_display_update.stream_*` path (an explicit operator/user request).
pub trait ResolutionLever: Send + Sync {
    /// The external sizes this session may be stepped to, descending, launch size first.
    fn available_rungs(&self) -> Vec<(i32, i32)>;
    /// The size the encoder input is negotiated at right now.
    fn current(&self) -> (i32, i32);
    /// Step to `w` x `h`. `Ok(false)` ⇒ already there (a no-op, no IDR, no renegotiation).
    /// `Err` ⇒ refused (unsupported encode path, or not a legal size).
    fn set_rung(&self, w: i32, h: i32) -> anyhow::Result<bool>;
    /// D7: step the encoded frame RATE (120 → 60 and back). `Ok(false)` ⇒ already there.
    /// Defaults to a refusal; the ladder retires the rung for the session on the first
    /// `Err`, so an implementor with no rate lever needs no change.
    fn set_fps(&self, _fps: i32) -> anyhow::Result<bool> {
        Err(anyhow::anyhow!("this lever has no fps rung"))
    }
}

/// The one implementation: the encode-side [`ScaleStage`], the IDR that must follow a real
/// change, and the completion callback reporting the size the graph negotiated.
///
/// The resize completes asynchronously, so all three hang off one CAPS probe: a `set_size`
/// without the paired keyframe leaves the receiver decoding at the wrong size until the
/// next scheduled IDR, and a result read back immediately reports the PREVIOUS size.
pub struct EncodeResolutionLever {
    stage: ScaleStage,
    /// A strong ref is safe: nothing on the encoder holds this struct, so there is no
    /// GObject ref cycle, and the one-shot probe captures only `on_resize`.
    encoder: gst::Element,
    /// Called from the streaming thread once a resize has landed, with the size off the
    /// CAPS event; the runner writes the `session_metrics` echo from it.
    ///
    /// MUST NOT hold a strong `Arc<SessionMetrics>`: the probe calling it is on the
    /// encoder's pad and `SessionMetrics` holds ABR hooks that hold the encoder — the
    /// cross ref cycle behind the ~505 MiB/session VRAM leak. The runner passes a `Weak`.
    on_resize: Arc<dyn Fn((i32, i32)) + Send + Sync>,
    /// D4 ownership: set once a human has chosen a non-launch size via
    /// `PATCH /v1/sessions/{id}/display`. The resolution rung emits nothing while it is
    /// set. Released by a PATCH back to the launch size; there is no separate wire field.
    /// Atomic because the runner thread writes it and the heartbeat/drain task reads it.
    pinned: std::sync::atomic::AtomicBool,
    /// Serialises `would_change → arm probe → set_size` so the two writers (the runner's
    /// PATCH path and the ladder's `on_window` closure) can never interleave.
    /// `ScaleStage::set_size` is safe while PLAYING but carries no lock, and a non-atomic
    /// arm/set pairs one step's completion probe with the other's caps event.
    step_lock: Mutex<()>,
    /// The completion probe runs on a STREAMING thread and must not read the graph or emit
    /// there (#270); it parks the trigger here for the runner's 100 ms tick.
    renegotiated: Arc<RenegotiationSignal>,
}

/// The `caps.negotiated` `trigger` values (`protocol/agent-api.md`) — a closed set on the
/// wire, so they live in one place.
pub mod trigger {
    /// First negotiation of the session, with the first offer.
    pub const LAUNCH: &str = "launch";
    /// The ABR ladder's resolution rung stepped the external size.
    pub const RUNG_STEP: &str = "rung_step";
    /// An explicit `session_display_update.stream_*` resize.
    pub const SCALE_REBUILD: &str = "scale_rebuild";
    /// A launcher↔game source swap completed.
    pub const SOURCE_SWAP: &str = "source_swap";
}

/// A completed encode-branch renegotiation the runner has not reported yet.
///
/// One coalescing slot: two steps between runner ticks report the LATER trigger and one
/// event. `caps.negotiated` states what the branch agreed now and the runner reads the
/// live caps when it emits, so a queue of stale triggers would describe caps that are gone.
#[derive(Default)]
pub struct RenegotiationSignal {
    pending: Mutex<Option<&'static str>>,
}

impl RenegotiationSignal {
    /// Called from the streaming thread (the resize-completion probe): stores a
    /// `&'static str` and nothing else — no allocation, no graph read, no emit.
    pub fn record(&self, trigger: &'static str) {
        *self.pending.lock().unwrap() = Some(trigger);
    }

    /// Called from the runner's supervision tick. `Some(trigger)` ⇒ emit one
    /// `caps.negotiated`.
    pub fn take(&self) -> Option<&'static str> {
        self.pending.lock().unwrap().take()
    }
}

impl EncodeResolutionLever {
    pub fn new<F>(stage: ScaleStage, encoder: gst::Element, on_resize: F) -> Self
    where
        F: Fn((i32, i32)) + Send + Sync + 'static,
    {
        Self {
            stage,
            encoder,
            on_resize: Arc::new(on_resize),
            pinned: std::sync::atomic::AtomicBool::new(false),
            step_lock: Mutex::new(()),
            renegotiated: Arc::new(RenegotiationSignal::default()),
        }
    }

    /// The `caps.negotiated` hand-off slot; the runner polls it on its 100 ms tick.
    pub fn renegotiation(&self) -> &RenegotiationSignal {
        &self.renegotiated
    }

    /// [`ResolutionLever::set_rung`] with an explicit `caps.negotiated` trigger. The
    /// trigger is captured inside the `step_lock`, in this step's completion closure, so it
    /// can never be paired with another stepper's caps event. The runner's PATCH path
    /// passes [`trigger::SCALE_REBUILD`]; the ladder-facing `set_rung` defaults to
    /// [`trigger::RUNG_STEP`].
    pub fn set_rung_tagged(&self, w: i32, h: i32, trigger: &'static str) -> anyhow::Result<bool> {
        self.step(w, h, trigger)
    }

    fn step(&self, w: i32, h: i32, trigger: &'static str) -> anyhow::Result<bool> {
        let _step = self.step_lock.lock().unwrap();
        // Validate and no-op-check BEFORE arming: a probe armed for a rejected or no-op
        // request sits on the pad until teardown and then fires on an unrelated later
        // renegotiation.
        if !self.stage.would_change(w, h)? {
            return Ok(false);
        }
        // Arm BEFORE setting the caps. The streaming thread can push the renegotiating
        // buffer between the property set and `add_probe`, and a probe armed afterwards
        // waits forever: no IDR, no echo, and a leaked probe.
        let on_resize = self.on_resize.clone();
        let renegotiated = self.renegotiated.clone();
        let armed = super::resize::arm_on_next_caps(&self.encoder, move |pad, size| {
            super::resize::force_idr_from_pad(pad);
            // Streaming thread: park the trigger, the runner reads the graph and emits
            // `caps.negotiated` on its own tick (#270).
            renegotiated.record(trigger);
            match size {
                Some(size) => on_resize(size),
                // Should not happen on a raw video pad; skip the echo, don't guess.
                None => tracing::warn!(
                    token = "abr-retarget-caps-no-size",
                    "external resolution: the renegotiated caps carried no width/height — \
                     the metrics echo keeps its previous value"
                ),
            }
        });
        if armed.is_none() {
            tracing::warn!(
                token = "abr-retarget-probe-unarmed",
                "external resolution: could not arm the resize-completion probe — forcing an \
                 IDR now (it may land on a frame at the previous size) and leaving the echo"
            );
            super::resize::force_idr(&self.encoder);
        }

        match self.stage.set_size(w, h) {
            Ok(true) => Ok(true),
            // Unreachable after `would_change` said yes (this is the only writer), but if
            // it ever happens, take the probe back off the pad.
            other => {
                if let Some(armed) = armed {
                    armed.disarm();
                }
                other
            }
        }
    }

    /// The stage itself — the runner reads `supported` / `launch` off it.
    pub fn stage(&self) -> &ScaleStage {
        &self.stage
    }

    /// Mark/clear the manual pin; see the `pinned` field.
    pub fn set_pinned(&self, pinned: bool) {
        self.pinned
            .store(pinned, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn pinned(&self) -> bool {
        self.pinned.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// The session's resolution lever with its `session_metrics` echo wired in. Must be
/// constructed inside `build_encode_pipeline`: `enable_abr` needs it and runs before the
/// pipeline is handed back. `Arc` because the runner's PATCH path and the ladder's
/// `on_window` closure both hold it.
///
/// The echo runs on the STREAMING thread from the one-shot CAPS probe, once the
/// renegotiation has landed, so `session_metrics.stream_*` only reports a size the encoder
/// really takes; `None` at the launch size ([`crate::session::echo::Reported`]).
///
/// Holds the metrics WEAKLY: the callback is reached from a probe on the encoder's pad and
/// `SessionMetrics` holds ABR hooks that hold the encoder, so a strong ref closes that
/// cycle (the ~505 MiB/session VRAM leak).
pub(crate) fn resolution_lever_with_echo(
    scale: ScaleStage,
    encoder: gst::Element,
    metrics: &Arc<SessionMetrics>,
) -> Arc<EncodeResolutionLever> {
    let launch = scale.launch;
    let weak = Arc::downgrade(metrics);
    Arc::new(EncodeResolutionLever::new(scale, encoder, move |size| {
        if let Some(metrics) = weak.upgrade() {
            metrics.set_external((size != launch).then_some(size));
            tracing::info!("external resolution: renegotiated to {}x{}", size.0, size.1);
        }
    }))
}

impl ResolutionLever for EncodeResolutionLever {
    fn available_rungs(&self) -> Vec<(i32, i32)> {
        let (w, h) = self.stage.launch;
        crate::session::rungs::available_rungs(w, h)
    }

    fn current(&self) -> (i32, i32) {
        self.stage.current()
    }

    fn set_rung(&self, w: i32, h: i32) -> anyhow::Result<bool> {
        self.step(w, h, trigger::RUNG_STEP)
    }

    /// D7: the frame-rate step. One capsfilter write under the same `step_lock` as
    /// `set_rung`, so the two levers and the runner's PATCH path never interleave.
    ///
    /// No completion probe and no forced IDR, unlike `set_rung`: the frame SIZE does not
    /// change, so the receiver re-learns nothing and an IDR would be a pure σ spike (the
    /// encoder arms its own keyframe on the CAPS event; T9 measured it landing cleanly, 0
    /// warnings, no restart). `ladder_fps` is published from the decision in `on_window`.
    fn set_fps(&self, fps: i32) -> anyhow::Result<bool> {
        let _step = self.step_lock.lock().unwrap();
        self.stage.set_fps(fps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init() {
        gst::init().unwrap();
    }

    #[test]
    fn resends_stay_within_a_quarter_of_the_bitrate() {
        let start = std::time::Instant::now();
        let at = |ms| start + std::time::Duration::from_millis(ms);
        let packet = 1200.0 * 8.0;
        let asked = |budget: &mut RtxBudget, kbps, ms| {
            (0..2000)
                .filter(|_| budget.take(kbps, packet, at(ms)))
                .count()
        };
        let mut budget = RtxBudget::new(start);
        assert_eq!(asked(&mut budget, 8000, 0), 208, "1 s of 2 Mbit/s at once");
        assert_eq!(asked(&mut budget, 8000, 500), 104, "500 ms of it");
        assert_eq!(asked(&mut budget, 8000, 60_000), 208, "never more than 1 s");
        // A step down takes the saved credit with it.
        assert_eq!(asked(&mut budget, 8000, 61_000), 208);
        assert!(budget.take(8000, packet, at(61_900)));
        assert_eq!(asked(&mut budget, 4000, 61_900), 104);
    }

    // ---- amendment 5: which floor is ABSOLUTE ----

    /// A config with a given WIRE floor (the profile's `stream.abr_floor_kbps`, 0 = none)
    /// and HOST floor (`abr_floor_kbps` / `QUASAR_ABR_FLOOR_KBPS`).
    fn cfg_with_floors(wire: u32, host: Option<u32>) -> SessionConfig {
        let mut settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        settings.encoder = EncoderChoice::Openh264;
        settings.abr_floor_kbps = host;
        let stream = crate::session::StreamParams {
            width: 1920,
            height: 1080,
            fps: 120,
            bitrate_kbps: 11500,
            h264_profile: "constrained-baseline".to_string(),
            codec: crate::session::Codec::H264,
            abr_floor_kbps: wire,
            mic: false,
        };
        SessionConfig::for_assignment_with(&settings, stream, None)
    }

    #[test]
    fn only_a_host_floor_is_absolute() {
        // The four combinations. Reading the MERGED `cfg.abr_floor_kbps` gets the "both"
        // row wrong either way: it returns the profile's number (which then refuses to
        // scale with the rung), or, guarded on `wire == 0`, no bound at all.

        // wire only ⇒ nothing absolute; the profile's floor is the launch floor and scales.
        let c = cfg_with_floors(4000, None);
        assert_eq!(c.abr_floor_kbps, Some(4000), "merged: the wire value wins");
        assert_eq!(operator_floor(&c), None);

        // host only ⇒ absolute, and it is also the launch floor.
        let c = cfg_with_floors(0, Some(3000));
        assert_eq!(c.abr_floor_kbps, Some(3000));
        assert_eq!(operator_floor(&c), Some(3000));

        // BOTH ⇒ the wire value still wins the LAUNCH floor (AS10-04 precedence), but the
        // host floor is what the ladder may never go below. The common case: every
        // profile-launched session on a host that set `abr_floor_kbps`.
        let c = cfg_with_floors(4000, Some(3000));
        assert_eq!(
            c.abr_floor_kbps,
            Some(4000),
            "AS10-04 precedence is untouched"
        );
        assert_eq!(
            operator_floor(&c),
            Some(3000),
            "a host floor must survive a profile floor"
        );

        // neither ⇒ the ratio-derived floor; nothing absolute.
        let c = cfg_with_floors(0, None);
        assert_eq!(c.abr_floor_kbps, None);
        assert_eq!(operator_floor(&c), None);
    }

    #[test]
    fn the_host_floor_actually_bounds_the_followed_floor() {
        // End to end through `FloorFollow`: run-C (wire floor 4000 kbps) on a host that
        // also set 3000. The deepest rung must stop at 3000, not the unbounded ~1307.
        let c = cfg_with_floors(4000, Some(3000));
        let ff = ladder::FloorFollow {
            enabled: true,
            launch_floor_kbps: c.abr_config().unwrap().floor_kbps,
            operator_floor_kbps: operator_floor(&c),
            ceiling_kbps: 11500,
            launch_px: 1920 * 1080,
            exponent: ladder::ResolutionPolicy::DEFAULT_EXPONENT,
        };
        assert_eq!(ff.floor_for(1920 * 1080, false), 4000, "launch rung");
        assert_eq!(
            ff.floor_for(1280 * 720, true),
            3000,
            "the host floor bounds the deepest rung"
        );
        // …and with no host floor the same session scales all the way down.
        let c = cfg_with_floors(4000, None);
        let ff = ladder::FloorFollow {
            operator_floor_kbps: operator_floor(&c),
            ..ff
        };
        assert!(ff.floor_for(1280 * 720, true) < 1400);
    }

    // ---- one writer per encoder (#1040) ----

    /// Two transports' loops on one encoder, as after a takeover across transports: only
    /// the one that started last writes, until another starts.
    #[test]
    fn of_two_loops_on_one_encoder_only_the_last_started_writes() {
        init();
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let cfg = cfg_with_floors(0, None);
        let encoder = gst::ElementFactory::make("openh264enc").build().unwrap();
        let rate = || {
            feedback_abr(
                &encoder,
                &cfg,
                metrics.clone(),
                trace.clone(),
                "s".into(),
                None,
            )
            .unwrap()
        };
        let estimate = || {
            metrics
                .drain_window(std::time::Instant::now())
                .gcc_estimate_kbps
        };
        let (first, second) = (rate(), rate());
        (first.start)();
        (second.start)();
        (first.observe)(1234.0, 0.0, false);
        assert_eq!(estimate(), None, "the loop started first no longer writes");
        (second.observe)(2345.0, 0.0, false);
        assert_eq!(estimate(), Some(2345.0));
        (first.start)();
        (second.observe)(3456.0, 0.0, false);
        (first.observe)(1111.0, 0.0, false);
        assert_eq!(
            estimate(),
            Some(1111.0),
            "a new client on the first transport took it back"
        );
    }

    /// #1301: an estimate at the ceiling that comes with a FEC share writes the encoder under
    /// the ceiling over 1 + share at once, and a higher share lowers it again at once.
    #[test]
    fn a_fec_share_writes_the_encoder_under_the_ceiling_at_once() {
        init();
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let cfg = cfg_with_floors(0, None);
        let encoder = gst::ElementFactory::make("openh264enc").build().unwrap();
        let client =
            feedback_abr(&encoder, &cfg, metrics.clone(), trace, "s".into(), None).unwrap();
        let bitrate = || encoder.property::<u32>("bitrate") / 1000;
        (client.start)();
        (client.observe)(11_500.0, 0.0, false);
        for share in [0.15, 0.25] {
            (client.observe)(11_500.0 / (1.0 + share), share, false);
            assert_eq!(
                bitrate(),
                (11_500.0 / (1.0 + share)).floor() as u32,
                "{share}"
            );
        }
        let reasons: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|(_, e)| e.event == "abr.retarget")
            .map(|(_, e)| e.payload["reason"].clone())
            .collect();
        assert_eq!(reasons, ["fec_bound", "fec_bound"]);
    }

    /// #1301 review S1: the stall-rescue tick re-observes with no share; it must not end the
    /// sticky share, or the ceiling springs back to the configured one and the climb writes it.
    #[test]
    fn the_stall_rescue_tick_keeps_the_fec_ceiling() {
        init();
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let cfg = cfg_with_floors(0, None);
        let encoder = gst::ElementFactory::make("openh264enc").build().unwrap();
        let (client, abr) =
            feedback_abr_armed(&encoder, &cfg, metrics, trace, "s".into(), None).unwrap();
        let bitrate = || encoder.property::<u32>("bitrate") / 1000;
        (client.start)();
        (client.observe)(9200.0, 0.25, false);
        assert_eq!(bitrate(), 9200);
        let now = std::time::Instant::now();
        for s in [11, 22] {
            abr.observe(
                11_500.0,
                0.0,
                false,
                false,
                now + std::time::Duration::from_secs(s),
            );
        }
        assert_eq!(bitrate(), 9200, "the tick ended the share");
    }

    /// A takeover across transports: loop A drove the encoder down, then B claims it. B's
    /// governor starts at the ceiling, inside its deadband, so B must write launch itself.
    #[test]
    fn a_loop_taking_the_encoder_over_puts_it_back_at_launch() {
        init();
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let mut cfg = cfg_with_floors(0, Some(500));
        cfg.abr_governor.min_interval_ms = 1;
        let encoder = gst::ElementFactory::make("openh264enc").build().unwrap();
        let rate = || {
            feedback_abr(
                &encoder,
                &cfg,
                metrics.clone(),
                trace.clone(),
                "s".into(),
                None,
            )
            .unwrap()
        };
        let bitrate = || encoder.property::<u32>("bitrate") / 1000;
        let (a, b) = (rate(), rate());
        (a.start)();
        std::thread::sleep(std::time::Duration::from_millis(5));
        (a.observe)(2000.0, 0.0, false);
        let driven = bitrate();
        assert!(
            driven < 11_500,
            "loop A drove the encoder down ({driven} kbit/s)"
        );
        (b.start)();
        assert_eq!(bitrate(), 11_500, "back at launch under its new owner");
        (b.observe)(11_500.0, 0.0, false);
        assert_eq!(bitrate(), 11_500);
    }

    /// #1489: an observe that passed its ownership check before a takeover must not write
    /// after the reset put the launch point back. The governor lock is the pause: the
    /// check runs before it and the retarget write after it, so holding it across the
    /// reset reproduces the window deterministically. Reverting the fix (a retarget that
    /// does not re-check the owner under `lock_abr_write`) leaves the stale setpoint.
    #[test]
    fn a_takeover_between_the_owner_check_and_the_write_keeps_the_launch_point() {
        init();
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let mut cfg = cfg_with_floors(0, Some(500));
        cfg.abr_governor.min_interval_ms = 1;
        let encoder = gst::ElementFactory::make("openh264enc").build().unwrap();
        let lever = Arc::new(software_lever((cfg.stream.width, cfg.stream.height)));
        let (client, abr) = feedback_abr_armed(
            &encoder,
            &cfg,
            metrics.clone(),
            trace,
            "s".into(),
            Some(lever.clone()),
        )
        .unwrap();
        let bitrate = || encoder.property::<u32>("bitrate") / 1000;
        let pause = || std::thread::sleep(std::time::Duration::from_millis(5));
        (client.start)();
        pause();

        // Hold the governor: the observe passes `owns_encoder`, publishes its estimate
        // (which is after the check), then blocks here — before the retarget write.
        let governor = abr.governor.lock().unwrap();
        let seen = metrics.clone();
        let observe = std::thread::spawn(move || (client.observe)(2000.0, 0.0, false));
        let mut reached = false;
        for _ in 0..2000 {
            if seen.gcc_estimate_kbps() == 2000.0 {
                reached = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            reached,
            "the in-flight observe never published its estimate"
        );

        reset_to_launch(&encoder, &cfg, Some(lever.as_ref()), &metrics);
        assert_eq!(bitrate(), 11_500, "the takeover put launch back");
        drop(governor);
        observe.join().unwrap();
        assert_eq!(
            bitrate(),
            11_500,
            "the retarget must not write after the takeover put launch back"
        );
    }

    /// A Smooth, resolution-rung config at `bitrate_kbps`: the WebTransport ladder armed
    /// resolution-first with a 720p floor, so a rate under the engage band plans a size step.
    fn smooth_rung_cfg(bitrate_kbps: u32) -> SessionConfig {
        let mut settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        settings.encoder = EncoderChoice::Openh264;
        settings.abr_mode = AbrMode::Smooth;
        settings.ladder.resolution_enabled = true;
        settings.ladder.res.min_height = 720;
        settings.ladder.order = ladder::LadderOrder::ResFirst;
        let stream = crate::session::StreamParams {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps,
            h264_profile: "constrained-baseline".to_string(),
            codec: Codec::H264,
            abr_floor_kbps: 0,
            mic: false,
        };
        let mut cfg = SessionConfig::for_assignment_with(&settings, stream, None);
        cfg.abr_governor.min_interval_ms = 1;
        cfg
    }

    /// #1582: a rung step that passed `report`'s early owner check must not land after a
    /// takeover claimed the encoder and wrote the launch point back. Deterministic: the
    /// pause is `BeforeRungWrite`, exactly between the planner's decision and the lever
    /// write. Without the fix the step writes after the takeover and the launch size is lost.
    #[test]
    fn a_takeover_between_the_rung_decision_and_its_write_keeps_the_launch_point() {
        use start_pause::{arm, Step};
        init();
        const SESSION: &str = "rung-takeover-1";
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let cfg = smooth_rung_cfg(8000);
        let Ok(encoder) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        let stage = super::super::scale_stage::build_scale_stage(&cfg, None).unwrap();
        assert!(stage.supported, "the software arm always carries the lever");
        let lever = Arc::new(EncodeResolutionLever::new(stage, encoder.clone(), |_| {}));

        let (client_a, abr) = feedback_abr_armed(
            &encoder,
            &cfg,
            metrics.clone(),
            trace.clone(),
            SESSION.into(),
            Some(lever.clone()),
        )
        .expect("openh264enc takes live writes");
        let client_b = feedback_abr(
            &encoder,
            &cfg,
            metrics.clone(),
            trace,
            SESSION.into(),
            Some(lever.clone()),
        )
        .expect("openh264enc takes live writes");
        (client_a.start)();
        assert_eq!(
            metrics.hooks_armed(),
            (true, true),
            "the first loop owns both hooks"
        );

        // Two readings in a row under the rate take the governor's rate (not just the
        // setpoint) to what the link carries: 1000 kbit/s fits no engage line, so the
        // planner wants a size step.
        let t0 = std::time::Instant::now();
        abr.report(Some(1000.0), t0); // the first reading: under, not yet a move
        abr.report(Some(1000.0), t0 + std::time::Duration::from_millis(100)); // rate moves
        let rate = abr.governor.lock().unwrap().rate_kbps();
        assert!(rate <= 1000.0, "the governor's rate stayed at {rate}");

        // The pause: the takeover (the second transport's `start`) lands exactly between
        // the planner's decision and the lever write.
        let b = client_b;
        arm(SESSION, Step::BeforeRungWrite, move || (b.start)());
        // The rate has been under the band for more than `RATE_CONFIRM`: this report's
        // `step_rung` plans the step and reaches the pause. No sleeps: the clock is supplied.
        abr.report(Some(1000.0), t0 + std::time::Duration::from_millis(1500));

        assert_eq!(
            lever.stage().requested(),
            (1920, 1080),
            "the rung write must not land after the takeover put the launch point back"
        );
    }

    /// #1582: the previous loop's window hook must be gone BEFORE `take_over` writes the
    /// launch point, or it can step a rung in the gap before the new loop's `set_on_window`.
    /// Deterministic: `BeforeHooks` runs exactly after `take_over` and before either hook of
    /// the new loop is registered.
    #[test]
    fn a_takeover_drops_the_previous_loops_window_hook_before_it_writes_launch() {
        use start_pause::{arm, Step};
        init();
        const SESSION: &str = "rung-takeover-2";
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let cfg = smooth_rung_cfg(8000);
        let Ok(encoder) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        let stage = super::super::scale_stage::build_scale_stage(&cfg, None).unwrap();
        let lever = Arc::new(EncodeResolutionLever::new(stage, encoder.clone(), |_| {}));
        let client_a = feedback_abr(
            &encoder,
            &cfg,
            metrics.clone(),
            trace.clone(),
            SESSION.into(),
            Some(lever.clone()),
        )
        .expect("openh264enc takes live writes");
        let client_b = feedback_abr(
            &encoder,
            &cfg,
            metrics.clone(),
            trace,
            SESSION.into(),
            Some(lever),
        )
        .expect("openh264enc takes live writes");
        (client_a.start)();
        assert_eq!(
            metrics.hooks_armed(),
            (true, true),
            "the previous loop armed both hooks"
        );

        // At `BeforeLaunchWrite` `take_over` has dropped the previous loop's window hook and
        // has not written the launch point yet: the slot must already be empty. `BeforeHooks`
        // would prove the gap too late — after the write the test is meant to protect.
        let window_armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let hook_metrics = metrics.clone();
        let seen = window_armed.clone();
        arm(SESSION, Step::BeforeLaunchWrite, move || {
            seen.store(
                hook_metrics.hooks_armed().1,
                std::sync::atomic::Ordering::SeqCst,
            );
        });
        (client_b.start)();

        assert!(
            !window_armed.load(std::sync::atomic::Ordering::SeqCst),
            "the previous loop's window hook survived until the launch-point write"
        );
        assert_eq!(
            metrics.hooks_armed(),
            (true, true),
            "and the new loop owns both hooks"
        );
        assert_ne!(metrics.abr_owner(), 0, "the new loop owns the encoder");
    }

    /// #1599: a rung step that passed `as_owner` must not publish its floor/rung echo after a
    /// takeover claimed the encoder and wrote the launch point back. Deterministic: the pause
    /// is `BeforeEchoPublish`, exactly between the rung write and the echo publish. Without the
    /// fix the echo still lands at the rung step's floor/rung, over the launch point the
    /// takeover just wrote.
    #[test]
    fn a_takeover_between_the_rung_write_and_its_echo_keeps_the_launch_echo() {
        use start_pause::{arm, Step};
        init();
        const SESSION: &str = "rung-echo-takeover-1";
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let cfg = smooth_rung_cfg(8000);
        let Ok(encoder) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        let stage = super::super::scale_stage::build_scale_stage(&cfg, None).unwrap();
        assert!(stage.supported, "the software arm always carries the lever");
        let lever = Arc::new(EncodeResolutionLever::new(stage, encoder.clone(), |_| {}));

        let (client_a, abr) = feedback_abr_armed(
            &encoder,
            &cfg,
            metrics.clone(),
            trace.clone(),
            SESSION.into(),
            Some(lever.clone()),
        )
        .expect("openh264enc takes live writes");
        let client_b = feedback_abr(
            &encoder,
            &cfg,
            metrics.clone(),
            trace,
            SESSION.into(),
            Some(lever.clone()),
        )
        .expect("openh264enc takes live writes");
        (client_a.start)();
        assert_eq!(
            metrics.hooks_armed(),
            (true, true),
            "the first loop owns both hooks"
        );

        // Two readings in a row under the rate take the governor's rate (not just the
        // setpoint) to what the link carries: 1000 kbit/kb fits no engage line, so the
        // planner wants a size step.
        let t0 = std::time::Instant::now();
        abr.report(Some(1000.0), t0); // the first reading: under, not yet a move
        abr.report(Some(1000.0), t0 + std::time::Duration::from_millis(100)); // rate moves
        let rate = abr.governor.lock().unwrap().rate_kbps();
        assert!(rate <= 1000.0, "the governor's rate stayed at {rate}");

        // The pause: the takeover (the second transport's `start`) lands exactly between the
        // rung write (as_owner) and the echo publish.
        let b = client_b;
        arm(SESSION, Step::BeforeEchoPublish, move || (b.start)());
        // The rate has been under the band for more than `RATE_CONFIRM`: this report's
        // `step_rung` plans the step, passes as_owner (Loop A still owns), writes the rung,
        // then reaches the pause. No sleeps: the clock is supplied.
        abr.report(Some(1000.0), t0 + std::time::Duration::from_millis(1500));

        // The takeover now owns the encoder, so step_rung's echo publish is skipped: the
        // echoed floor and ladder rung stay at the launch values the takeover wrote.
        let now = std::time::Instant::now();
        assert_eq!(
            metrics.drain_window(now).abr_floor_kbps,
            None,
            "the echoed floor must stay at launch, not the rung step's floor"
        );
        assert_eq!(
            metrics.drain_window(now).ladder_res_rung,
            None,
            "the echoed ladder rung must stay at launch, not the rung step's rung"
        );
        assert_ne!(metrics.abr_owner(), 0, "the new loop owns the encoder");
    }

    /// #1040: a WebRTC answer replaced the video transport under a streaming WebTransport
    /// client (`WebRtcSlot::replace_video`), and that peer never connected. The client's
    /// loop lost the encoder to nobody: its next estimate takes it back, from launch, with
    /// no second `start` (`webtransport::Control` starts once per client).
    #[test]
    fn a_loop_that_lost_the_encoder_to_nobody_drives_it_again_from_launch() {
        init();
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let mut cfg = cfg_with_floors(0, Some(500));
        cfg.abr_governor.min_interval_ms = 1;
        let encoder = gst::ElementFactory::make("openh264enc").build().unwrap();
        let lever = software_lever((cfg.stream.width, cfg.stream.height));
        let client =
            feedback_abr(&encoder, &cfg, metrics.clone(), trace, "s".into(), None).unwrap();
        let bitrate = || encoder.property::<u32>("bitrate") / 1000;
        let pause = || std::thread::sleep(std::time::Duration::from_millis(5));
        (client.start)();
        pause();
        (client.observe)(2000.0, 0.0, false);
        assert!(
            bitrate() < 11_500,
            "the client's loop drove the encoder down"
        );

        reset_to_launch(&encoder, &cfg, Some(&lever), &metrics);
        assert_eq!(bitrate(), 11_500, "the replacement put it back at launch");

        // Its governor starts again too: the old one would sit out its down dwell here.
        (client.observe)(2000.0, 0.0, false);
        pause();
        (client.observe)(2000.0, 0.0, false);
        let driven = bitrate();
        assert!(
            driven < 11_500,
            "the abandoned takeover left the client with no ABR ({driven} kbit/s)"
        );
    }

    /// #1321: `Rate::observe`'s queue flag reaches the governor. With reports flowing, an
    /// estimate inside the deadband under the setpoint moves the encoder only when it is legacy's
    /// queue bound (`abr::Governor::set_queue_bound`).
    #[test]
    fn a_queue_bound_estimate_inside_the_deadband_lowers_the_encoder() {
        init();
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let mut cfg = cfg_with_floors(0, Some(500));
        cfg.abr_governor.min_interval_ms = 1;
        let Ok(encoder) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        let client =
            feedback_abr(&encoder, &cfg, metrics.clone(), trace, "q".into(), None).unwrap();
        let bitrate = || encoder.property::<u32>("bitrate") / 1000;
        let pause = || std::thread::sleep(std::time::Duration::from_millis(5));
        (client.start)();
        pause();
        let launch = bitrate();
        (client.measured)(None);
        (client.observe)(11_000.0, 0.0, false);
        assert_eq!(bitrate(), launch, "inside the deadband");
        pause();
        (client.measured)(None);
        (client.observe)(11_000.0, 0.0, true);
        assert_eq!(bitrate(), 11_000, "the queue bound");
    }

    /// #1694: the setpoint follows a standing queue down only where a bitrate write is free; on NVENC
    /// and VA each costs a keyframe (`report_write_gap`).
    #[test]
    fn only_nvenc_and_va_are_keyed() {
        for (encoder, want) in [
            (EncoderChoice::Vulkan, false),
            (EncoderChoice::Openh264, false),
            (EncoderChoice::Nvenc, true),
            (EncoderChoice::Va, true),
        ] {
            assert_eq!(keyed(encoder), want, "{encoder:?}");
            use crate::session::settings::{
                parse_wt_audio_pacing,
                WtAudioPacing::{Keyed, Off},
            };
            let (default, smooth) = (parse_wt_audio_pacing(None), AbrMode::Smooth);
            assert_eq!(
                audio_pacing(default, encoder, smooth),
                !want,
                "{encoder:?}: the default"
            );
            assert!(
                audio_pacing(Keyed, encoder, smooth),
                "{encoder:?}: opted in"
            );
            assert!(!audio_pacing(Off, encoder, smooth), "{encoder:?}: off");
            // `protective` keeps the 0.6.4 sender on NVENC and VA, opted in or not.
            let protective = audio_pacing(Keyed, encoder, AbrMode::Protective);
            assert_eq!(protective, !want, "{encoder:?}: protective");
        }
    }

    // ---- the re-take's two windows (#1295) ----

    /// #1295 (1), check-then-claim: `observe` finds the encoder orphaned, and a replacement
    /// transport's WebRTC loop starts in the window before this loop claims it. The claim is
    /// a compare-exchange, so the loop that started keeps the encoder; a plain store took it
    /// from that loop, and its viewer was left with no ABR for the rest of the session.
    #[test]
    fn a_retake_that_lost_the_encoder_meanwhile_does_not_take_it_from_its_new_loop() {
        use start_pause::{arm, Step};
        init();
        const SESSION: &str = "retake-races-1";
        const OTHER: u64 = u64::MAX;
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let mut cfg = cfg_with_floors(0, Some(500));
        cfg.abr_governor.min_interval_ms = 1;
        let Ok(encoder) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        let choice = cfg.encoder;
        let client = feedback_abr(&encoder, &cfg, metrics.clone(), trace, SESSION.into(), None)
            .expect("this encoder takes live writes");
        let bitrate = || encoder.property::<u32>("bitrate") / 1000;
        let pause = || std::thread::sleep(std::time::Duration::from_millis(5));
        (client.start)();
        pause();
        (client.observe)(2000.0, 0.0, false);
        pause();
        assert!(
            bitrate() < 11_500,
            "the client's loop drove the encoder down"
        );

        // A transport replacement put the encoder back at launch, owned by nobody (#1040).
        let lever = software_lever((1920, 1080));
        reset_to_launch(&encoder, &cfg, Some(&lever), &metrics);
        assert_eq!(bitrate(), 11_500, "back at launch");
        assert_eq!(metrics.abr_owner(), 0);

        // …and another transport's loop starts inside the client's next re-take: between its
        // `orphaned()` read and its claim.
        let (hook_metrics, hook_encoder) = (metrics.clone(), encoder.clone());
        arm(SESSION, Step::BeforeClaim, move || {
            hook_metrics.claim_abr(OTHER);
            write_encoder_bitrate(&hook_encoder, choice, 3000, 60);
        });
        (client.observe)(2000.0, 0.0, false);
        pause();

        assert_eq!(
            metrics.abr_owner(),
            OTHER,
            "the loop that started in the window kept the encoder"
        );
        assert_eq!(
            bitrate(),
            3000,
            "and the re-take wrote nothing over what that loop set"
        );
    }

    /// #1295 (2), start-then-teardown: a *reset* (a transport replacement or a rebuild,
    /// `clear_hooks`) lands inside `start`, after the claim and before the hooks. The owner
    /// check refuses them: registering them then rebuilt the encoder → probe → metrics →
    /// hook → encoder cycle the reset had just broken, and the encoder was never released.
    /// (A session *end* is covered by the two tests below, which the owner alone cannot see.)
    #[test]
    fn a_reset_that_lands_between_the_claim_and_the_hooks_installs_none() {
        use start_pause::{arm, Step};
        init();
        const SESSION: &str = "retake-races-2";
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let cfg = cfg_with_floors(0, Some(500));
        let Ok(encoder) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        let client = feedback_abr(&encoder, &cfg, metrics.clone(), trace, SESSION.into(), None)
            .expect("this encoder takes live writes");

        let reset = metrics.clone();
        arm(SESSION, Step::BeforeHooks, move || reset.clear_hooks());
        (client.start)();

        assert_eq!(
            metrics.hooks_armed(),
            (false, false),
            "a hook registered after the reset keeps the encoder alive for good"
        );
        assert_eq!(metrics.abr_owner(), 0, "and no loop owns it any more");
    }

    /// #1295 (review, seat B): the teardown can land BEFORE the claim, not only after it. A
    /// `Take` claim then stores a nonzero owner over the 0 the teardown left, and an
    /// owner-only check installs both hooks — the encoder → probe → metrics → hook → encoder
    /// cycle is rebuilt for good. `Control::feed`'s client-gone check is one instruction
    /// earlier, so this is the same window from the other side.
    #[test]
    fn a_start_after_the_sessions_teardown_installs_no_hooks() {
        use start_pause::{arm, Step};
        init();
        const SESSION: &str = "retake-races-3";
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let cfg = cfg_with_floors(0, Some(500));
        let Ok(encoder) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        let client = feedback_abr(&encoder, &cfg, metrics.clone(), trace, SESSION.into(), None)
            .expect("this encoder takes live writes");

        // The runner's teardown (its `MetricsHookGuard`), before this loop claims at all.
        let teardown = metrics.clone();
        arm(SESSION, Step::BeforeClaim, move || teardown.end_hooks());
        (client.start)();

        assert_eq!(
            metrics.hooks_armed(),
            (false, false),
            "a session that ended admits no ABR hook, whatever the owner says"
        );
        assert_eq!(metrics.abr_owner(), 0, "and no loop owns it");
    }

    /// #1295 (review, seat B): the same window on the re-take path. An already-started
    /// client's next estimate finds the encoder orphaned (the teardown's 0), wins the
    /// compare-exchange on it, and installs both hooks — unless registration knows the
    /// session ended. No pause hook is needed: the teardown simply lands in between.
    #[test]
    fn a_retake_after_the_sessions_teardown_installs_no_hooks() {
        init();
        const SESSION: &str = "retake-races-4";
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let mut cfg = cfg_with_floors(0, Some(500));
        cfg.abr_governor.min_interval_ms = 1;
        let Ok(encoder) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        let client = feedback_abr(&encoder, &cfg, metrics.clone(), trace, SESSION.into(), None)
            .expect("this encoder takes live writes");
        // A client that has started once, as `Control::feed` leaves it.
        (client.start)();
        assert_eq!(metrics.hooks_armed(), (true, true), "both ways in armed it");

        // The session ends, then the client's in-flight estimate arrives.
        metrics.end_hooks();
        (client.observe)(5000.0, 0.0, false);

        assert_eq!(
            metrics.hooks_armed(),
            (false, false),
            "the re-take re-armed a hook on an ended session"
        );
        assert_eq!(metrics.abr_owner(), 0, "and it kept no owner");
    }

    // ---- the ladder on a WebTransport session (#1320) ----

    /// #1320: the WebTransport loop's own resolution rung, end to end, through the `Rate`
    /// closures `feedback_abr` hands the transport (`observe`, then `measured`, as
    /// `Control::feedback` calls them). A link that carries far less than the floor steps the
    /// ENCODE size down through the same [`EncodeResolutionLever`] the manual display PATCH
    /// uses, keeps the frame rate, and takes the floor and the setpoint with it.
    ///
    /// Nothing else covers this: every other `feedback_abr` test passes `None` for the lever,
    /// and the replays below arm the loop directly.
    ///
    /// What it does NOT prove: that a session's start hands the session's own lever in.
    /// This test supplies the lever itself, so deleting the `Some(session.lever.clone())`
    /// argument at the WebTransport attach site (`runner.rs`, `SessionTransports::attach`)
    /// leaves it green. Pinning that needs a runner-level attach, which builds the encode
    /// pipeline and the WebRTC slot beside it (a registry, a real encoder, an audio plan) —
    /// a harness of its own, not a unit test.
    #[test]
    fn a_webtransport_client_under_the_floor_steps_the_resolution_rung() {
        init();
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, mut traces) = tokio::sync::mpsc::channel(64);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        // The owner's shape at a size the software arm can encode: the 16:9 family down to
        // 720p, the ladder armed resolution-first, the fps rung off.
        let mut settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        settings.encoder = EncoderChoice::Openh264;
        settings.abr_mode = AbrMode::Smooth;
        settings.ladder.resolution_enabled = true;
        settings.ladder.res.min_height = 720; // these tests pin the 720p floor, whatever the default
        settings.ladder.order = ladder::LadderOrder::ResFirst;
        let stream = crate::session::StreamParams {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 8000,
            h264_profile: "constrained-baseline".to_string(),
            codec: Codec::H264,
            abr_floor_kbps: 0,
            mic: false,
        };
        let cfg = SessionConfig::for_assignment_with(&settings, stream, None);
        let launch_floor = cfg.abr_config().expect("smooth arms the ABR").floor_kbps;
        assert_eq!(launch_floor, 2400, "8000 kbit/s at abr_floor_ratio 0.3");
        let encoder = gst::ElementFactory::make("openh264enc").build().unwrap();
        let stage = super::super::scale_stage::build_scale_stage(&cfg, None).unwrap();
        assert!(stage.supported, "the software arm always carries the lever");
        let lever = Arc::new(EncodeResolutionLever::new(stage, encoder.clone(), |_| {}));

        let client = feedback_abr(
            &encoder,
            &cfg,
            metrics.clone(),
            trace,
            "s".into(),
            Some(lever.clone()),
        )
        .expect("openh264enc takes live writes");
        (client.start)();

        // A report every 100 ms (`REPORT_EVERY`) saying the link held the sender to
        // 1000 kbit/s. The closures read the wall clock, so this test waits out
        // `RATE_CONFIRM` for real.
        for _ in 0..15 {
            (client.observe)(1000.0, 0.0, false);
            (client.measured)(Some(1000.0));
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_eq!(
            lever.stage().requested(),
            (1280, 720),
            "1000 kbit/s fits no engage line (900p 3651, 720p 2612): the floor rung, in one step"
        );
        assert_eq!(lever.stage().current_fps(), 60, "the frame rate is kept");
        assert_eq!(
            encoder.property::<u32>("bitrate"),
            1_306_000,
            "the encoder at the new floor"
        );
        let w = metrics.drain_window(std::time::Instant::now());
        assert_eq!(w.ladder_res_rung, Some(2));
        assert_eq!(
            w.abr_floor_kbps,
            Some(1306.0),
            "2400 × (1280×720 / 1920×1080)^0.75, in force with the step"
        );
        assert_eq!(
            w.abr_setpoint_kbps,
            Some(1306.0),
            "under the launch floor of 2400"
        );

        let steps: Vec<_> = std::iter::from_fn(|| traces.try_recv().ok())
            .map(|(_, e)| e)
            .filter(|e| e.event == "abr.ladder.step")
            .collect();
        assert_eq!(steps.len(), 1, "one step, not one per report");
        assert_eq!(steps[0].payload["rung"], "resolution");
        assert_eq!(steps[0].payload["reason"], "rate");
        assert_eq!(steps[0].payload["from"], 0);
        assert_eq!(steps[0].payload["to"], 2);
        assert_eq!(
            steps[0].payload["floor_kbps"], 1306,
            "the floor in effect AFTER the step"
        );
        assert_eq!(steps[0].payload["setpoint_kbps"], 1306);
    }

    /// #1810: an estimator pinned at its floor says nothing more, so the second look at a
    /// limited step down must come from the clock, well before the ~5 s drain tick (which
    /// this test never runs).
    #[test]
    fn a_limited_step_down_is_looked_at_again_without_another_estimate() {
        init();
        let metrics = Arc::new(SessionMetrics::new("smooth", 60));
        let (tx, _traces) = tokio::sync::mpsc::channel(64);
        let trace =
            crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
        let mut settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        settings.encoder = EncoderChoice::Openh264;
        settings.abr_mode = AbrMode::Smooth;
        settings.abr_governor.min_interval_ms = 1;
        let stream = crate::session::StreamParams {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 8_000,
            h264_profile: "constrained-baseline".to_string(),
            codec: Codec::H264,
            abr_floor_kbps: 3_000,
            mic: false,
        };
        let cfg = SessionConfig::for_assignment_with(&settings, stream, None);
        let encoder = gst::ElementFactory::make("openh264enc").build().unwrap();
        let (abr_loop, plan) = arm(
            &encoder,
            &cfg,
            metrics.clone(),
            trace,
            "s".into(),
            None,
            RTPGCCBWE,
        )
        .expect("openh264enc takes live writes");
        start(&abr_loop, &plan, Box::new(|| 3_000.0), Claim::Take);
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(abr_loop.observe(3_000.0, 0.0, false, true, std::time::Instant::now()));
        let setpoint = || abr_loop.governor.lock().unwrap().setpoint_kbps();
        assert_eq!(setpoint(), 7_000, "the first step is limited");

        reobserve_later(&abr_loop, || Some(3_000.0));
        let t0 = std::time::Instant::now();
        while setpoint() != 3_000 && t0.elapsed() < std::time::Duration::from_secs(4) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(setpoint(), 3_000);
        assert_eq!(encoder.property::<u32>("bitrate"), 3_000_000);
    }

    // ---- #1376: the per-report loop on WebTransport, replayed ----

    /// A WebTransport session as the owner's throttle round runs it (1440p120 at 10 Mbit/s,
    /// `res_first`, the frame-rate rung off) on a software encoder and lever, armed and
    /// started as `feedback_abr` does, fed one receiver report every 100 ms on a test clock
    /// through [`Wt::report`]'s link.
    struct Wt {
        abr_loop: Arc<AbrLoop>,
        lever: Arc<EncodeResolutionLever>,
        encoder: gst::Element,
        traces: tokio::sync::mpsc::Receiver<(String, TraceEvent)>,
        /// Every trace event so far, in order.
        seen: Vec<TraceEvent>,
        est: f64,
        t0: std::time::Instant,
        /// The session's telemetry, held here as the runner holds it.
        metrics: Arc<SessionMetrics>,
    }

    impl Wt {
        fn new(floor_follows_rung: bool) -> Self {
            Self::named(floor_follows_rung, "s")
        }

        /// As [`Wt::new`] with its own session id, for a test that arms a [`start_pause`].
        fn named(floor_follows_rung: bool, session_id: &str) -> Self {
            init();
            let metrics = Arc::new(SessionMetrics::new("smooth", 120));
            let (tx, traces) = tokio::sync::mpsc::channel(4096);
            let trace =
                crate::session::runner::DiagnosticEventTx::new(tx, Arc::default(), Arc::default());
            let mut settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
            settings.encoder = EncoderChoice::Openh264;
            settings.abr_mode = AbrMode::Smooth;
            settings.ladder.resolution_enabled = true;
            settings.ladder.res.min_height = 720; // pins the 720p floor, whatever the default
            settings.ladder.order = ladder::LadderOrder::ResFirst;
            settings.ladder.floor_follows_rung = floor_follows_rung;
            let stream = crate::session::StreamParams {
                width: 2560,
                height: 1440,
                fps: 120,
                bitrate_kbps: 10_000,
                h264_profile: "constrained-baseline".to_string(),
                codec: Codec::H264,
                abr_floor_kbps: 0,
                mic: false,
            };
            let cfg = SessionConfig::for_assignment_with(&settings, stream, None);
            let encoder = gst::ElementFactory::make("openh264enc").build().unwrap();
            let stage = super::super::scale_stage::build_scale_stage(&cfg, None).unwrap();
            let lever = Arc::new(EncodeResolutionLever::new(stage, encoder.clone(), |_| {}));
            let (abr_loop, plan) = arm(
                &encoder,
                &cfg,
                metrics.clone(),
                trace,
                session_id.into(),
                Some(lever.clone()),
                "webtransport feedback",
            )
            .expect("openh264enc takes live writes");
            start(&abr_loop, &plan, Box::new(|| 10_000.0), Claim::Take);
            Self {
                abr_loop,
                lever,
                encoder,
                traces,
                seen: Vec::new(),
                est: 10_000.0,
                t0: std::time::Instant::now(),
                metrics,
            }
        }

        /// One receiver report at `ms` through a link that carries at most `link_kbps`,
        /// with `webtransport::congestion`'s estimator coarsely modelled: the encoder sends
        /// at the setpoint; a link that holds it back cuts the estimate to 0.85 × what
        /// arrived and makes the report a reading (`Estimator::measured`), otherwise the
        /// estimate grows 8 %/s, never past 1.5 × what arrived. `Control::feed`'s order: the
        /// reading, then the estimate.
        fn report(&mut self, ms: u64, link_kbps: f64) {
            let sent = self.setpoint() as f64;
            let recv = sent.min(link_kbps);
            let reading = if recv < 0.95 * sent {
                self.est = self.est.min(0.85 * recv);
                Some(self.est.max(0.85 * recv))
            } else {
                self.est = (self.est * 1.08f64.powf(0.1))
                    .min(1.5 * recv + 10.0)
                    .min(10_000.0);
                None
            };
            self.feed(ms, self.est, reading);
        }

        fn feed(&mut self, ms: u64, est: f64, reading: Option<f64>) {
            let now = self.t0 + std::time::Duration::from_millis(ms);
            self.abr_loop.report(reading, now);
            self.abr_loop.observe(est, 0.0, false, true, now);
            while let Ok((_, e)) = self.traces.try_recv() {
                self.seen.push(e);
            }
        }

        /// Reports every 100 ms over `[from_ms, to_ms)`.
        fn link(&mut self, from_ms: u64, to_ms: u64, link_kbps: impl Fn(u64) -> f64) {
            for ms in (from_ms..to_ms).step_by(100) {
                self.report(ms, link_kbps(ms));
            }
        }

        fn setpoint(&self) -> u32 {
            self.abr_loop.governor.lock().unwrap().setpoint_kbps()
        }

        /// openh264enc's `bitrate` is bit/s.
        fn bitrate(&self) -> u32 {
            self.encoder.property::<u32>("bitrate") / 1000
        }

        fn size(&self) -> (i32, i32) {
            self.lever.stage().requested()
        }

        /// Make the scale stage report `size` as negotiated (`ScaleStage::current`), as a
        /// running pipeline does until a resize lands; without it the stage reports the
        /// size it was asked for, so every step lands at once.
        fn negotiated(&self, (w, h): (i32, i32)) {
            let pad = self.lever.stage().filter.as_ref().unwrap();
            let pad = pad.static_pad("src").unwrap();
            pad.set_active(true).unwrap();
            pad.push_event(gst::event::StreamStart::new("s"));
            let caps = gst::Caps::builder("video/x-raw")
                .field("width", w)
                .field("height", h)
                .build();
            pad.push_event(gst::event::Caps::new(&caps));
            assert_eq!(self.lever.current(), (w, h));
        }

        fn rung_steps(&self) -> Vec<(i64, i64)> {
            self.events("abr.ladder.step")
                .iter()
                .map(|s| (s["from"].as_i64().unwrap(), s["to"].as_i64().unwrap()))
                .collect()
        }

        fn events(&self, name: &str) -> Vec<&serde_json::Value> {
            self.seen
                .iter()
                .filter(|e| e.event == name)
                .map(|e| &e.payload)
                .collect()
        }
    }

    /// An ordinary drop, 10 → 6 Mbit/s, a rung's worth: the setpoint is at the estimate
    /// 100 ms after the first report under the link, and the rung at 1080p 1 s after that,
    /// in one step that holds for a minute. On the old code the governor took −12.5 % per 7 s
    /// and the rung moved on 5 s windows: neither within a second.
    #[test]
    fn an_ordinary_drop_moves_the_setpoint_in_100_ms_and_the_rung_once_in_a_second() {
        let mut wt = Wt::new(true);
        wt.link(0, 5000, |_| 20_000.0);
        assert_eq!(
            (wt.setpoint(), wt.size()),
            (10_000, (2560, 1440)),
            "a clean link holds"
        );
        assert!(
            wt.seen.is_empty(),
            "{:?}",
            wt.seen.iter().map(|e| e.event).collect::<Vec<_>>()
        );

        wt.link(5000, 5200, |_| 6000.0);
        assert_eq!(
            wt.bitrate(),
            5100,
            "the estimate (0.85 × 6000) within 200 ms"
        );
        wt.link(5200, 6100, |_| 6000.0);
        assert_eq!(
            wt.size(),
            (2560, 1440),
            "not before a second of the rate under the band"
        );
        wt.link(6100, 6200, |_| 6000.0);
        assert_eq!(
            wt.size(),
            (1920, 1080),
            "1080p: 0.6 × B = 3897 fits the rate"
        );
        wt.link(6200, 66_000, |_| 6000.0);
        let steps = wt.events("abr.ladder.step");
        assert_eq!(steps.len(), 1, "one step: {steps:?}");
        assert_eq!(steps[0]["reason"], "rate");
        assert_eq!(wt.size(), (1920, 1080));
        let retargets = wt.events("abr.retarget").len();
        assert!(
            retargets <= 61,
            "under one a second, not one per report (610): {retargets}"
        );
    }

    /// The #1320 series, 10 → 1.5 Mbit/s: the rung, the floor and the setpoint reach 720p
    /// together in one step, 1.1 s after the first report under the link, and stay there
    /// for the minute; the frame rate is kept. With `abr_ladder_floor_follows_rung=false`
    /// the rung still goes to the size the rate fits (the old collapse went by floors, which
    /// then never fit, and stopped at the deepest rung with the floor unmoved, as it is
    /// here by the operator's choice). The old window path took 10 s for the first rung.
    #[test]
    fn the_1320_cut_steps_once_to_the_rung_that_fits_and_holds() {
        for follows in [true, false] {
            let mut wt = Wt::new(follows);
            wt.link(0, 5000, |_| 20_000.0);
            wt.link(5000, 6000, |_| 1500.0);
            assert_eq!(wt.size(), (2560, 1440));
            assert_eq!(
                wt.bitrate(),
                3000,
                "the rate is 1275; the 1440p floor holds the setpoint"
            );
            wt.link(6000, 6200, |_| 1500.0);
            assert_eq!(wt.size(), (1280, 720), "no rung fits 1275: the floor rung");
            let floor = if follows { 1061 } else { 3000 };
            assert_eq!(
                wt.bitrate(),
                1275.max(floor),
                "floor_follows_rung={follows}"
            );
            assert_eq!(
                wt.lever.stage().current_fps(),
                120,
                "the frame rate is kept"
            );
            wt.link(6200, 66_000, |_| 1500.0);
            let steps = wt.events("abr.ladder.step");
            assert_eq!(steps.len(), 1, "{steps:?}");
            assert_eq!((&steps[0]["from"], &steps[0]["to"]), (&0.into(), &3.into()));
            assert_eq!(steps[0]["floor_kbps"], floor);
            assert_eq!(wt.size(), (1280, 720));
            if follows {
                // The up path probes one deadband over the link before a reading cuts it.
                assert!(wt.setpoint() <= 1725, "around the link: {}", wt.setpoint());
            }
        }
    }

    /// Recovery, 1.5 → 10 Mbit/s after the #1320 cut: the setpoint is never above the
    /// estimate, no step goes down, at most one step per rung crossed, and the launch size
    /// and the ceiling arrive as soon as the estimate does. The old code climbed one rung
    /// per two windows, 10 s apart.
    #[test]
    fn recovery_climbs_under_the_estimate_one_step_per_rung_at_most() {
        let mut wt = Wt::new(true);
        wt.link(0, 5000, |_| 20_000.0);
        wt.link(5000, 66_000, |_| 1500.0);
        let before = wt.events("abr.ladder.step").len();
        let (mut est_ceiling_at, mut sp_ceiling_at, mut rate_8000_at) = (None, None, None);
        for ms in (66_000..126_000).step_by(100) {
            wt.report(ms, 20_000.0);
            assert!(
                wt.setpoint() as f64 <= wt.est.max(1061.0),
                "{ms}: {} > {}",
                wt.setpoint(),
                wt.est
            );
            let rate = wt.abr_loop.governor.lock().unwrap().rate_kbps();
            if rate >= 8000.0 {
                rate_8000_at.get_or_insert(ms);
            }
            if wt.est >= 10_000.0 {
                est_ceiling_at.get_or_insert(ms);
            }
            if wt.setpoint() == 10_000 {
                sp_ceiling_at.get_or_insert(ms);
            }
        }
        let ups: Vec<_> = wt.events("abr.ladder.step")[before..]
            .iter()
            .map(|s| (s["from"].as_i64().unwrap(), s["to"].as_i64().unwrap()))
            .collect();
        assert!(ups.iter().all(|(f, t)| t < f), "no down step: {ups:?}");
        assert!(ups.len() <= 3, "at most one per rung crossed: {ups:?}");
        assert_eq!(wt.size(), (2560, 1440));
        let (est_at, sp_at) = (est_ceiling_at.unwrap(), sp_ceiling_at.unwrap());
        assert!(
            sp_at <= est_at + 1000,
            "the ceiling {sp_at} ms, the estimate's {est_at} ms"
        );
        let back = wt
            .seen
            .iter()
            .rfind(|e| e.event == "abr.ladder.step")
            .unwrap();
        assert_eq!(back.payload["to"], 0);
        assert!(rate_8000_at.is_some());
    }

    /// A link oscillating 3 ↔ 5 Mbit/s at 0.5 Hz for a minute moves the rung exactly once
    /// (to 720p, the size the low phase fits) and never back: the band and the up hold keep
    /// it. Old assertion (24ad172a): `<= 1`, which zero steps also passed.
    #[test]
    fn an_oscillating_link_changes_the_rung_exactly_once() {
        let mut wt = Wt::new(true);
        wt.link(0, 5000, |_| 20_000.0);
        wt.link(5000, 65_000, |ms| {
            if (ms / 1000) % 2 == 1 {
                3000.0
            } else {
                5000.0
            }
        });
        assert_eq!(wt.rung_steps(), vec![(0, 3)]);
    }

    /// Amendment 79 (#1434): the per-report loop publishes the governor's UNCLAMPED link
    /// rate, which is the value stream health judges against the floor: a session pinned
    /// there on a link that carries more keeps its rate above the floor, and one whose
    /// link carries the floor or less does not. Deleting the `set_abr_link_rate` call in
    /// `AbrLoop::report` leaves every drain reporting `None`.
    #[test]
    fn the_per_report_loop_publishes_the_unclamped_link_rate() {
        let mut wt = Wt::new(true);
        let t0 = wt.t0;
        assert!(
            wt.metrics.drain_window(t0).abr_link_rate_kbps.is_none(),
            "no report yet: not measured, never zero"
        );
        // A link that carries the ceiling: the rate is there and no floor binds.
        wt.link(0, 3000, |_| 20_000.0);
        let w = wt
            .metrics
            .drain_window(t0 + std::time::Duration::from_secs(3));
        let rate = wt.abr_loop.governor.lock().unwrap().rate_kbps();
        assert_eq!(w.abr_link_rate_kbps, Some(rate));
        assert_eq!(rate, 10_000.0, "the rate at the ceiling: {rate}");

        // A link carrying a tenth of it: the setpoint stops at a rung's floor, the rate
        // goes under it, and only the rate says so.
        wt.link(3000, 20_000, |_| 1000.0);
        let w = wt
            .metrics
            .drain_window(t0 + std::time::Duration::from_secs(20));
        let rate = wt.abr_loop.governor.lock().unwrap().rate_kbps();
        assert_eq!(w.abr_link_rate_kbps, Some(rate), "this report's rate");
        let setpoint = wt.setpoint() as f64;
        assert!(
            rate < setpoint,
            "the floor holds the setpoint at {setpoint} kbps, the link carries {rate}"
        );
    }

    /// Amendment 79 (#1434) round 3: a report already past its owner check when another
    /// transport takes the encoder stores its rate AFTER the takeover's clear, and a WebRTC
    /// successor never writes one to replace it. The rate is tagged with the loop that wrote
    /// it and the drain reports it only for the current owner, so that late store is
    /// invisible. Without the tag the drain reports the displaced loop's frozen rate.
    #[test]
    fn a_report_in_flight_at_a_takeover_leaves_no_link_rate() {
        use start_pause::{arm, Step};
        const SESSION: &str = "link-rate-race";
        let mut wt = Wt::named(true, SESSION);
        let t0 = wt.t0;
        wt.link(0, 3000, |_| 20_000.0);
        assert!(
            wt.metrics.drain_window(t0).abr_link_rate_kbps.is_some(),
            "the WebTransport loop publishes its rate while it owns the encoder"
        );
        // A WebRTC peer takes over between the loop's owner check and its store: the owner
        // changes, the launch point is written (the clear), then the old loop stores.
        let metrics = wt.metrics.clone();
        arm(SESSION, Step::BeforeRateStore, move || {
            metrics.claim_abr(u64::MAX);
            metrics.clear_abr_link_rate();
        });
        wt.report(3000, 20_000.0);
        assert_eq!(wt.metrics.abr_owner(), u64::MAX);
        assert!(
            wt.metrics
                .drain_window(t0 + std::time::Duration::from_secs(4))
                .abr_link_rate_kbps
                .is_none(),
            "the displaced loop's late store must not read as the new owner's rate"
        );
    }

    /// #1376 review A1/R1, seat A's replay on the owner's profile: at 900p a link
    /// alternating 2900 and 4200 kbit/s every 6 s crosses 900p's engage line (2965) in its
    /// low phase and 720p's recover line (3953) in its high one. Old code (24ad172a): down
    /// and back up every cycle. Now the first up after a down waits until the down is
    /// `min_step_s` (10 s) old, so every down comes at least `min_step_s + STEP_SETTLE +
    /// RATE_CONFIRM` (14 s) after the one before. A down stays prompt: 1 s after the first
    /// low phase begins.
    #[test]
    fn a_slow_oscillation_across_the_band_is_bounded() {
        let mut wt = Wt::new(true);
        wt.link(0, 5000, |_| 20_000.0);
        wt.link(5000, 20_000, |_| 4000.0);
        assert_eq!(wt.size(), (1600, 900), "0.85 × 4000 fits 900p");
        let before = wt.rung_steps().len();
        let mut downs = Vec::new();
        for ms in (20_000..80_000).step_by(100) {
            let low = ((ms - 20_000) / 6000) % 2 == 0;
            let was = wt.size();
            wt.report(ms, if low { 2900.0 } else { 4200.0 });
            if was != (1280, 720) && wt.size() == (1280, 720) {
                downs.push(ms);
            }
        }
        let steps = &wt.rung_steps()[before..];
        assert!(
            steps.iter().all(|s| *s == (2, 3) || *s == (3, 2)),
            "{steps:?}"
        );
        assert!(downs[0] <= 21_200, "down at {downs:?}");
        assert!(
            downs.len() >= 2 && downs.windows(2).all(|d| d[1] - d[0] >= 14_000),
            "{downs:?} {steps:?}"
        );
    }

    /// #1376 review A5 and S2: while a step has not landed (the encoder still reports the
    /// old size) nothing moves: the readings neither move the setpoint (old code, 24ad172a:
    /// they did once the 3 s settle ran out) nor step the rung again; when it lands the
    /// settle starts and the next step follows the rate. Deleting the `in_flight` latch in
    /// `step_rung` leaves the latch set and the session deaf to the rate.
    #[test]
    fn a_step_in_flight_holds_the_rate_and_the_rung_until_it_lands() {
        let mut wt = Wt::new(true);
        wt.negotiated((2560, 1440));
        wt.link(0, 5000, |_| 20_000.0);
        wt.link(5000, 6200, |_| 6000.0);
        assert_eq!(wt.size(), (1920, 1080), "asked for");
        assert_eq!(wt.lever.current(), (2560, 1440), "not landed");
        let setpoint = wt.setpoint();
        wt.link(6200, 12_000, |_| 1500.0);
        assert_eq!(wt.setpoint(), setpoint, "no reading counts in flight");
        assert_eq!(wt.rung_steps(), vec![(0, 1)]);
        wt.negotiated((1920, 1080));
        wt.link(12_000, 14_900, |_| 1500.0);
        assert_eq!(wt.setpoint(), setpoint, "the settle after it lands");
        wt.link(14_900, 20_000, |_| 1500.0);
        assert_eq!(wt.rung_steps(), vec![(0, 1), (1, 3)]);
    }

    /// #1376 review S2: a manual resize starts the settle (`mark_resized`), so the rate's
    /// next step waits 3 s after the size moved. Deleting the call steps 1 s after the cut.
    #[test]
    fn a_manual_resize_settles_before_the_rate_steps() {
        let mut wt = Wt::new(true);
        wt.link(0, 5000, |_| 20_000.0);
        wt.lever.set_rung_tagged(1600, 900, "test").unwrap();
        wt.link(5000, 7900, |_| 1500.0);
        assert!(wt.rung_steps().is_empty());
        assert_eq!(wt.setpoint(), 10_000, "no reading counts in the settle");
        wt.link(7900, 12_000, |_| 1500.0);
        assert_eq!(wt.rung_steps(), vec![(2, 3)]);
    }

    /// #1376 review A3: an encoder whose bitrate write costs a keyframe is written at most
    /// once a second however low `QUASAR_ABR_MIN_INTERVAL_MS` is set. Old code (24ad172a):
    /// the gap was `min_interval` itself, down to 1 ms.
    #[test]
    fn a_keyframe_costing_write_is_at_most_once_a_second() {
        use std::time::Duration;
        let ms = Duration::from_millis;
        for enc in [EncoderChoice::Nvenc, EncoderChoice::Va] {
            assert_eq!(report_write_gap(enc, ms(1)), ms(1000), "{enc:?}");
            assert_eq!(report_write_gap(enc, ms(3000)), ms(3000), "{enc:?}");
        }
        for enc in [EncoderChoice::Vulkan, EncoderChoice::Openh264] {
            assert_eq!(report_write_gap(enc, ms(1)), Duration::ZERO, "{enc:?}");
        }
    }

    /// #68: a clean link whose delay detector misreads it (the estimate under the setpoint
    /// every third report) while every datagram arrives as sent (no reading) moves nothing:
    /// no retarget and no step for a minute. The old governor took −12.5 % at once and every
    /// 7 s after.
    #[test]
    fn a_clean_link_misread_as_congested_moves_nothing() {
        let mut wt = Wt::new(true);
        for ms in (0..60_000).step_by(100) {
            let est = if (ms / 100) % 3 == 0 {
                6300.0
            } else {
                10_000.0
            };
            wt.feed(ms, est, None);
        }
        assert_eq!(wt.setpoint(), 10_000);
        assert!(
            wt.events("abr.retarget").is_empty(),
            "{:?}",
            wt.events("abr.retarget")
        );
        assert!(wt.events("abr.ladder.step").is_empty());
    }

    /// #1694 round 3 must 1: when a receiver report does not write via `observe_report` (e.g.
    /// setpoint already clamped at the launch floor) but triggers `step_rung`, which lowers the
    /// floor and cuts the setpoint via `cut_to`, `AbrLoop::report` must return `true` so
    /// `Control::feed` spends the active drain's write budget before the subsequent encoder
    /// restart.
    #[test]
    fn abr_report_returns_true_when_step_rung_cuts_down() {
        let mut wt = Wt::new(true);
        wt.link(0, 5000, |_| 20_000.0);
        // Drop link below 1440p's 3000 kbps floor: `observe_report` clamps setpoint at 3000.
        wt.link(5000, 6000, |_| 1500.0);
        assert_eq!(wt.size(), (2560, 1440));
        assert_eq!(wt.setpoint(), 3000);
        // Feed reports with `reading = None` (so `observe_report` cannot write) until `step_rung`
        // steps down, lowers the floor, and cuts setpoint via `cut_to`.
        let mut saw_step_write_down = false;
        for ms in (6000..7000).step_by(100) {
            let before_sp = wt.setpoint();
            let before_size = wt.size();
            let now = wt.t0 + std::time::Duration::from_millis(ms);
            let wrote_down = wt.abr_loop.report(None, now);
            if wt.size() != before_size {
                assert!(
                    wt.setpoint() < before_sp,
                    "step_rung must lower setpoint via cut_to (before {before_sp}, after {})",
                    wt.setpoint()
                );
                assert!(
                    wrote_down,
                    "AbrLoop::report must return true when step_rung cuts the setpoint down"
                );
                saw_step_write_down = true;
                break;
            }
        }
        assert!(saw_step_write_down, "expected rung step down with cut_to");
    }

    // ---- ResolutionLever ----

    fn software_lever(launch: (i32, i32)) -> EncodeResolutionLever {
        init();
        let mut settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        settings.encoder = EncoderChoice::Openh264;
        let stream = crate::session::StreamParams {
            width: launch.0,
            height: launch.1,
            fps: 60,
            bitrate_kbps: 8000,
            h264_profile: "constrained-baseline".to_string(),
            codec: crate::session::Codec::H264,
            abr_floor_kbps: 0,
            mic: false,
        };
        let cfg = SessionConfig::for_assignment_with(&settings, stream, None);
        let stage = super::super::scale_stage::build_scale_stage(&cfg, None).unwrap();
        let encoder = gst::ElementFactory::make("identity").build().unwrap();
        EncodeResolutionLever::new(stage, encoder, |_| {})
    }

    // The lever's rungs are the session's rung family — the same table the control plane's
    // validator steps along; the compositor's mode-ladder advertises it less the sizes meant
    // only for a starved link (`rungs::mode_ladder`).
    #[test]
    fn lever_exposes_the_sessions_rungs() {
        let lever = software_lever((1920, 1080));
        assert_eq!(
            lever.available_rungs(),
            vec![
                (1920, 1080),
                (1600, 900),
                (1280, 720),
                (960, 540),
                (640, 360)
            ]
        );
        assert_eq!(lever.current(), (1920, 1080));
    }

    // set_rung reports whether anything moved, and refuses an illegal size, never clamps.
    #[test]
    fn lever_set_rung_reports_change_and_refuses_illegal_sizes() {
        let lever = software_lever((1920, 1080));
        assert!(lever.set_rung(1280, 720).unwrap());
        assert!(
            !lever.set_rung(1280, 720).unwrap(),
            "repeat must be a no-op"
        );
        assert_eq!(lever.current(), (1280, 720));
        // Above the launch size: the compositor has no more pixels than this.
        assert!(lever.set_rung(2560, 1440).is_err());
        assert_eq!(lever.current(), (1280, 720));
    }

    // #535: a transport that replaces another starts from the launch operating point, not
    // from wherever the last peer's congestion left the encoder and the rungs.
    #[test]
    fn reset_to_launch_undoes_what_the_last_governor_did() {
        init();
        let cfg = cfg_with_floors(0, None);
        let launch_bps = cfg.stream.bitrate_kbps * 1000;
        let Ok(encoder) = gst::ElementFactory::make("openh264enc")
            .property("bitrate", launch_bps / 4)
            .build()
        else {
            return super::super::live_skip("this image has no openh264enc");
        };
        let lever = software_lever((cfg.stream.width, cfg.stream.height));
        lever.set_rung(1280, 720).unwrap();
        let metrics = SessionMetrics::new("smooth", cfg.stream.fps as u32);
        let held_by_hook = Arc::new(());
        let held = held_by_hook.clone();
        metrics.claim_abr(7);
        assert!(metrics.set_on_drain(
            7,
            Box::new(move || {
                let _ = &held;
            })
        ));
        metrics.set_abr_link_rate(7, 400.0);
        // #1462: the old loop stepped its governor down before its transport went away.
        metrics.set_abr_setpoint(400);

        reset_to_launch(&encoder, &cfg, Some(&lever), &metrics);

        let window = metrics.drain_window(std::time::Instant::now());
        // Amendment 79: another transport took the encoder; the old loop's rate is gone.
        assert!(
            window.abr_link_rate_kbps.is_none(),
            "a taken-over session carries no link rate"
        );
        // #1462: neither is the old loop's setpoint — the encoder runs at launch, so that
        // is what health must read until the new loop retargets.
        assert_eq!(
            window.abr_setpoint_kbps,
            Some(cfg.stream.bitrate_kbps as f64),
            "a taken-over session publishes the launch setpoint, not the old loop's"
        );

        assert_eq!(encoder.property::<u32>("bitrate"), launch_bps);
        assert_eq!(
            lever.stage().requested(),
            (cfg.stream.width, cfg.stream.height)
        );
        // The old loop's hooks hold its estimator; they must not outlive its transport.
        assert_eq!(Arc::strong_count(&held_by_hook), 1);
    }

    // A size a human chose survives the peer changing.
    #[test]
    fn reset_to_launch_leaves_a_pinned_size_alone() {
        init();
        let cfg = cfg_with_floors(0, None);
        let Ok(encoder) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        let lever = software_lever((cfg.stream.width, cfg.stream.height));
        lever.set_rung(1280, 720).unwrap();
        lever.set_pinned(true);
        let metrics = SessionMetrics::new("smooth", cfg.stream.fps as u32);

        reset_to_launch(&encoder, &cfg, Some(&lever), &metrics);

        assert_eq!(lever.stage().requested(), (1280, 720));
    }

    // The lever starts AUTO: the ladder owns the size until a human takes it.
    #[test]
    fn lever_starts_auto_and_records_a_pin() {
        let lever = software_lever((1920, 1080));
        assert!(!lever.pinned(), "a fresh session is ladder-owned (auto)");
        lever.set_pinned(true);
        assert!(lever.pinned());
        lever.set_pinned(false);
        assert!(!lever.pinned());
    }

    // Vulkan has no in-graph scaler when `vulkanscale` (#501) is absent, so its lever is
    // inert. A registry that carries `vulkanscale` makes the pair supported and voids the
    // premise, so skip rather than fail (#533), on the shared
    // `scale_stage::vulkanscale_present()` gate.
    #[test]
    fn lever_on_an_unsupported_path_errors() {
        init();
        if super::super::scale_stage::vulkanscale_present() {
            return crate::test_skip::self_skip("this registry carries vulkanscale");
        }
        let mut settings = crate::session::settings::RuntimeSettings::baseline_with(&|_| None);
        settings.encoder = EncoderChoice::Vulkan;
        let stream = crate::session::StreamParams {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 8000,
            h264_profile: "constrained-baseline".to_string(),
            codec: crate::session::Codec::H264,
            abr_floor_kbps: 0,
            mic: false,
        };
        let cfg = SessionConfig::for_assignment_with(&settings, stream, None);
        let stage = super::super::scale_stage::build_scale_stage(&cfg, None).unwrap();
        assert!(!stage.supported);
        let lever = EncodeResolutionLever::new(
            stage,
            gst::ElementFactory::make("identity").build().unwrap(),
            |_| {},
        );
        let err = lever.set_rung(1280, 720).unwrap_err().to_string();
        assert!(err.contains("unsupported"), "got {err}");
    }

    // ---- observe_resolution_rung: the rung-4 decide-and-actuate step ----
    //
    // Against a FAKE lever, so resync-to-live, the sticky disable on a refusal, and the
    // one-window in-flight grace are testable without a live encode pipeline. The pure
    // rung arithmetic is covered in `session::ladder`.

    use crate::session::adaptation::AdaptationState;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeLever {
        rungs: Vec<(i32, i32)>,
        current: Mutex<(i32, i32)>,
        /// The rate `set_fps` last accepted, and whether the lever has one at all.
        fps: Mutex<i32>,
        fps_lever: bool,
        fps_calls: AtomicUsize,
        /// Refuse every `set_rung` (the "this encode path cannot resize" lever).
        refuse: bool,
        /// Don't move `current` on a successful step: the renegotiation has not landed.
        lag: bool,
        calls: AtomicUsize,
    }

    impl FakeLever {
        fn new(rungs: Vec<(i32, i32)>) -> Self {
            let current = Mutex::new(rungs[0]);
            Self {
                rungs,
                current,
                fps: Mutex::new(120),
                fps_lever: true,
                fps_calls: AtomicUsize::new(0),
                refuse: false,
                lag: false,
                calls: AtomicUsize::new(0),
            }
        }
        /// A lever with no rate lever at all (an old image with no `videorate`).
        fn without_fps(rungs: Vec<(i32, i32)>) -> Self {
            Self {
                fps_lever: false,
                ..Self::new(rungs)
            }
        }
        fn fps(&self) -> i32 {
            *self.fps.lock().unwrap()
        }
        fn fps_calls(&self) -> usize {
            self.fps_calls.load(Ordering::Relaxed)
        }
        fn refusing(rungs: Vec<(i32, i32)>) -> Self {
            Self {
                refuse: true,
                ..Self::new(rungs)
            }
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::Relaxed)
        }
        /// A manual `session_display_update` landing outside the ladder.
        fn set_externally(&self, size: (i32, i32)) {
            *self.current.lock().unwrap() = size;
        }
    }

    impl ResolutionLever for FakeLever {
        fn available_rungs(&self) -> Vec<(i32, i32)> {
            self.rungs.clone()
        }
        fn current(&self) -> (i32, i32) {
            *self.current.lock().unwrap()
        }
        fn set_rung(&self, w: i32, h: i32) -> anyhow::Result<bool> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.refuse {
                return Err(anyhow::anyhow!("external resize is unsupported"));
            }
            if !self.lag {
                *self.current.lock().unwrap() = (w, h);
            }
            Ok(true)
        }
        fn set_fps(&self, fps: i32) -> anyhow::Result<bool> {
            self.fps_calls.fetch_add(1, Ordering::Relaxed);
            if !self.fps_lever {
                return Err(anyhow::anyhow!("this lever has no fps rung"));
            }
            *self.fps.lock().unwrap() = fps;
            Ok(true)
        }
    }

    const RES_CEILING: u32 = 8000;
    const RES_FLOOR: f64 = 3000.0;
    fn res_rungs() -> Vec<(i32, i32)> {
        vec![(1920, 1080), (1600, 900), (1280, 720)]
    }
    /// A planner-backed state; the defaults (60 fps, fps rung off) make the planner
    /// exactly the resolution rung.
    fn res_state(now: std::time::Instant) -> ResRungState {
        res_state_with(now, false, 60)
    }
    fn res_state_with(now: std::time::Instant, fps_enabled: bool, launch_fps: i32) -> ResRungState {
        let cfg = ladder::LadderConfig {
            resolution_enabled: true,
            fps_enabled,
            order: ladder::LadderOrder::Hybrid,
            ..ladder::LadderConfig::new()
        };
        ResRungState {
            planner: ladder::LadderPlanner::new(&cfg, res_rungs(), launch_fps, RES_CEILING, now),
            res_disabled: false,
            fps_disabled: false,
            in_flight: false,
            live: res_rungs()[0],
        }
    }
    /// One congested-at-the-floor window: the emergency path steps on the first qualifying
    /// window, so a test needs no dwell bookkeeping.
    fn emergency_step(
        st: &mut ResRungState,
        lever: &FakeLever,
        now: std::time::Instant,
    ) -> Option<ladder::PlannedStep> {
        observe_resolution_rung(
            st,
            lever,
            false,
            AdaptationState::NetworkCongested,
            3100.0,
            RES_FLOOR,
            now,
        )
    }
    /// The same window projected onto the RESOLUTION lever. The tests using it run an
    /// fps-less planner, so an fps step there is a bug, not an alternative.
    fn emergency_window(
        st: &mut ResRungState,
        lever: &FakeLever,
        now: std::time::Instant,
    ) -> Option<ladder::StepDecision> {
        match emergency_step(st, lever, now) {
            Some(ladder::PlannedStep::Resolution(d)) => Some(d),
            Some(other) => panic!("expected a resolution step, got {other:?}"),
            None => None,
        }
    }

    // A step is decided, actuated, and the machine and lever agree on the new size.
    #[test]
    fn the_rung_steps_and_actuates_on_the_lever() {
        let t = std::time::Instant::now();
        let lever = FakeLever::new(res_rungs());
        let mut st = res_state(t);
        let d = emergency_window(&mut st, &lever, t).expect("congested at the floor must step");
        assert_eq!((d.from, d.to), (0, 1));
        assert_eq!(lever.calls(), 1);
        assert_eq!(lever.current(), (1600, 900));
        assert_eq!(st.planner.res_size(), (1600, 900));
        assert!(
            !st.res_disabled && !st.fps_disabled,
            "a working lever must never retire a rung"
        );
    }

    // A lever that REFUSES retires the rung for the session and is never called again.
    #[test]
    fn a_refusing_lever_disables_the_rung_and_is_never_retried() {
        let t = std::time::Instant::now();
        let lever = FakeLever::refusing(res_rungs());
        let mut st = res_state(t);
        assert_eq!(
            emergency_window(&mut st, &lever, t),
            None,
            "a refused step must not be reported as actuated"
        );
        assert!(
            st.res_disabled,
            "the RESOLUTION rung is the one that refused"
        );
        for i in 1..10u64 {
            assert_eq!(
                emergency_window(&mut st, &lever, t + std::time::Duration::from_secs(30 * i)),
                None
            );
        }
        assert_eq!(lever.calls(), 1, "the lever must be tried exactly once");
    }

    // The size can move underneath the machine (a manual PATCH back to the launch size,
    // which also releases the pin). Without the resync the machine still believes it is at
    // rung 1 and the next window steps to rung 2, shrinking what the user just restored.
    #[test]
    fn an_external_size_change_resyncs_the_machine_before_it_steps_again() {
        let t = std::time::Instant::now();
        let lever = FakeLever::new(res_rungs());
        let mut st = res_state(t);
        // The ladder steps 0 → 1 on its own.
        assert_eq!(emergency_window(&mut st, &lever, t).map(|d| d.to), Some(1));
        // The window right after a step is the in-flight grace; it is also swallowed by
        // the machine's own settle window.
        let t1 = t + std::time::Duration::from_secs(30);
        assert_eq!(emergency_window(&mut st, &lever, t1), None);
        // A human PATCHes back to the launch size (the pin is released by that same
        // request, so the ladder is free to act again).
        lever.set_externally((1920, 1080));
        let t2 = t + std::time::Duration::from_secs(60);
        let d = emergency_window(&mut st, &lever, t2).expect("must step again");
        assert_eq!(
            (d.from, d.to),
            (0, 1),
            "the step must start from the size the user restored, not the stale rung"
        );
        assert_eq!(lever.current(), (1600, 900));
    }

    // The in-flight grace: `set_rung` is asynchronous, so the window right after a step
    // can still read the PREVIOUS size off the lever. That must NOT drag the machine back
    // onto the rung it just left.
    #[test]
    fn a_not_yet_negotiated_step_does_not_resync_the_machine_backwards() {
        let t = std::time::Instant::now();
        let mut lever = FakeLever::new(res_rungs());
        lever.lag = true; // the resize never lands
        let mut st = res_state(t);
        assert_eq!(emergency_window(&mut st, &lever, t).map(|d| d.to), Some(1));
        assert_eq!(lever.current(), (1920, 1080), "the fake never renegotiated");
        // The very next window is the grace window: no resync, so the machine holds rung 1.
        let t1 = t + std::time::Duration::from_secs(30);
        let _ = emergency_window(&mut st, &lever, t1);
        assert_eq!(
            st.planner.res_rung(),
            1,
            "the in-flight grace must hold the index"
        );
    }

    // A human pin freezes the rung: the machine still observes (so a release resumes
    // coherently) but the lever is never touched.
    #[test]
    fn a_human_pin_freezes_the_rung() {
        let t = std::time::Instant::now();
        let lever = FakeLever::new(res_rungs());
        let mut st = res_state(t);
        for i in 0..5u64 {
            assert_eq!(
                observe_resolution_rung(
                    &mut st,
                    &lever,
                    true, // human_pinned
                    AdaptationState::NetworkCongested,
                    3100.0,
                    RES_FLOOR,
                    t + std::time::Duration::from_secs(30 * i),
                ),
                None
            );
        }
        assert_eq!(
            lever.calls(),
            0,
            "a pinned session's lever is never touched"
        );
        assert_eq!(st.planner.res_rung(), 0);
    }

    // ---- D7: an fps step dispatches onto the lever's rate verb ----

    // Hybrid at a 1080p120 launch is already at the pivot, so the first step is the frame
    // rate and it lands on `set_fps`, not `set_rung`.
    #[test]
    fn an_fps_step_actuates_the_rate_lever_not_the_size_lever() {
        let t = std::time::Instant::now();
        let lever = FakeLever::new(res_rungs());
        let mut st = res_state_with(t, true, 120);
        let step = emergency_step(&mut st, &lever, t).expect("congested at the floor must step");
        assert!(
            matches!(step, ladder::PlannedStep::Fps(_)),
            "1080p launch is at the hybrid pivot ⇒ fps goes first, got {step:?}"
        );
        assert_eq!(lever.fps(), 60);
        assert_eq!(lever.fps_calls(), 1);
        assert_eq!(lever.calls(), 0, "the size lever must not be touched");
        assert_eq!(lever.current(), (1920, 1080));
        assert_eq!(st.planner.fps(), 60);
    }

    // The fps-only posture must step the frame rate and never touch the size lever: the
    // seed retires the resolution rung rather than pinning it, so `hybrid` falls through.
    #[test]
    fn an_fps_only_config_steps_fps_and_never_resolution() {
        let t = std::time::Instant::now();
        let lever = FakeLever::new(res_rungs());
        // The shape `enable_abr` seeds for `resolution_enabled = false`.
        let mut st = res_state_with(t, true, 120);
        st.res_disabled = true;

        let mut fps_steps = Vec::new();
        for i in 0..12u64 {
            match emergency_step(&mut st, &lever, t + std::time::Duration::from_secs(30 * i)) {
                Some(ladder::PlannedStep::Fps(d)) => fps_steps.push(d.to),
                Some(other) => panic!("a retired resolution rung must never step: {other:?}"),
                None => {}
            }
        }
        assert_eq!(
            fps_steps,
            vec![60],
            "120 → 60, and the rung is then exhausted"
        );
        assert_eq!(lever.fps(), 60);
        assert_eq!(lever.calls(), 0, "the SIZE lever is never touched");
        assert_eq!(lever.current(), (1920, 1080));
        assert_eq!(st.planner.res_rung(), 0, "the resolution rung never moved");
    }

    // A lever with no rate verb (an image without `videorate`) refuses once, and that must
    // retire the FPS rung ONLY — one shared flag took the working RESOLUTION rung down
    // with it, against `build_scale_stage`'s promise that it is unaffected.
    #[test]
    fn an_fps_refusal_retires_only_the_fps_rung() {
        let t = std::time::Instant::now();
        let lever = FakeLever::without_fps(res_rungs());
        let mut st = res_state_with(t, true, 120);
        // Hybrid at the 1080p pivot picks fps; the lever refuses.
        assert_eq!(emergency_step(&mut st, &lever, t), None);
        assert!(st.fps_disabled, "the fps rung is retired");
        assert!(!st.res_disabled, "the resolution rung must NOT be");

        // …and the resolution rung then steps normally, all the way to its floor.
        let mut seen = Vec::new();
        for i in 1..12u64 {
            if let Some(s) =
                emergency_step(&mut st, &lever, t + std::time::Duration::from_secs(30 * i))
            {
                seen.push(match s {
                    ladder::PlannedStep::Resolution(d) => d.to,
                    other => panic!("the retired fps rung must never be planned again: {other:?}"),
                });
            }
        }
        assert_eq!(seen, vec![1, 2], "the resolution rung keeps working");
        assert_eq!(lever.current(), (1280, 720));
        assert_eq!(
            lever.fps_calls(),
            1,
            "a refusing lever is tried exactly once"
        );
        assert_eq!(lever.calls(), 2, "one call per resolution step");
    }

    // The default trait method refuses rather than silently succeeding.
    #[test]
    fn the_default_fps_lever_refuses() {
        let lever = software_lever((1920, 1080));
        // EncodeResolutionLever overrides the default, but on a path with no
        // capsfilter/videorate it still refuses.
        let _ = lever.set_fps(30);
        struct Bare;
        impl ResolutionLever for Bare {
            fn available_rungs(&self) -> Vec<(i32, i32)> {
                vec![]
            }
            fn current(&self) -> (i32, i32) {
                (0, 0)
            }
            fn set_rung(&self, _w: i32, _h: i32) -> anyhow::Result<bool> {
                Ok(false)
            }
        }
        assert!(Bare.set_fps(60).is_err(), "the default must refuse");
    }

    // ---- encoder_saturation_fresh (#328 freshness derivation) ----
    //
    // Rolling state is `(was-saturated-last-window, EWMA baseline p95 ms)`.

    #[test]
    fn fresh_true_on_first_saturation_after_healthy() {
        let (fresh, new_state) = encoder_saturation_fresh(true, Some(20.0), (false, None));
        assert!(fresh, "transition into saturation is always fresh");
        // Baseline seeds from the first p95 sample.
        assert_eq!(new_state, (true, Some(20.0)));
    }

    // A transition is fresh even with no p95 sample (rising can't fire; transition does).
    #[test]
    fn fresh_true_on_transition_even_without_p95() {
        let (fresh, new_state) = encoder_saturation_fresh(true, None, (false, None));
        assert!(fresh, "transition alone (no p95) is still fresh");
        assert_eq!(
            new_state,
            (true, None),
            "None p95 leaves the baseline unchanged"
        );
    }

    // Steady-state saturation with a settled p95 is NOT fresh (#328): no transition, and
    // p95 == baseline so nothing is rising.
    #[test]
    fn fresh_false_on_steady_state_saturation() {
        let (fresh, new_state) = encoder_saturation_fresh(true, Some(20.0), (true, Some(20.0)));
        assert!(
            !fresh,
            "settled steady-state saturation is NOT fresh (#328)"
        );
        // EWMA: 0.3*20 + 0.7*20 = 20.0 (unchanged when p95 == baseline).
        assert_eq!(new_state, (true, Some(20.0)));
    }

    // A p95 within the 10% margin is jitter, not a climb: still not fresh.
    #[test]
    fn fresh_false_when_p95_rise_within_10pct_margin() {
        // 21.0 > 20.0*1.10 (= 22.0)? no.
        let (fresh, new_state) = encoder_saturation_fresh(true, Some(21.0), (true, Some(20.0)));
        assert!(!fresh, "a sub-10% p95 wobble is not a fresh degradation");
        // EWMA advances: 0.3*21 + 0.7*20 = 20.3.
        assert!((new_state.1.unwrap() - 20.3).abs() < 1e-9);
    }

    // `p95 > baseline*1.10` re-fires fresh mid-saturation, with no transition.
    #[test]
    fn fresh_true_when_p95_rises_past_10pct_margin() {
        let (fresh, new_state) = encoder_saturation_fresh(true, Some(25.0), (true, Some(20.0)));
        assert!(fresh, "a >10% p95 climb re-fires fresh mid-saturation");
        // 0.3*25 + 0.7*20 = 21.5.
        assert!((new_state.1.unwrap() - 21.5).abs() < 1e-9);
    }

    // The classifier label, not p95 alone, is the trigger: a non-saturated window is never
    // fresh however fast p95 rises.
    #[test]
    fn fresh_false_when_not_saturated_even_if_p95_rising() {
        let (fresh, new_state) = encoder_saturation_fresh(false, Some(99.0), (true, Some(20.0)));
        assert!(!fresh, "a non-saturated window is never fresh");
        // prev_saturated records false; the baseline still advances on the sample.
        assert!(!new_state.0);
        assert!((new_state.1.unwrap() - (0.3 * 99.0 + 0.7 * 20.0)).abs() < 1e-9);
    }

    // A Healthy window clears the saturated flag but CARRIES the EWMA baseline (advancing
    // it from its p95), so the next saturation still fires fresh via the transition branch.
    #[test]
    fn healthy_carries_baseline_but_clears_saturated_flag() {
        let (fresh1, state1) = encoder_saturation_fresh(false, Some(10.0), (true, Some(20.0)));
        assert!(!fresh1);
        assert!(
            !state1.0,
            "saturated flag cleared by a non-saturated window"
        );
        // Carried and advanced, not reset to None: 0.3*10 + 0.7*20 = 17.0.
        assert!((state1.1.unwrap() - 17.0).abs() < 1e-9);
        let (fresh2, _state2) = encoder_saturation_fresh(true, Some(17.0), state1);
        assert!(
            fresh2,
            "saturation after a healthy gap is a fresh transition"
        );
    }

    // None p95 samples never advance or clear a settled baseline.
    #[test]
    fn none_p95_leaves_baseline_intact() {
        let (_f, state) = encoder_saturation_fresh(true, None, (true, Some(18.5)));
        assert_eq!(state, (true, Some(18.5)), "None p95 → baseline unchanged");
    }

    // ---- write_encoder_bitrate: per-encoder unit mapping ----
    //
    // Only openh264enc exists in the dev image (no GPU at test time), so only the software
    // unit mapping runs against a real element; the VA/NVENC kbit/s mapping is pinned by
    // the writability-gate tests below.

    // openh264enc takes bit/s: a kbps retarget is written as kbps*1000.
    #[test]
    fn write_bitrate_openh264_maps_kbps_to_bits_per_second() {
        init();
        let enc = match gst::ElementFactory::make("openh264enc").build() {
            Ok(e) => e,
            Err(_) => return super::super::live_skip("this image has no openh264enc"),
        };
        write_encoder_bitrate(&enc, EncoderChoice::Openh264, 6000, 60);
        let got: u32 = enc.property("bitrate");
        assert_eq!(
            got, 6_000_000,
            "openh264 bitrate is bit/s (6000 kbps → 6_000_000)"
        );
    }

    // A retarget never touches the rate-control mode: CBR stays CBR, and writing bitrate
    // must not disturb a property outside the write set.
    #[test]
    fn write_bitrate_openh264_only_writes_bitrate() {
        init();
        let enc = match gst::ElementFactory::make("openh264enc")
            .property_from_str("rate-control", "bitrate")
            .build()
        {
            Ok(e) => e,
            Err(_) => return super::super::live_skip("this image has no openh264enc"),
        };
        write_encoder_bitrate(&enc, EncoderChoice::Openh264, 3000, 30);
        assert_eq!(enc.property::<u32>("bitrate"), 3_000_000);
    }

    // ---- encoder_abr_writable / write guards: missing property disarms ----

    // openh264enc HAS `bitrate` → the software writability gate passes.
    #[test]
    fn writable_openh264_true_when_bitrate_present() {
        init();
        let Ok(enc) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        assert!(
            encoder_abr_writable(&enc, EncoderChoice::Openh264),
            "openh264 has a writable `bitrate` → software ABR arms"
        );
    }

    // The VA gate requires `cpb-size`, which openh264enc lacks, so treating it as VA
    // disarms — AS-00: no CPB retune, no retarget.
    #[test]
    fn writable_va_gate_disarms_when_cpb_property_missing() {
        init();
        let Ok(enc) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        assert!(
            !encoder_abr_writable(&enc, EncoderChoice::Va),
            "no `cpb-size` on this element → VA writability gate disarms"
        );
    }

    // Likewise the NVENC gate requires `vbv-buffer-size`, absent on openh264 → disarm.
    #[test]
    fn writable_nvenc_gate_disarms_when_vbv_property_missing() {
        init();
        let Ok(enc) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        assert!(
            !encoder_abr_writable(&enc, EncoderChoice::Nvenc),
            "no `vbv-buffer-size` on this element → NVENC writability gate disarms"
        );
    }

    // Every write is writability-guarded, so writing VA/NVENC properties onto an element
    // that lacks them must be a silent no-op and never panic.
    #[test]
    fn write_bitrate_is_a_noop_for_missing_hardware_properties() {
        init();
        let Ok(enc) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        write_encoder_bitrate(&enc, EncoderChoice::Va, 5000, 60);
        write_encoder_bitrate(&enc, EncoderChoice::Nvenc, 5000, 60);
    }

    // ---- encoder_speed_bias_writable / write_encoder_speed_bias ----

    // openh264 has no live speed lever, so the rung is inert.
    #[test]
    fn speed_bias_writable_false_for_openh264() {
        init();
        let Ok(enc) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        assert!(!encoder_speed_bias_writable(&enc, EncoderChoice::Openh264));
        // And the VA/NVENC gates disarm too (openh264 lacks target-usage / preset).
        assert!(!encoder_speed_bias_writable(&enc, EncoderChoice::Va));
        assert!(!encoder_speed_bias_writable(&enc, EncoderChoice::Nvenc));
    }

    // write_encoder_speed_bias is a no-op for openh264 and panic-safe on missing props.
    #[test]
    fn write_speed_bias_is_panic_safe_on_missing_props() {
        init();
        let Ok(enc) = gst::ElementFactory::make("openh264enc").build() else {
            return super::super::live_skip("this image has no openh264enc");
        };
        write_encoder_speed_bias(&enc, EncoderChoice::Openh264, 2, 4); // inert
        write_encoder_speed_bias(&enc, EncoderChoice::Va, 2, 4); // target-usage absent → guarded
        write_encoder_speed_bias(&enc, EncoderChoice::Nvenc, 2, 4); // preset absent → guarded
    }

    /// Test-only element carrying only three of the four pacer properties (omitting `rtx-lead`)
    /// so we can prove `apply_webrtc_pacer` refuses partial application atomically.
    mod partial_pacer_elem {
        use std::sync::{LazyLock, Mutex};

        use glib::subclass::prelude::*;
        use gstreamer as gst;
        use gstreamer::prelude::*;
        use gstreamer::subclass::prelude::*;

        #[derive(Debug)]
        struct Props {
            pacing_factor: f64,
            max_carry_ticks: i32,
            max_queue_ms: u32,
        }

        impl Default for Props {
            fn default() -> Self {
                Self {
                    pacing_factor: 1.25,
                    max_carry_ticks: 1,
                    max_queue_ms: 30,
                }
            }
        }

        #[derive(Default)]
        pub struct PartialPacerImp {
            props: Mutex<Props>,
        }

        #[glib::object_subclass]
        impl ObjectSubclass for PartialPacerImp {
            const NAME: &'static str = "QuasarTestPartialPacerElem";
            type Type = PartialPacerElem;
            type ParentType = gst::Element;
        }

        impl ObjectImpl for PartialPacerImp {
            fn properties() -> &'static [glib::ParamSpec] {
                static PROPS: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
                    vec![
                        glib::ParamSpecDouble::builder("pacing-factor")
                            .minimum(0.5)
                            .maximum(10.0)
                            .default_value(1.25)
                            .build(),
                        glib::ParamSpecInt::builder("max-carry-ticks")
                            .minimum(-1)
                            .maximum(i32::MAX)
                            .default_value(1)
                            .build(),
                        glib::ParamSpecUInt::builder("max-queue-ms")
                            .minimum(0)
                            .maximum(10_000)
                            .default_value(30)
                            .build(),
                    ]
                });
                PROPS.as_ref()
            }

            fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
                let mut props = self.props.lock().unwrap();
                match pspec.name() {
                    "pacing-factor" => props.pacing_factor = value.get().unwrap(),
                    "max-carry-ticks" => props.max_carry_ticks = value.get().unwrap(),
                    "max-queue-ms" => props.max_queue_ms = value.get().unwrap(),
                    _ => unimplemented!(),
                }
            }

            fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
                let props = self.props.lock().unwrap();
                match pspec.name() {
                    "pacing-factor" => props.pacing_factor.to_value(),
                    "max-carry-ticks" => props.max_carry_ticks.to_value(),
                    "max-queue-ms" => props.max_queue_ms.to_value(),
                    _ => unimplemented!(),
                }
            }
        }

        impl GstObjectImpl for PartialPacerImp {}
        impl ElementImpl for PartialPacerImp {}

        glib::wrapper! {
            pub struct PartialPacerElem(ObjectSubclass<PartialPacerImp>) @extends gst::Element, gst::Object;
        }

        pub fn new_element() -> gst::Element {
            glib::Object::new::<PartialPacerElem>().upcast()
        }
    }

    #[test]
    fn apply_webrtc_pacer_skips_all_and_warns_with_session_id_when_any_property_is_missing() {
        init();
        let elem = partial_pacer_elem::new_element();
        let override_cfg = crate::session::settings::WebRtcPacer {
            pacing_factor: 1.5,
            max_carry_ticks: 4,
            max_queue_ms: 10,
            rtx_lead: false,
            covers_fec: true,
        };
        let lines = crate::test_log::logged(|| {
            assert!(
                !apply_webrtc_pacer(&elem, override_cfg, "sess-partial-pacer"),
                "partial element must refuse override"
            );
        });
        assert_eq!(
            elem.property::<f64>("pacing-factor"),
            1.25,
            "pacing-factor must remain untouched when another pacer property is missing"
        );
        assert_eq!(
            elem.property::<i32>("max-carry-ticks"),
            1,
            "max-carry-ticks must remain untouched when another pacer property is missing"
        );
        assert_eq!(
            elem.property::<u32>("max-queue-ms"),
            30,
            "max-queue-ms must remain untouched when another pacer property is missing"
        );
        assert!(
            lines.iter().any(|l| {
                l.contains("abr-webrtc-pacer-unsupported") && l.contains("sess-partial-pacer")
            }),
            "expected warn with token and session_id, got {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|l| l.contains("applying QUASAR_WEBRTC_PACER override")),
            "must not log override as applied when properties are missing: {lines:?}"
        );

        let default_lines = crate::test_log::logged(|| {
            assert!(!apply_webrtc_pacer(
                &elem,
                crate::session::settings::WebRtcPacer::default(),
                "sess-default-pacer"
            ));
        });
        assert!(
            default_lines.is_empty(),
            "default pacer with no override must stay quiet on an older image: {default_lines:?}"
        );
    }

    #[test]
    fn the_pacing_factor_grows_by_the_fec_share_and_only_by_it() {
        let parse = |raw| crate::session::settings::parse_webrtc_pacer(Some(raw));
        // No FEC on the wire: the configured factor to the bit, whatever it is.
        for raw in [
            "default",
            "upstream",
            "pacing-factor=1.1",
            "pacing-factor=10",
        ] {
            let pacer = parse(raw);
            for (pt, percentage) in [(98, 0), (FEC_PT_NONE, 0), (FEC_PT_NONE, 100)] {
                assert_eq!(
                    pacing_factor_with_fec(pacer, pt, percentage),
                    pacer.pacing_factor
                );
            }
        }
        for (raw, percentage, want) in [
            ("default", 20, 1.5),
            ("default", 100, 2.5),
            ("pacing-factor=1.5", 20, 1.8),
            // It reproduces the unpatched pacer, which paces media and FEC at 1.0x.
            ("upstream", 20, 1.0),
            // Over the property's range, setting it panics.
            ("pacing-factor=9", 20, MAX_PACING_FACTOR),
        ] {
            let got = pacing_factor_with_fec(parse(raw), 98, percentage);
            assert!((got - want).abs() < 1e-9, "{raw} at {percentage}%: {got}");
        }
    }

    // ---- #1805: NVENC soft retarget (vbv-buffer-size band) ----

    /// Minimal `gst::Element` stand-in exposing writable+readable `bitrate`, `vbv-buffer-size`
    /// and `cpb-size` (u32, matching GStreamer 1.28.8 nvcodec/va) and logging every property
    /// write so tests assert exact property-write counts without a GPU.
    mod prop_recorder {
        use std::sync::{LazyLock, Mutex};

        use gstreamer as gst;
        use gstreamer::prelude::*;
        use gstreamer::subclass::prelude::*;

        #[derive(Default)]
        pub(super) struct Inner {
            bitrate: Mutex<u32>,
            vbv: Mutex<u32>,
            cpb: Mutex<u32>,
            writes: Mutex<Vec<(&'static str, u32)>>,
        }

        #[glib::object_subclass]
        impl ObjectSubclass for Inner {
            const NAME: &'static str = "QuasarTestPropRecorderEncoder";
            type Type = Recorder;
            type ParentType = gst::Element;
        }

        glib::wrapper! {
            pub(super) struct Recorder(ObjectSubclass<Inner>)
                @extends gst::Element, gst::Object;
        }

        impl ObjectImpl for Inner {
            fn properties() -> &'static [glib::ParamSpec] {
                static PROPS: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
                    vec![
                        glib::ParamSpecUInt::builder("bitrate").build(),
                        glib::ParamSpecUInt::builder("vbv-buffer-size").build(),
                        glib::ParamSpecUInt::builder("cpb-size").build(),
                    ]
                });
                PROPS.as_ref()
            }

            fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
                let v: u32 = value.get().unwrap();
                match pspec.name() {
                    "bitrate" => {
                        *self.bitrate.lock().unwrap() = v;
                        self.writes.lock().unwrap().push(("bitrate", v));
                    }
                    "vbv-buffer-size" => {
                        *self.vbv.lock().unwrap() = v;
                        self.writes.lock().unwrap().push(("vbv-buffer-size", v));
                    }
                    "cpb-size" => {
                        *self.cpb.lock().unwrap() = v;
                        self.writes.lock().unwrap().push(("cpb-size", v));
                    }
                    other => unreachable!("unexpected property {other}"),
                }
            }

            fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
                match pspec.name() {
                    "bitrate" => (*self.bitrate.lock().unwrap()).to_value(),
                    "vbv-buffer-size" => (*self.vbv.lock().unwrap()).to_value(),
                    "cpb-size" => (*self.cpb.lock().unwrap()).to_value(),
                    other => unreachable!("unexpected property {other}"),
                }
            }
        }

        impl GstObjectImpl for Inner {}
        impl ElementImpl for Inner {}

        impl Recorder {
            pub(super) fn new(launch_kbps: u32, launch_vbv: u32) -> Self {
                let obj: Self = glib::Object::new();
                obj.set_property("bitrate", launch_kbps);
                obj.set_property("vbv-buffer-size", launch_vbv);
                obj.set_property("cpb-size", launch_vbv);
                obj.clear_writes();
                obj
            }

            pub(super) fn clear_writes(&self) {
                self.imp().writes.lock().unwrap().clear();
            }

            pub(super) fn writes(&self) -> Vec<(&'static str, u32)> {
                self.imp().writes.lock().unwrap().clone()
            }

            pub(super) fn writes_for(&self, name: &str) -> Vec<u32> {
                self.writes()
                    .into_iter()
                    .filter_map(|(k, v)| (k == name).then_some(v))
                    .collect()
            }
        }
    }

    // #1805: the band's edges are exact. Both are inclusive; one past either edge re-centres to 2 x cpb.
    #[test]
    fn nvenc_vbv_band_edges_are_exact() {
        assert_eq!(nvenc_vbv_for_retarget(166, 166), None);
        assert_eq!(nvenc_vbv_for_retarget(498, 166), None);
        assert_eq!(nvenc_vbv_for_retarget(165, 166), Some(332));
        assert_eq!(nvenc_vbv_for_retarget(499, 166), Some(332));
    }

    // #1810: NVENC's two-frame buffer is what the encoder starts with and what every retarget
    // writes; at one frame it undershoots its target.
    #[test]
    fn nvenc_two_frame_vbv_survives_retargets() {
        init();
        assert_eq!(nvenc_vbv_kbits(8_000, 60), 266);
        let rec = prop_recorder::Recorder::new(8_000, nvenc_vbv_kbits(8_000, 60));
        let enc: gst::Element = rec.clone().upcast();
        for kbps in [7_000, 8_000] {
            write_encoder_bitrate_with(&enc, EncoderChoice::Nvenc, kbps, 60, false);
        }
        assert_eq!(rec.writes_for("vbv-buffer-size"), vec![232, 266]);
    }

    // #1805: with `QUASAR_NVENC_SOFT_RETARGET` on, NVENC ABR retargets within `[cpb, 3 * cpb]`
    // write `bitrate` only and never touch `vbv-buffer-size` (so nvcodec takes
    // `RECONFIGURE_BITRATE` instead of `RECONFIGURE_FULL` + IDR).
    #[test]
    fn nvenc_soft_retarget_skips_vbv_within_factor_band() {
        init();
        // Launch 20 Mbit/s @ 60 fps → launch 2-frame VBV = 666 kbit.
        let rec = prop_recorder::Recorder::new(20_000, nvenc_vbv_kbits(20_000, 60));
        let enc: gst::Element = rec.clone().upcast();
        assert!(encoder_abr_writable(&enc, EncoderChoice::Nvenc));

        // Moves down to two thirds of launch and back up stay inside `[cpb, 3 * cpb]`.
        for kbps in [18_000, 15_000, 13_500, 14_000, 20_000] {
            write_encoder_bitrate_with(&enc, EncoderChoice::Nvenc, kbps, 60, true);
        }

        assert_eq!(
            rec.writes_for("bitrate"),
            vec![18_000, 15_000, 13_500, 14_000, 20_000],
            "every retarget still writes bitrate"
        );
        assert!(
            rec.writes_for("vbv-buffer-size").is_empty(),
            "soft NVENC retargets inside the band must not write vbv-buffer-size, got {:?}",
            rec.writes_for("vbv-buffer-size")
        );
        assert_eq!(enc.property::<u32>("vbv-buffer-size"), 666);
    }

    // #1805: a step out of the band writes `vbv-buffer-size` ONCE (re-centered to
    // `2 * cpb`), stays silent across subsequent wobbles in the new band, and raises VBV
    // once on ramp-up before `vbv < cpb` so the encoder is never VBV-starved.
    #[test]
    fn nvenc_soft_retarget_writes_vbv_once_beyond_factor_and_recovers_without_starvation() {
        init();
        let rec = prop_recorder::Recorder::new(20_000, nvenc_vbv_kbits(20_000, 60));
        let enc: gst::Element = rec.clone().upcast();

        // 20 → 5 Mbit/s (4x drop, cpb = 83, 666 > 3 * 83): writes VBV once to 166 (2 * 83).
        write_encoder_bitrate_with(&enc, EncoderChoice::Nvenc, 5_000, 60, true);
        assert_eq!(rec.writes_for("vbv-buffer-size"), vec![166]);

        // Repeating 5 Mbit/s and wobbling within [3.4, 9.9] Mbit/s writes VBV zero more times.
        for kbps in [5_000, 4_000, 6_500, 5_000, 6_250] {
            write_encoder_bitrate_with(&enc, EncoderChoice::Nvenc, kbps, 60, true);
        }
        assert_eq!(
            rec.writes_for("vbv-buffer-size"),
            vec![166],
            "wobbles inside the re-centered band must not write vbv-buffer-size again"
        );

        // Ramp-up to 12 Mbit/s (cpb = 200 > 166): raises VBV once to 400 so VBV >= 1 frame.
        write_encoder_bitrate_with(&enc, EncoderChoice::Nvenc, 12_000, 60, true);
        assert_eq!(rec.writes_for("vbv-buffer-size"), vec![166, 400]);

        // Next step to 15 Mbit/s (cpb = 250 <= 400) stays soft.
        write_encoder_bitrate_with(&enc, EncoderChoice::Nvenc, 15_000, 60, true);
        assert_eq!(rec.writes_for("vbv-buffer-size"), vec![166, 400]);
    }

    // #1805: with `QUASAR_NVENC_SOFT_RETARGET` off (the default), NVENC
    // writes both `bitrate` and the 2-frame `vbv-buffer-size` on every retarget.
    #[test]
    fn nvenc_soft_retarget_off_writes_vbv_on_every_retarget() {
        init();
        let rec = prop_recorder::Recorder::new(20_000, nvenc_vbv_kbits(20_000, 60));
        let enc: gst::Element = rec.clone().upcast();

        write_encoder_bitrate_with(&enc, EncoderChoice::Nvenc, 18_000, 60, false);
        write_encoder_bitrate_with(&enc, EncoderChoice::Nvenc, 15_000, 60, false);

        assert_eq!(rec.writes_for("bitrate"), vec![18_000, 15_000]);
        assert_eq!(
            rec.writes_for("vbv-buffer-size"),
            vec![nvenc_vbv_kbits(18_000, 60), nvenc_vbv_kbits(15_000, 60)],
            "default (knob off) writes the 2-frame VBV on every retarget"
        );
    }

    // #1809: the exact writes, in order, a retarget makes on the encoders that issue leaves alone.
    #[test]
    fn vulkan_and_default_nvenc_retarget_writes_are_exact() {
        init();
        let writes = |choice| {
            let rec = prop_recorder::Recorder::new(20_000, cpb_size_kbits(20_000, 60));
            let enc: gst::Element = rec.clone().upcast();
            write_encoder_bitrate_with(&enc, choice, 18_000, 60, false);
            write_encoder_bitrate_with(&enc, choice, 15_000, 60, false);
            rec.writes()
        };
        assert_eq!(
            writes(EncoderChoice::Vulkan),
            vec![("bitrate", 18_000), ("bitrate", 15_000)]
        );
        assert_eq!(
            writes(EncoderChoice::Nvenc),
            vec![
                ("bitrate", 18_000),
                ("vbv-buffer-size", 600),
                ("bitrate", 15_000),
                ("vbv-buffer-size", 500),
            ]
        );
    }

    // #1805: VA is untouched by the NVENC soft-retarget knob (cpb-size is still written).
    #[test]
    fn va_retarget_still_writes_cpb_size_regardless_of_nvenc_knob() {
        init();
        let rec = prop_recorder::Recorder::new(20_000, cpb_size_kbits(20_000, 60));
        let enc: gst::Element = rec.clone().upcast();

        write_encoder_bitrate_with(&enc, EncoderChoice::Va, 18_000, 60, true);
        write_encoder_bitrate_with(&enc, EncoderChoice::Va, 15_000, 60, false);

        assert_eq!(rec.writes_for("bitrate"), vec![18_000, 15_000]);
        assert_eq!(
            rec.writes_for("cpb-size"),
            vec![cpb_size_kbits(18_000, 60), cpb_size_kbits(15_000, 60)]
        );
    }
}

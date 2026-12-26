//! Thin Criterion benchmark wrappers over internal WebTransport hot paths.
//!
//! Hidden from crate docs (`#[doc(hidden)]`); exists solely so `benches/webtransport_hot.rs`
//! exercises the real production `SendLog`, `Estimator`, `media::packetize`,
//! `pyrowave::pack_datagrams`, and `Retransmit` implementations without widening the public API.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;

use super::congestion::{Estimator, Feedback, QuicPath, SendLog};
use super::media::{self, Unit, VideoConfig, MAX_DATAGRAM};
use super::retransmit::{Retransmit, WINDOW};

/// Stateful steady-state harness for `congestion::Estimator::on_feedback`.
pub struct CongestionHarness {
    start: Instant,
    now: Instant,
    log: SendLog,
    est: Estimator,
    pkt_seq: u32,
    datagrams_per_report: usize,
    datagram_buf: Vec<u8>,
}

impl CongestionHarness {
    /// Build a harness warmed up over 600 ms (12 × 50 ms feedback intervals) at `bitrate_kbps`.
    pub fn new(bitrate_kbps: u32) -> Self {
        let start = Instant::now();
        let mut h = Self {
            start,
            now: start,
            log: SendLog::new(start),
            est: Estimator::new(bitrate_kbps as f64 * 1.5, start),
            pkt_seq: 0,
            // 50 ms at bitrate_kbps with 1148-byte datagrams (1123 B payload + 25 B header).
            datagrams_per_report: ((bitrate_kbps as f64 * 1000.0 / 8.0) * 0.050 / 1148.0)
                .round()
                .max(10.0) as usize,
            datagram_buf: vec![0u8; MAX_DATAGRAM],
        };
        for _ in 0..12 {
            let _ = h.step_report();
        }
        h
    }

    /// Record one 50 ms burst of datagrams into `SendLog` and process its feedback report.
    pub fn step_report(&mut self) -> Option<f64> {
        let n = self.datagrams_per_report;
        let first_seq = self.pkt_seq;
        let step_us = (50_000u64 / n as u64).max(1);
        let base_t = self.now;
        for i in 0..n {
            let seq = self.pkt_seq;
            self.datagram_buf[0] = 0x01;
            self.datagram_buf[1..5].copy_from_slice(&seq.to_le_bytes());
            let at = base_t + Duration::from_micros(i as u64 * step_us);
            self.log
                .record_handed(&self.datagram_buf, at, at, false, i == 0);
            self.pkt_seq = self.pkt_seq.wrapping_add(1);
        }
        self.now = base_t + Duration::from_millis(50);
        let ref_us = base_t.duration_since(self.start).as_micros() as u64 + 10_000;
        let arrivals: Vec<u16> = (0..n)
            .map(|i| ((i as u64 * step_us) / 50).min(0xFFFE) as u16)
            .collect();
        let fb = Feedback {
            first_pkt_seq: first_seq,
            ref_us,
            arrivals,
        };
        let path = QuicPath {
            rtt: Duration::from_millis(20),
            cwnd_bytes: 512 * 1024,
            congestion_events: 0,
            queued_bytes: 0,
        };
        self.est.on_feedback(&fb, &mut self.log, self.now, path)
    }
}

/// Build a valid AV1 temporal unit (Temporal Delimiter + Sequence Header + Frame OBU)
/// of approximately `payload_bytes` bytes for packetization benchmarks.
pub fn build_av1_frame(payload_bytes: usize) -> Vec<u8> {
    fn push_obu(out: &mut Vec<u8>, obu_type: u8, payload: &[u8]) {
        // header: obu_type (bits 6..3), has_size_field = 1 (bit 1)
        out.push((obu_type << 3) | 0x02);
        // leb128 length
        let mut n = payload.len();
        loop {
            let mut b = (n & 0x7f) as u8;
            n >>= 7;
            if n != 0 {
                b |= 0x80;
            }
            out.push(b);
            if n == 0 {
                break;
            }
        }
        out.extend_from_slice(payload);
    }
    let mut out = Vec::with_capacity(payload_bytes + 64);
    push_obu(&mut out, 2, &[]); // Temporal Delimiter (stripped by av1_unit)
    push_obu(&mut out, 1, &[0x08, 0x00, 0x00, 0x00]); // Sequence Header
    let body: Vec<u8> = (0..payload_bytes).map(|i| (i & 0xff) as u8).collect();
    push_obu(&mut out, 6, &body); // Frame OBU
    out
}

/// Build a valid PyroWave bitstream (SOF + ordered wavelet blocks) for `width`×`height`.
pub fn build_pyrowave_frame(
    width: u32,
    height: u32,
    blocks: usize,
    words_per_block: u32,
) -> Vec<u8> {
    let total_blocks = super::pyrowave::block_count(width, height);
    let count = (blocks as u32).min(total_blocks);
    let mut f = Vec::with_capacity(8 + count as usize * words_per_block as usize * 4);
    // SOF header (bit 31 = 1)
    let w0 = (1u32 << 31) | ((width - 1) & 0x3fff) | (((height - 1) & 0x3fff) << 14);
    f.extend_from_slice(&w0.to_le_bytes());
    f.extend_from_slice(&0u32.to_le_bytes());
    let stride = (total_blocks / count.max(1)).max(1);
    for k in 0..count {
        let idx = k * stride;
        let hdr0 = (words_per_block << 16) | 1;
        f.extend_from_slice(&hdr0.to_le_bytes());
        f.extend_from_slice(&(idx << 8).to_le_bytes());
        for w in 0..(words_per_block - 2) * 4 {
            f.push((w ^ idx) as u8);
        }
    }
    f
}

fn h264_cfg() -> VideoConfig {
    VideoConfig {
        config_id: 1,
        codec: "h264",
        description: Vec::new(),
        width: 1920,
        height: 1080,
        fps: 60,
        full_range: false,
    }
}

fn pyrowave_cfg(width: i32, height: i32) -> VideoConfig {
    VideoConfig {
        config_id: 2,
        codec: "pyrowave",
        description: Vec::new(),
        width,
        height,
        fps: 60,
        full_range: false,
    }
}

fn make_unit(data: Bytes, pyrowave: bool) -> Unit {
    Unit {
        data,
        keyframe: true,
        config_id: 1,
        frame_seq: 42,
        ts_90khz: 90_000,
        capture_us: 1_000_000,
        discardable: false,
        pyrowave,
        recovery: false,
        anchor: None,
        from: None,
    }
}

/// Benchmark H.264 access-unit packetization into 1148-byte WebTransport datagrams.
pub fn packetize_h264(frame: &[u8], pkt_seq: &mut u32) -> usize {
    let cfg = h264_cfg();
    let unit = make_unit(Bytes::copy_from_slice(frame), false);
    let dgrams = media::packetize(&unit, &cfg, MAX_DATAGRAM, pkt_seq).expect("packetize h264");
    dgrams.iter().map(Bytes::len).sum()
}

/// Benchmark AV1 wire-unit OBU strip + `Bytes` conversion + packetization.
pub fn packetize_av1_raw(obu_stream: &[u8], pkt_seq: &mut u32) -> usize {
    let cfg = VideoConfig {
        codec: "av1",
        ..h264_cfg()
    };
    let (data, _key) = media::wire_unit("av1", obu_stream, true).expect("wire_unit av1");
    let unit = make_unit(media::unit_bytes(data), false);
    let dgrams = media::packetize(&unit, &cfg, MAX_DATAGRAM, pkt_seq).expect("packetize av1");
    dgrams.iter().map(Bytes::len).sum()
}

/// Benchmark PyroWave bitstream packing + datagram assembly.
pub fn packetize_pyrowave(frame: &[u8], width: i32, height: i32, pkt_seq: &mut u32) -> usize {
    let cfg = pyrowave_cfg(width, height);
    let unit = make_unit(Bytes::copy_from_slice(frame), true);
    let dgrams = media::packetize(&unit, &cfg, MAX_DATAGRAM, pkt_seq).expect("packetize pyrowave");
    dgrams.iter().map(Bytes::len).sum()
}

/// Stateful harness wrapping `Retransmit` for packetize + keep + probe retention benchmarks.
#[derive(Default)]
pub struct RetransmitHarness {
    inner: Retransmit,
}

impl RetransmitHarness {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn packetize_and_keep(
        &mut self,
        frame: &[u8],
        frame_seq: u16,
        pkt_seq: &mut u32,
        now: Instant,
    ) -> usize {
        let cfg = h264_cfg();
        let unit = make_unit(Bytes::copy_from_slice(frame), false);
        let dgrams = media::packetize(&unit, &cfg, MAX_DATAGRAM, pkt_seq).expect("packetize");
        let shared: Arc<[Bytes]> = Arc::from(dgrams.as_slice());
        self.inner
            .keep_shared(frame_seq, Arc::clone(&shared), now, WINDOW);
        let probe_frame = shared;
        probe_frame.len()
    }
}

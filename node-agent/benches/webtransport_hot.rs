//! Group B Criterion micro-benchmarks for WebTransport hot paths:
//! - Area #3: `congestion::Estimator::on_feedback` at 20 Mbps and 100 Mbps
//! - Area #4: `media::packetize` for H.264 (100 Mbps), AV1 (100 Mbps), PyroWave (120 KB),
//!   and `Retransmit::keep` + `probe_frame` retention.

use std::hint::black_box;
use std::time::{Duration, Instant};

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use quasar_node_agent::webtransport::bench_api::{
    build_av1_frame, build_pyrowave_frame, packetize_av1_raw, packetize_h264, packetize_pyrowave,
    CongestionHarness, RetransmitHarness,
};

fn bench_congestion_feedback(c: &mut Criterion) {
    let mut group = c.benchmark_group("wt_congestion_feedback");

    let mut h20 = CongestionHarness::new(20_000);
    group.bench_function("on_feedback_20mbps_50ms", |b| {
        b.iter(|| black_box(h20.step_report()));
    });

    let mut h100 = CongestionHarness::new(100_000);
    group.bench_function("on_feedback_100mbps_50ms", |b| {
        b.iter(|| black_box(h100.step_report()));
    });

    group.finish();
}

fn bench_packetize(c: &mut Criterion) {
    let mut group = c.benchmark_group("wt_packetize");

    // 100 Mbps @ 60 fps ≈ 208 KB per frame (~185 datagrams).
    let h264_frame: Vec<u8> = (0..208_000).map(|i| (i & 0xff) as u8).collect();
    group.throughput(Throughput::Bytes(h264_frame.len() as u64));
    let mut seq = 0u32;
    group.bench_function("h264_208kb", |b| {
        b.iter(|| black_box(packetize_h264(black_box(&h264_frame), &mut seq)));
    });

    let av1_frame = build_av1_frame(208_000);
    group.throughput(Throughput::Bytes(av1_frame.len() as u64));
    let mut av1_seq = 0u32;
    group.bench_function("av1_208kb", |b| {
        b.iter(|| black_box(packetize_av1_raw(black_box(&av1_frame), &mut av1_seq)));
    });

    // ~120 KB PyroWave frame at 1920x1080 (500 wavelet blocks × 60 words = 120 KB).
    let pw_frame = build_pyrowave_frame(1920, 1080, 500, 60);
    group.throughput(Throughput::Bytes(pw_frame.len() as u64));
    let mut pw_seq = 0u32;
    group.bench_function("pyrowave_120kb", |b| {
        b.iter(|| {
            black_box(packetize_pyrowave(
                black_box(&pw_frame),
                1920,
                1080,
                &mut pw_seq,
            ))
        });
    });

    let mut rt = RetransmitHarness::new();
    let mut rt_seq = 0u32;
    let mut fseq = 0u16;
    let mut now = Instant::now();
    group.throughput(Throughput::Bytes(h264_frame.len() as u64));
    group.bench_function("h264_208kb_keep_and_probe", |b| {
        b.iter(|| {
            now += Duration::from_millis(16);
            fseq = fseq.wrapping_add(1);
            black_box(rt.packetize_and_keep(black_box(&h264_frame), fseq, &mut rt_seq, now))
        });
    });

    group.finish();
}

criterion_group!(benches, bench_congestion_feedback, bench_packetize);
criterion_main!(benches);

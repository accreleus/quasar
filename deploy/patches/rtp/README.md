# gst-plugins-rs `rtp` patches

Applied by `deploy/Dockerfile.vulkan` to the `gst-plugins-rs` checkout (`GST_PLUGINS_RS_REF`)
before `cargo cinstall` builds `libgstrsrtp.so`. Every patch here is a toolchain input
(`deploy/toolchain-hash.sh`).

| Patch | Why |
|---|---|
| `rtpgccbwe-pacer-headroom.patch` | Addresses #1715: pace `rtpgccbwe`'s leaky bucket at a target of `1.25 * estimated_bitrate` (keeping BWE's `estimated_bitrate` and `max_bitrate` unchanged) and cap `State::budget_offset` at one pacing tick (`BURST_TIME = 5 ms`) so a 60 fps frame with ~10 % CBR+RTP overhead clears within one frame interval, while surplus credit cannot pile up and bypass pacing. Addresses #1755: retransmissions (`GST_RTP_BUFFER_FLAG_RETRANSMISSION`, set by `rtprtxsend`, which sits in front of this element) go ahead of queued media, so a NACK round trip waits at most one tick, not behind a frame tail or a standing queue. At 120 fps one tick of carry-over can send a whole frame at once (the interval is under two ticks); the frame still drains within its interval. |

Re-apply (re-diff) every patch here on each `GST_PLUGINS_RS_REF` bump. The guard is the live test
`pacer_drains_within_frame_interval_and_keeps_pacing_active`
(`node-agent/src/session/pipeline/takeover_tests/pacer_queue.rs`); it fails against the unpatched element.

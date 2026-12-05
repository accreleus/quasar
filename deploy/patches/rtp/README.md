# gst-plugins-rs `rtp` patches

Applied by `deploy/Dockerfile.vulkan` to the `gst-plugins-rs` checkout (`GST_PLUGINS_RS_REF`)
before `cargo cinstall` builds `libgstrsrtp.so`. Every patch here is a toolchain input
(`deploy/toolchain-hash.sh`).

| Patch | Why |
|---|---|
| `rtpgccbwe-pacer-headroom.patch` | Addresses #1715: pace `rtpgccbwe`'s leaky bucket at a target of `1.25 * estimated_bitrate` (keeping BWE's `estimated_bitrate` and `max_bitrate` unchanged) and cap `State::budget_offset` at one pacing tick (`BURST_TIME = 5 ms`) so a 60 fps frame with ~10 % CBR+RTP overhead clears within one frame interval, while surplus credit cannot pile up and bypass pacing. Measured on the lab at 1080p60 only; at 120 fps one tick of carry-over can send a whole frame at once. |

Re-apply (re-diff) every patch here on each `GST_PLUGINS_RS_REF` bump. The guard is the live test
`pacer_drains_within_frame_interval_and_keeps_pacing_active`
(`node-agent/src/session/pipeline/takeover_tests/pacer_queue.rs`); it fails against the unpatched element.

# gst-plugins-rs `rtp` patches

Applied by `deploy/Dockerfile.vulkan` to the `gst-plugins-rs` checkout (`GST_PLUGINS_RS_REF`)
before `cargo cinstall` builds `libgstrsrtp.so`. Every patch here is a toolchain input
(`deploy/toolchain-hash.sh`).

| Patch | Why |
|---|---|
| `rtpgccbwe-pacer-headroom.patch` | Addresses #1715: pace `rtpgccbwe`'s leaky bucket at a target of `1.25 * estimated_bitrate` (keeping BWE's `estimated_bitrate` and `max_bitrate` unchanged) and cap `State::budget_offset` at one pacing tick (`BURST_TIME = 5 ms`) so a 60 fps frame with ~10 % CBR+RTP overhead clears within one frame interval, while surplus credit cannot pile up and bypass pacing. Addresses #1755: retransmissions (`GST_RTP_BUFFER_FLAG_RETRANSMISSION`, set by `rtprtxsend`, which sits in front of this element) wait in their own queue and leave ahead of media, in arrival order, while an allowance lasts: half the pacing rate, at most half a tick ahead, carried across ticks and charged only while media waits. A NACK round's repairs leave at the next tick instead of behind a frame tail or a standing queue, and under contention media keeps about half the budget at any rate. ULPFEC/RED packets are made upstream of the aux sender, so they are paced too, carry no flag and stay in media order; their share eats into the 1.25x headroom (#1756). At 120 fps one tick of carry-over can send a whole frame at once (the interval is under two ticks); the frame still drains within its interval. |

Re-apply (re-diff) every patch here on each `GST_PLUGINS_RS_REF` bump. The guard is the live test
`pacer_drains_within_frame_interval_and_keeps_pacing_active`
(`node-agent/src/session/pipeline/takeover_tests/pacer_queue.rs`); it fails against the unpatched element.

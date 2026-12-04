# gst-plugins-rs `rtp` patches

Applied by `deploy/Dockerfile.vulkan` to the `gst-plugins-rs` checkout (`GST_PLUGINS_RS_REF`)
before `cargo cinstall` builds `libgstrsrtp.so`. Every patch here is a toolchain input
(`deploy/toolchain-hash.sh`).

| Patch | Why |
|---|---|
| `rtpgccbwe-pacer-headroom.patch` | Addresses #1715: drain `rtpgccbwe`'s leaky-bucket pacer at `1.25 * estimated_bitrate` (keeping BWE's `estimated_bitrate` and `max_bitrate` unchanged) and cap `State::budget_offset` at one pacing tick (`BURST_TIME = 5 ms`) so CBR+RTP overhead clears within one frame at every bitrate while surplus credit cannot hoard and bypass pacing or stall NACK retransmissions. |

Re-apply (re-diff) every patch here on each `GST_PLUGINS_RS_REF` bump.

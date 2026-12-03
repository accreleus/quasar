# gst-plugins-rs `rtp` patches

Applied by `deploy/Dockerfile.vulkan` to the `gst-plugins-rs` checkout (`GST_PLUGINS_RS_REF`)
before `cargo cinstall` builds `libgstrsrtp.so`. Every patch here is a toolchain input
(`deploy/toolchain-hash.sh`).

| Patch | Why |
|---|---|
| `rtpgccbwe-cap-budget-offset.patch` | Addresses #1715: clamp `State::budget_offset` to `<= 0` in `rtpgccbwe` so unused pacing budget does not accumulate unboundedly across idle/headroom ticks, turning the pacer off and delaying pacing under congestion. |

Re-apply (re-diff) every patch here on each `GST_PLUGINS_RS_REF` bump.

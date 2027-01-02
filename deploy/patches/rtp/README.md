# gst-plugins-rs `rtp` patches

Applied by `deploy/Dockerfile.vulkan` to the `gst-plugins-rs` checkout (`GST_PLUGINS_RS_REF`)
before `cargo cinstall` builds `libgstrsrtp.so`. Every patch here is a toolchain input
(`deploy/toolchain-hash.sh`).

| Patch | Why |
|---|---|
| `rtpgccbwe-pacer-headroom.patch` | Addresses #1715: pace `rtpgccbwe`'s leaky bucket at `pacing-factor * estimated_bitrate` (default `1.25`, keeping BWE's `estimated_bitrate` and `max_bitrate` unchanged) and cap `State::budget_offset` at `max-carry-ticks` pacing ticks (default `1`, `BURST_TIME = 5 ms`) so a 60 fps frame with ~10 % CBR+RTP overhead clears within one frame interval, while surplus credit cannot pile up and bypass pacing. Addresses #1755 (putting RTX ahead of media was neutral against 0.6.7 under 2 % loss; the lab then measured `max-queue-ms=10` at 1.50 freezes per run vs 2.50 with 0.6.7's 30, so 0.6.8's agent default is 10): exposes four element properties with element defaults unchanged — `pacing-factor` (`1.25`), `max-carry-ticks` (`1`; `-1` = unbounded upstream carry), `max-queue-ms` (`30`, the `maximum_remaining_bits` leak line), and `rtx-lead` (`true`, startup-only / `mutable_ready`, separate FIFO for `GST_RTP_BUFFER_FLAG_RETRANSMISSION` buffers ahead of media at half the pacing rate, up to half a tick ahead, charged only while media waits); the agent's default sets `max-queue-ms` to `10`. Configured via `QUASAR_WEBRTC_PACER` (unset = agent defaults `1.25 / 1 / 10 / true`; `max-queue-ms=30` restores 0.6.7; `upstream` = `1.0 / -1 / 30 / false`, reproducing 0.6.6; `k=v,...` for lab arms). ULPFEC/RED packets are made upstream of the aux sender, so they are paced too, carry no flag and stay in media order; while they flow the agent multiplies `pacing-factor` by (1 + FEC percentage / 100), so media keeps its 1.25x (#1756). A factor the operator set is multiplied too: 1.5 becomes 1.8 at 20 %, so one set to make room for FEC should go back to the default. The `upstream` preset is not multiplied. At 120 fps one tick of carry-over can send a whole frame at once (the interval is under two ticks); the frame still drains within its interval. |

Re-apply (re-diff) every patch here on each `GST_PLUGINS_RS_REF` bump. The guards are the live tests
`pacer_drains_within_frame_interval_and_keeps_pacing_active`,
`upstream_preset_reproduces_unpatched_element`, and
`estimate_cut_under_loss_compares_pacer_presets`
(`node-agent/src/session/pipeline/takeover_tests/pacer_queue.rs`); they fail against the unpatched element or missing properties.

---
title: "A GStreamer webrtcbin peer with default settings sends no RTCP receiver reports for the host's video"
author: Claude
date: 2026-12-14
cost: { minutes: 30, tokens: 329899 }
id: l-6d198db8
scope: repo
status: active
src: agent
touches:
  - node-agent/src/session/pipeline/takeover_tests.rs
  - node-agent/src/session/pipeline/webrtc.rs
---

## Watch out
In the node-agent live WebRTC test harness, a GStreamer webrtcbin answerer with default rtpsession settings sent no report block for the host's video SSRC in 60 s. The host's rtpsession showed have-rb=false on every source, so get-stats has no remote-inbound-rtp for video. Reports appear only when the peer sets its rtpsession `bandwidth`: at 2 Mbit/s, about one every 3–5 s. Setting `rtcp-min-interval` alone does nothing, because webrtcbin runs (S)AVPF and rtpsession ignores the minimum interval there. Photon's native client uses webrtcbin and sets neither. Any host logic that needs receiver reports as proof of delivery (the #1781 idle-deadline "routed" rule) must be proven against an untuned peer, not only a tuned one. The harness source runs at about 80 kbit/s, so behaviour at production bitrate was not established.

## Tried and ruled out
Trusting a live test that tunes the peer's rtpsession (bandwidth 2 Mbit/s plus rtcp-min-interval 0.5 s). It passes, but it hides the default case.

In the code: node-agent/src/session/pipeline/takeover_tests.rs `live_video_stats_reads_advancing_rr_and_selected_pair` (tunes the peer); node-agent/src/session/pipeline/webrtc.rs `read_video_stats`; GStreamer rtpstats.c rtp_stats_calculate_rtcp_interval (AVPF minimum time 0). Found at the #1781 r4 gate, branch fix/1781-068b @ 66e1ec0e1.

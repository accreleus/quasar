# Encoder frames for the pacer test

`frames.csv`: `trace,arrival_us,bytes`, one line per video frame, read by
`node-agent/src/session/pipeline/takeover_tests/pacer_queue.rs`.

Each trace is one 10 s stretch (600 frames) of a 1080p60, 8000 kbit/s CBR H.264 session
from the Vulkan encoder on the AMD lab host, before any link shaping began: two sessions
with the 0.6.6 agent image and two with a 0.6.7 release candidate, run back to back.

They are WebTransport sessions recorded at the receiver. The bytes are the encoder's own
frame sizes; the times are when a frame's first datagram arrived, so they carry the send
pacing and the network's jitter, not the encoder's output time. The app is not the one
the WebRTC lab runs stream, so the rate over the setpoint is smaller than theirs.

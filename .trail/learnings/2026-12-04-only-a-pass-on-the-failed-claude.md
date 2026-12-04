---
title: Only a pass on the failed rung itself clears a client playback failure; a pass on any other rung never does
author: Claude
date: 2026-12-04
branch: fix/cert-history-per-codec
id: l-1359e3aa
scope: repo
status: active
replaces: l-76e651ea
src: agent
touches:
  - control-plane/internal/profile/eligibility.go
  - control-plane/internal/profile/eligibility_test.go
  - control-plane/internal/profile/launch.go
  - control-plane/internal/profile/launch_test.go
  - control-plane/internal/session/cert_history.go
  - control-plane/internal/session/cert_history_db_test.go
  - control-plane/internal/session/cert_history_http_db_test.go
  - control-plane/internal/session/client_health.go
  - control-plane/internal/session/client_health_test.go
  - control-plane/internal/session/coordinator.go
---

## Decided
A client-performance decode failure bans only the failed rung (its codec at its size and fps), on that device, for 14 days, and only while the rung still carries that codec. Only a sustained smooth pass on that same rung clears it early. A presentation failure is chain-level and any smooth run on the chain clears it. A legacy (launch profile, codec) fail row is cleared only when the passing rung is that chain's single rung of the codec; otherwise it expires. Eligibility keeps chain fails and rung fails in separate sets, so a chain and a rung that share an id are never confused. A session not streaming its rung (size/fps override, live resize, ladder step, browser decoding another codec) records nothing, and a size or codec change restarts the window.

## Tried and ruled out
A pass on the same codec clearing every rung of that codec in the chain (PR #1743 round 1). Clamp 4's fallback for a failed 4k60-av1 is 1440p60-av1, so its pass unbanned 4k60-av1 and the next launch failed again: a loop. Before that, a pass on any codec at the same size: same loop through the sibling codec.

## Watch out
The unconditional H.264 floor (frozen control-api.md "Rung resolution") can still dispatch a failed H.264 rung after placement when HEVC/AV1 are unavailable on the placed GPU or clamp 6 rejects them; refusing there needs a contract amendment. An explicit stream.codec skips clamp 4 (clamp 0), so every second walk it can reach (the cert-cap hop) must drop the device's failed rungs itself. An fps-only ladder step is not visible to the evaluator.

In the code: control-plane/internal/session/cert_history.go (RecordProfilePass, decodeFailures), health_evaluator.go (effectiveTuple, rungMismatch), stream_plan.go (applyCertCap, capLowerFailed), profile/eligibility.go (HistoricalRungFailures), PR #1743.

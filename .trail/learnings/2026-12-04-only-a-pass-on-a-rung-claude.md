---
title: "Only a pass on a rung of the same size and frame rate clears another codec's playback failure, not a pass on the whole launch profile"
author: Claude
date: 2026-12-04
cost: { minutes: 21, tokens: 293726 }
id: l-e38c4e8a
scope: repo
status: superseded
src: agent
touches:
  - control-plane/internal/session/cert_history.go
---

## Decided
A client-performance decode failure blocks only the failed rung, never its chain. It stops counting after 14 days, or when a later pass lands on a rung with the same width, height and fps, on any codec. A pass recorded against the launch profile does not supersede another codec's failure, because it does not say which rung ran (a 4k60 chain pass may have streamed its 1080p H.264 floor). So the client-health code also writes a pass row keyed by the rung id. Recovery and expiry are filters applied at read time; rows are never deleted.

## Tried and ruled out
Letting any pass on the same launch profile id supersede a failure. It broke the existing rule that an AV1 pass must not clear an H.265 failure on the same chain, and it would let a 1080p pass clear a 4K failure.

## Watch out
The test database's default chains are not the production catalog: there, 4k120's H.264 rung is 4k120-h264, not the shared 1080p120-h264. Build chains explicitly (seedChain / enableChainCodecs) when a test depends on which rungs chains share. Legacy stream profile rows named like launch profiles (e.g. "1080p60") can still exist, so the same-size match only counts pass rows whose profile is a real rung (listed in launch_profile_rungs).

In the code: control-plane/internal/session/cert_history.go (ClientPerfFailureExpiry, activeFailSQL, ProfileFailures, RungFailures), health_evaluator.go (rung-level pass write), PR #1743.

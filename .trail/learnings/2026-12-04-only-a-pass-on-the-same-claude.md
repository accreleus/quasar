---
title: Only a pass on the same codec clears a client playback failure; a pass on another codec at the same size never does
author: Claude
date: 2026-12-04
cost: { minutes: 1, tokens: 1980 }
id: l-76e651ea
scope: repo
status: superseded
replaces: l-e38c4e8a
src: agent
touches:
  - control-plane/internal/session/cert_history.go
---

## Decided
A client-performance decode failure bans only the failed rung (codec at its size and fps), on that device, for 14 days (ClientPerfFailureExpiry). Only a sustained smooth pass on the SAME codec clears it early. Expired rows are kept; expiry is a read-time filter. Eligibility (menu and launch gate) and clamp 4 read one function, so a rung the menu shows failed is never dispatched. A session whose width/height/fps differ from its rung (a stream override) records nothing.

## Tried and ruled out
Letting a later pass on any codec at the same width/height/fps supersede the fail (PR #1743 first version). Clamp 4's fallback for a failed rung is normally the sibling codec at the same size, so the fallback's pass unbanned the failed rung and the next launch failed again: a loop. It also let override-sized sessions certify rungs they never decoded.

## Watch out
The frozen control-api.md says the resolver floor dispatches the last H.264 rung bypassing clamp 4, and that unmeasured probe fields are unknown → allow in eligibility. So "refuse instead of a failed floor" and "probe-less = H.264-only in the menu" need a contract amendment; the code only refuses a probe-less chain whose every H.264 rung failed, as history. The gate needs the app's host codecs (profileHostCaps), or an HEVC rung passes the gate on a host that cannot encode it and the walk floors onto the failed H.264 rung.

In the code: control-plane/internal/session/cert_history.go (activeFailSQL, decodeFailures), health_evaluator.go (rung-size guard), profile_resolver.go (probeEvalInput host caps, explicit codec first rung), profile/launch.go (everyH264RungFailed), PR #1743.

---
title: "The agent register window drops to 5 s with an operator setting to raise it, not a release-manifest gate"
author: Claude
date: 2026-12-13
cost: { minutes: 3, tokens: 37682 }
id: l-c1c21e4f
scope: repo
status: active
src: agent
touches:
  - control-plane/internal/agentws/handler.go
---

## Decided
Owner, 2026-12-13 (#674 part 1): the pre-auth agent register window defaults to 5 s. An install that still runs an agent from before 0.5.0 (which can wait up to 10 s on its recovery actor before sending register) raises it with a control-plane setting. On an owned install that setting is a recovery-recipe input, added the same way the /play document switch was in #1768. It is configuration, not a contract change.

## Tried and ruled out
Gating the shorter window on the fleet's running agent versions through a new release-manifest field, proposed 2026-12-06. Strict v2 manifest decoders reject an unknown field, so it would have needed a v3 manifest. The owner chose the setting instead.

## Watch out
The setting must never allow an unbounded or zero window, because this is a pre-auth socket.
The register's DB budget (15 s) must start after the frame arrives. Started before the read, any window over 15 s left a late but valid register with an expired auth context. A too-old control-plane image must be refused before first-install machine state or the owned database exist.

In the code: control-plane/internal/agentws/handler.go registerReadTimeout; recipe revision pattern from commit 5428375ef.

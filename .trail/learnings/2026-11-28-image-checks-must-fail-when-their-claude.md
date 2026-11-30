---
title: "Image checks must fail when their tool fails, and the develop agent image tag is stale"
author: Claude
date: 2026-11-28
cost: { minutes: 29, tokens: 140290 }
id: l-a485d52d
scope: repo
status: active
src: agent
touches:
  - deploy/image-contract.json
  - deploy/validate-image.sh
---

## Decided
An image-contract or validation check written as "tool output piped to grep, negated" passes when the tool is missing, fails or prints nothing. Checks must first require the tool to succeed and print something, then look for the bad line. Fixed for the agent ldd check in #1000 and for three more contract checks in PR #1705.

## Watch out
The GHCR node-agent image tag `develop` has not moved since 2026-09-13 and lacks the PyroWave library; current develop builds are published as `o2-develop`. Pulling `:develop` to test a contract check tests a months-old agent.

In the code:
- deploy/image-contract.json `commands.must_succeed` (pattern to avoid: `! ldd X | grep -q 'not found'`)
- deploy/validate-image.sh agent_no_unresolved (the fixed form: `deps=$(ldd X 2>&1) && [ -n "$deps" ]`)

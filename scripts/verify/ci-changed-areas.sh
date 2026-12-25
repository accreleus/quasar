#!/usr/bin/env bash
# ci-changed-areas.sh: which CI test areas does a change touch? (#919)
#
#   gh api .../pulls/N/files --jq '.[].filename' | scripts/verify/ci-changed-areas.sh
#
# Reads changed paths on stdin and prints `go=`, `web=`, `rust=`, `site=`, `deploy=` and
# `deps=` as true/false. ci.yml runs a test job on a pull request into develop only when its area
# says true. A push to develop runs every job regardless, so a miss here is caught on
# develop, never shipped.
#
# THE TABLE. An area's own tree, plus every file outside it that its tests read. When
# you add a test that reads a file outside its own tree, add the path here.
#
#   go    control-plane/**  protocol  testdata/**  deploy/**  docs/session-trace/**
#         web/index.html  web/src/lib/metrics.generated.json
#   web   web/**  protocol  testdata/**  deploy/**  docs/session-trace/**  docs/configuration.md
#         docs/upgrading.md
#   web   also control-plane/internal/httpx/security.go (the CSP browser test reads the policy)
#   go    also node-agent/crates/quasar-recovery/src/journal.rs (OUTPUT_LIMIT vs migration 0075)
#   go    scripts/harness/udprelay/*  (the UDP-relay is its own module; CI vets + tests it)
#   rust  node-agent/**  testdata/**  deploy/**  docs/session-trace/**  docs/configuration.md
#         control-plane/internal/buildinfo/recipe.go  (rust + the engine suite)
#   site  site/**  protocol  testdata/**  deploy/**
#   deploy deploy/**  scripts/dev/test-compose-overlays.sh  (the compose render test, #967)
#   deps  the lock files the dependency audit reads, the Go builder pin, the audit itself
#   all   .github/**  scripts/verify/ci-*  .gitmodules
#   none  everything else: docs, CHANGELOG, scripts outside CI, design files
#
# Patterns are shell `case` globs, where `*` also matches `/`.
set -euo pipefail

[ $# -eq 0 ] || { echo "usage: ci-changed-areas.sh < changed-paths" >&2; exit 2; }

go=false web=false rust=false site=false deploy=false deps=false
while IFS= read -r p; do
  case "$p" in
    .github/*|scripts/verify/ci-*|.gitmodules) deps=true ;;
    Cargo.lock|*/Cargo.lock|control-plane/go.mod|control-plane/go.sum) deps=true ;;
    web/package-lock.json|site/package-lock.json|deploy/Dockerfile.control.prod) deps=true ;;
    scripts/verify/security.sh|scripts/verify/accepted-advisories.txt) deps=true ;;
  esac
  case "$p" in
    .github/*|scripts/verify/ci-*|.gitmodules) go=true web=true rust=true site=true deploy=true ;;
    deploy/*) go=true web=true rust=true site=true deploy=true ;;
    testdata/*) go=true web=true rust=true site=true ;;
    scripts/dev/test-compose-overlays.sh) deploy=true ;;
    scripts/verify/go-test-parallel.sh) go=true ;;
    scripts/harness/udprelay/*) go=true ;;
    docs/session-trace/*) go=true web=true rust=true ;;
    docs/configuration.md) web=true rust=true ;;
    docs/upgrading.md) web=true ;;
    protocol|protocol/*) go=true web=true site=true ;;
    control-plane/internal/buildinfo/recipe.go) go=true rust=true ;;
    control-plane/internal/httpx/security.go) go=true web=true ;;
    control-plane/*) go=true ;;
    node-agent/crates/quasar-recovery/src/journal.rs) go=true rust=true ;;
    web/index.html|web/src/lib/metrics.generated.json) go=true web=true ;;
    web/*) web=true ;;
    node-agent/*) rust=true ;;
    site/*) site=true ;;
  esac
done
printf 'go=%s\nweb=%s\nrust=%s\nsite=%s\ndeploy=%s\ndeps=%s\n' "$go" "$web" "$rust" "$site" "$deploy" "$deps"

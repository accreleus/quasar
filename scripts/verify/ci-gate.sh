#!/usr/bin/env bash
# ci-gate.sh <gate>: one CI job's commands, run on a development machine (ci-jobs.txt maps the
# jobs; `make ci` runs the gates). A missing tool or image is a failure, never a skip.
# A changed CI command is changed here too: nothing compares the two.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
root="$PWD"
gate="${1:?usage: ci-gate.sh <gate>}"
die() { echo "ci-gate $gate: $*" >&2; exit 1; }
need() { local t; for t in "$@"; do command -v "$t" >/dev/null || die "missing tool: $t"; done; }
count() { bash "$root/scripts/verify/ci-count.sh" "$@"; }

# On the host: hand the gate to the devtools container, or run it here.
if [ "${2:-}" != inside ]; then
  case "$gate" in
    areas)
      need python3
      bash scripts/verify/test-ci-changed-areas.sh
      bash scripts/verify/test-workflow-checkout.sh
      ;;
    lint)
      need docker node npm python3 shellcheck make git
      # lint.d reuses whatever node_modules it finds; CI always has the lockfile's.
      (cd web && npm ci --no-audit --no-fund)
      count lint bash scripts/verify/lint.sh
      ;;
    go-tests|revert-proof|web-build|web-vitest|site|node-agent)
      need docker
      docker image inspect quasar-devtools:local >/dev/null 2>&1 ||
        die "missing image: quasar-devtools:local (make init builds it)"
      bash scripts/verify.sh ci-gate "$gate"
      ;;
    compose)
      need docker
      bash scripts/dev/test-compose-overlays.sh
      ;;
    dependency-audit)
      bash scripts/verify/security.sh
      ;;
    web-webgpu)
      need docker make
      make test-webgpu
      ;;
    web-stage)
      need docker
      docker build --progress=plain --target web-builder -f deploy/Dockerfile.control.prod .
      ;;
    engines)
      need docker
      suite=.diagnostics/engine-suite/engine-suite
      rm -f "$suite"
      bash scripts/verify.sh engine-suite-build
      export QUASAR_ENGINE_SUITE_TARGETS=docker-rootful=/var/run/docker.sock
      export QUASAR_ENGINE_SUITE_LACKS="cdi=not given to this gate; dri=not given to this gate; uinput=not given to this gate"
      count engines "$suite"
      ;;
    live|webtransport)
      need docker
      # Build output stays in the shared cargo volume, apart from the devtools image's.
      source scripts/dx/common.sh
      image="$(bash scripts/verify/ci-agent-live.sh image)"
      docker pull --quiet "$image"
      bash scripts/verify/ci-agent-live.sh check-image "$image"
      bash scripts/verify/ci-agent-live.sh "$gate" "$image" \
        -v quasar-cargo-registry:/opt/cargo/registry -v quasar-cargo-target:/cache/cargo-target \
        -e CARGO_TARGET_DIR="/cache/cargo-target/$QUASAR_INSTANCE-live"
      ;;
    *) die "unknown gate" ;;
  esac
  exit
fi

# In the devtools container (scripts/verify.sh ci-gate).
source scripts/verify/common.sh
case "$gate" in
  go-tests)
    cd control-plane
    out="$(gofmt -l ./cmd ./internal ./migrations)"
    [ -z "$out" ] || die "gofmt drift in: $out"
    go build ./...
    go vet ./...
    (cd ../scripts/harness/udprelay && go vet ./... && count udprelay go test -count=1 -json ./...)
    # CI's split, read from CI: the package with a runner of its own, then the rest.
    own="$(sed -n 's/^ *OWN_RUNNER: *//p' ../.github/workflows/ci.yml)"
    [ -n "$own" ] || die "no OWN_RUNNER in ci.yml"
    # -j 4 as in CI: Postgres allows 100 connections.
    GTP_SKIP="$own" count go-rest bash ../scripts/verify/go-test-parallel.sh -j 4 -count=1
    GTP_ONLY="$own" count go-session bash ../scripts/verify/go-test-parallel.sh -j 4 -count=1
    ;;
  revert-proof)
    (cd web && npm ci)
    CI=1 bash scripts/verify/test-revert-proof.sh
    ;;
  web-build)
    cd web
    npm ci
    npm run typecheck
    npm run build
    ;;
  web-vitest)
    cd web
    npm ci
    count vitest-1 npm test -- run --shard=1/2
    count vitest-2 npm test -- run --shard=2/2
    ;;
  site)
    cd site
    npm ci
    count site npm test
    npm run build
    ;;
  node-agent)
    cd node-agent
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    count node-agent cargo test --workspace
    ;;
  *) die "unknown gate" ;;
esac

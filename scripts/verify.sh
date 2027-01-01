#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# Sourced (not just read) for QUASAR_INSTANCE: the same per-worktree instance
# id every other dx script uses to keep concurrent worktrees from colliding
# (derived from a hash of the worktree root — see common.sh "Instance
# identity"). Two worktrees running `make test-rust`/`verify.sh` at once used
# to share both the compose project (containers could be reused between runs)
# AND the cargo target dir (identical in-container source paths, so cargo's
# mtime-based freshness check happily served one worktree's test binaries to
# another — #417). QUASAR_INSTANCE fixes both: a per-worktree compose project
# name, and a per-worktree subdirectory of the shared cargo-target volume
# (downloads/registry caches stay shared; only build output is isolated).
# shellcheck source=scripts/dx/common.sh
source "$ROOT/scripts/dx/common.sh"

# Suffixed so this never collides with the local dev stack's own
# per-worktree project (dx_local_compose, scripts/dx/stack.sh), which uses
# the bare $QUASAR_INSTANCE for docker-compose.local.yml — the same instance
# id, two different compose files, must not share one project namespace.
VERIFY_PROJECT="${QUASAR_INSTANCE}-verify"
export QUASAR_INSTANCE
COMPOSE=(docker compose -p "$VERIFY_PROJECT" -f "$ROOT/scripts/verify/docker-compose.devtools.yml")

# The devtools services mount a volume over web/node_modules, and the daemon creates a
# missing mountpoint as root: make it first. The rmdir clears an earlier run's empty one.
node_modules="$ROOT/web/node_modules"
[ -O "$node_modules" ] || rmdir "$node_modules" 2>/dev/null || true
mkdir -p "$node_modules"

# A git worktree's .git is a FILE holding "gitdir: <abs path>" that points into
# the main clone's .git/worktrees/<name> — outside the /workspace bind mount. So
# every git call in the container dies with "fatal: not a git repository", which
# takes down verify before a single test runs. Bind the git common dir at its
# own host path (the gitdir lives under it, and the refs inside it are absolute)
# so worktrees verify exactly like a plain clone. Read-write: git writes index
# and config state there.
GIT_MOUNT=()
if [ -f "$ROOT/.git" ]; then
  git_common="$(git -C "$ROOT" rev-parse --git-common-dir 2>/dev/null || true)"
  case "$git_common" in
    "") ;;
    /*) GIT_MOUNT=(-v "$git_common:$git_common") ;;
    *)  GIT_MOUNT=(-v "$ROOT/$git_common:$ROOT/$git_common") ;;
  esac
fi

# Every use below expands GIT_MOUNT as ${GIT_MOUNT[@]+"${GIT_MOUNT[@]}"}, never
# as a bare "${GIT_MOUNT[@]}".
#
# In a plain clone (not a worktree) GIT_MOUNT stays empty, and bash 3.2 — which
# is the /bin/bash macOS still ships — treats "${empty_array[@]}" as an unset
# variable under `set -u` and aborts:
#
#   scripts/verify.sh: line NN: GIT_MOUNT[@]: unbound variable
#
# That killed every `make test-rust` / `make test-go` run from a Mac before a
# single test ran. bash >= 4.4 dropped the misbehaviour, so this is invisible on
# the Linux boxes and only ever bites locally. The ${x[@]+"${x[@]}"} form is the
# portable guard: it expands to nothing when the array is empty, and to the
# properly-quoted elements when it is not.

cmd="${1:-quick}"
case "$cmd" in
  build)
    export DEVTOOLS_BUILD_DATE="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    "${COMPOSE[@]}" build devtools
    ;;
  versions)
    "${COMPOSE[@]}" run --rm ${GIT_MOUNT[@]+"${GIT_MOUNT[@]}"} devtools-solo bash scripts/verify/handback.sh bash scripts/verify/versions.sh
    docker image inspect quasar-devtools:local --format 'image digest: {{.Id}}\nimage created: {{.Created}}\nimage size bytes: {{.Size}}'
    ;;
  reset-db)
    "${COMPOSE[@]}" down --remove-orphans
    ;;
  db|full)
    if [ "$cmd" = full ]; then
      if "${COMPOSE[@]}" config --quiet; then
        echo "PASS — Compose configuration"
      else
        echo "FAIL — Compose configuration" >&2
        exit 1
      fi
    fi
    "${COMPOSE[@]}" up -d --wait postgres
    trap '"${COMPOSE[@]}" stop postgres >/dev/null 2>&1 || true' EXIT
    "${COMPOSE[@]}" run --rm ${GIT_MOUNT[@]+"${GIT_MOUNT[@]}"} devtools bash scripts/verify/handback.sh bash "scripts/verify/$cmd.sh"
    [ "$cmd" != full ] || bash "$ROOT/scripts/verify/security.sh"
    ;;
  ci-gate)
    # One gate of `make ci` (scripts/verify/ci-gate.sh). The ones that need Postgres take the
    # project's network down again, or every worktree would keep one (#1266).
    gate="${2:?usage: $0 ci-gate <gate>}"
    service=devtools-solo
    case "$gate" in
      go-tests|revert-proof)
        service=devtools
        trap '"${COMPOSE[@]}" down --remove-orphans >/dev/null 2>&1 || true' EXIT
        "${COMPOSE[@]}" up -d --wait postgres
        ;;
    esac
    "${COMPOSE[@]}" run --rm -T -e CI_COUNTS ${GIT_MOUNT[@]+"${GIT_MOUNT[@]}"} "$service" bash scripts/verify/handback.sh bash scripts/verify/ci-gate.sh "$gate" inside
    ;;
  quick|web|control|agent|engine-suite-build)
    # No Postgres: `devtools-solo` is on Docker's own bridge, so the run leaves no compose
    # network behind (#1266).
    "${COMPOSE[@]}" run --rm ${GIT_MOUNT[@]+"${GIT_MOUNT[@]}"} devtools-solo bash scripts/verify/handback.sh bash "scripts/verify/$cmd.sh"
    ;;
  uinput)
    # The node-agent's real-kernel uinput tests (#[ignore]d in `make test-rust`).
    # `compose run` cannot pass a device or a cgroup rule, so the binary is built
    # through compose and run with plain `docker run`, as root: /dev/uinput, the
    # fake-udev mknod and /run/udev/data all need it.
    if [ ! -c /dev/uinput ]; then
      echo "FAIL — /dev/uinput is absent on this host: sudo modprobe uinput, or run on a host that has it" >&2
      exit 1
    fi
    bin="$("${COMPOSE[@]}" run --rm -T ${GIT_MOUNT[@]+"${GIT_MOUNT[@]}"} devtools-solo bash scripts/verify/handback.sh bash scripts/verify/uinput.sh | tail -n1)"
    case "$bin" in
      /cache/cargo-target/*) ;;
      *) echo "FAIL — could not build the node-agent test binary (got '$bin')" >&2; exit 1 ;;
    esac
    docker run --rm --ulimit core=0 --user 0:0 \
      --device /dev/uinput --device-cgroup-rule 'c 13:* rmw' -v /dev/input:/dev/input \
      -e QUASAR_REQUIRE_UINPUT=1 -v quasar-cargo-target:/cache/cargo-target:ro \
      quasar-devtools:local "$bin" uinput_ --ignored --test-threads=1
    ;;
  *)
    echo "usage: $0 [quick|web|control|agent|engine-suite-build|uinput|ci-gate|db|full|versions|build|reset-db]" >&2
    exit 2
    ;;
esac

#!/usr/bin/env bash
# ci-rust.sh: where ci.yml's node-agent job runs its commands (#868).
#
#   start <image> <docker args...>  start the toolchain image as the job's container
#   run <command...>                run it there, or right here when no container was started
#   uinput <image> <docker args...> the uinput tests, in a container of their own that has the device
#
# With an image the job tests against the GStreamer the agent ships; without one (a pull request
# that changes a pin) it uses the runner's own packages, and `run` is a plain exec.
#
# The commands run as the caller's user, not root: root ignores file modes, so eight tests of
# unreadable files return early under it, and agent-live.yml's root container runs none of them.
#
# Quasar's two plugins are removed from the container, so the live tests report SELF-SKIP here
# as they do on the runner's packages. agent-live.yml runs them, in the whole image, on every
# change that can break them; they would take this required check from about 30 to over 40
# minutes. The tests of a registry without vulkanscale only run where the plugin is absent.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
name="${QUASAR_RUST_CONTAINER:-}"
cmd="${1:?usage: ci-rust.sh start|run|uinput}"
shift
# As ci-agent-live.sh sets them: small debug info, and nothing incremental to cache.
build=(--ulimit core=0 -v "$PWD":/workspace -w /workspace/node-agent
  -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=line-tables-only)

case "$cmd" in
  start)
    image="${1:?usage: ci-rust.sh start <image> <docker args...>}"
    shift
    [ -n "$name" ] || { echo "ci-rust.sh start: QUASAR_RUST_CONTAINER must name the container" >&2; exit 2; }
    # RUNNER_TEMP at its own path: the job summary file is under it.
    docker run -d --name "$name" "${build[@]}" -e XDG_RUNTIME_DIR=/tmp \
      ${RUNNER_TEMP:+-v "$RUNNER_TEMP:$RUNNER_TEMP"} "$@" "$image" sleep infinity >/dev/null
    docker exec -i "$name" bash -euo pipefail -s "$(id -u)" <<'E'
# The image installs Rust with the minimal profile.
rustup component add rustfmt clippy </dev/null
useradd --no-log-init --non-unique --create-home --uid "$1" ci
# cargo keeps its lock files at the top of CARGO_HOME; the registry is the caller's mount.
find /opt/cargo -maxdepth 1 -exec chown ci {} +
for element in interpipesink waylanddisplaysrc; do
  rm -v "$(gst-inspect-1.0 "$element" </dev/null | sed -n 's/^ *Filename *//p')"
  if gst-inspect-1.0 --exists "$element"; then echo "$element is still registered" >&2; exit 1; fi
done
E
    ;;
  run)
    [ $# -gt 0 ] || { echo "ci-rust.sh run: no command" >&2; exit 2; }
    if [ -z "$name" ]; then
      cd node-agent
      exec "$@"
    fi
    exec docker exec -u ci -e HOME=/home/ci -e CI_COUNTS -e GITHUB_ACTIONS -e GITHUB_STEP_SUMMARY "$name" "$@"
    ;;
  uinput)
    image="${1:?usage: ci-rust.sh uinput <image> <docker args...>}"
    shift
    # Root, for /dev/uinput, the tests' mknod and /run/udev/data. The kernel makes each new
    # device's node in the host's /dev/input, which the agent waits for and never makes itself.
    # --workspace as in the Test step, so its test binary is reused.
    docker run --rm "${build[@]}" --device /dev/uinput --device-cgroup-rule 'c 13:* rmw' \
      -v /dev/input:/dev/input \
      -e CI_COUNTS -e QUASAR_REQUIRE_UINPUT=1 "$@" "$image" \
      bash ../scripts/verify/handback.sh bash ../scripts/verify/ci-count.sh uinput \
      cargo test --workspace --lib uinput_ -- --ignored --test-threads=1
    ;;
  *) echo "ci-rust.sh: unknown command $cmd" >&2; exit 2 ;;
esac

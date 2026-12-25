#!/usr/bin/env bash
# ci-agent-live.sh: what agent-live.yml runs, shared with ci-gate.sh.
#
#   image                           print the toolchain image these pins name (it must be published)
#   check-image <image>             it carries the GStreamer deploy/pins.env pins
#   live <image> <docker args...>          the whole suite, with live WebRTC required
#   webtransport <image> <docker args...>  the WebTransport suite
#
# The docker args are the caller's mounts (cargo registry, target directory).
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
here=scripts/verify
pin() { grep -E "^$1=" deploy/pins.env | head -1 | cut -d= -f2-; }

in_image() { # in_image <image> <docker args...> -- <command...>
  local image="$1" args=(); shift
  while [ "$1" != -- ]; do args+=("$1"); shift; done
  shift
  docker run --rm --ulimit core=0 -v "$PWD":/workspace -w /workspace/node-agent \
    -e CI_COUNTS -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=line-tables-only \
    "${args[@]}" "$image" bash ../scripts/verify/handback.sh "$@"
}

cmd="${1:?usage: ci-agent-live.sh image|check-image|live|webtransport}"
shift
case "$cmd" in
  image)
    # The Images workflow's derivation: the base's digest is part of the hash.
    base="$(pin QUASAR_BASE_IMAGE)"
    if ! QUASAR_BASE_DIGEST="$(docker buildx imagetools inspect --format '{{.Manifest.Digest}}' "$base")"; then
      echo "::error::Could not read the base image $base from the registry (the error is on the line above), so the toolchain tag cannot be worked out. This is not a missing toolchain image: re-run if the registry was unreachable." >&2
      exit 1
    fi
    export QUASAR_BASE_DIGEST
    bash deploy/toolchain-hash.sh --explain >&2
    image="ghcr.io/${GITHUB_REPOSITORY:-accreleus/quasar}/quasar-gst-toolchain:$(bash deploy/toolchain-hash.sh)"
    if ! said="$(docker manifest inspect "$image" 2>&1 >/dev/null)"; then
      echo "::error::No published toolchain image for these pins: $image (the registry said: ${said//$'\n'/ }). A pin, a patch, the toolchain stage or the base image changed. Run the Images workflow on this branch (its toolchain job builds and publishes that tag), then re-run." >&2
      exit 1
    fi
    echo "$image"
    ;;
  check-image)
    want="$(pin GST_VERSION)"
    # What cargo links against, then what the loader resolves at run time.
    links="$(docker run --rm "$1" pkg-config --modversion gstreamer-1.0)"
    loads="$(docker run --rm "$1" gst-inspect-1.0 --version | sed -n 's/^GStreamer //p')"
    echo "deploy/pins.env pins GStreamer $want; the image links $links and loads $loads"
    if [ "$links" != "$want" ] || [ "$loads" != "$want" ]; then
      echo "::error::$1 is not the GStreamer deploy/pins.env pins (GST_VERSION=$want): it links $links and loads $loads."
      exit 1
    fi
    ;;
  live)
    in_image "$@" -e QUASAR_REQUIRE_LIVE_WEBRTC=1 -e XDG_RUNTIME_DIR=/tmp -- \
      bash -c 'cargo test --lib --no-run || exit 1
        for i in 1 2 3; do yes > /dev/null & done
        ok=0; bad=0
        for i in $(seq 60); do
          if timeout 90 cargo test --lib o1_an_offer_replaced_before_it_left_does_not_leave > /tmp/o1.log 2>&1 && grep -q "1 passed" /tmp/o1.log; then ok=$((ok+1)); else bad=$((bad+1)); echo "run $i failed"; grep -E "panicked|never received|passed;" /tmp/o1.log | head -5; fi
        done
        kill $(jobs -p); echo "O1 LOOP ok=$ok bad=$bad"; [ "$ok" -gt 0 ]'
    ;;
  webtransport)
    log="$(mktemp)"
    trap 'rm -f "$log"' EXIT
    in_image "$@" -- \
      bash ../$here/ci-count.sh webtransport cargo test --lib webtransport:: -- --test-threads=4 2>&1 | tee "$log"
    # A filter that matches nothing passes: insist the session, input and fallback tests ran.
    for t in a_session_runs_from_hello_through_decodable_frames_to_a_clean_close \
             input_arrives_by_datagram_and_control_stream_only_after_hello_ack \
             a_client_that_falls_back_leaves_no_client_no_held_key_and_a_live_session; do
      grep -qF "::$t ... ok" "$log" || { echo "missing or failed: $t"; exit 1; }
    done
    ;;
  *) echo "ci-agent-live.sh: unknown command $cmd" >&2; exit 2 ;;
esac

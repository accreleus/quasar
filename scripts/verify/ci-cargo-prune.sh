#!/usr/bin/env bash
# ci-cargo-prune.sh: before a CI job saves node-agent/target, keep only the compiled
# dependencies, as rust-cache does. The test and binary executables and the workspace crates are
# rebuilt by every run anyway, and they are most of the 2.9 GB.
set -euo pipefail
debug="$(dirname "${BASH_SOURCE[0]}")/../../node-agent/target/debug"
[ -d "$debug" ] || exit 0
cd "$debug"
[[ "$(pwd -P)" == */node-agent/target/debug ]] || { echo "ci-cargo-prune: refusing $(pwd -P)" >&2; exit 1; }
du -sh . || true
rm -rf incremental examples
find . -maxdepth 1 -type f -delete
find deps -maxdepth 1 -type f -perm -u+x ! -name '*.so' -delete
find deps .fingerprint build -maxdepth 1 -name '*quasar*' -exec rm -rf {} +
du -sh . || true

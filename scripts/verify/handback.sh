#!/usr/bin/env bash
# Usage (inside a root container with the repo at /workspace): handback.sh <command...>
# Runs the command, then gives every root-owned file in the tree
# back to the tree's owner, or the next host-side npm/cargo fails with EACCES.
# The containers stay root because the shared cache volumes are root-owned.
set -uo pipefail
tree=/workspace
handback() {
  # Owner 0: a root checkout, or a rootless engine where container root already is the user.
  [ "$(stat -c %u "$tree")" != 0 ] || return 0
  # No timestamp filter: ctime ticks are coarse, so a file made in the same tick as a
  # stamp is missed. -P/-h never follow a symlink; -xdev keeps out of every mounted volume
  # (web/node_modules is a named volume shared by every worktree, not part of the tree).
  find -P "$tree" -xdev -path "$tree/web/node_modules" -prune -o \
    -user 0 -exec chown -h --reference="$tree" {} +
}
trap handback EXIT
"$@"

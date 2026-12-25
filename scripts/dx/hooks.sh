#!/usr/bin/env bash
# shellcheck shell=bash
#
# scripts/dx/hooks.sh — install or check this clone's git hooks.
#
#   make hooks          copy them into the clone's .git/hooks (every linked worktree shares it)
#   hooks.sh check      report a missing or stale copy (make doctor)
#
# Run it from a checkout you trust: this script is the checkout's own code. The copies it makes
# come from origin/develop, so afterwards a checked-out branch cannot change which code your
# own git runs (scripts/dev/hooks/pre-push). A hook this did not write is left alone.

set -euo pipefail
# shellcheck source=scripts/dx/common.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"

MODE="${1:-install}"
case "$MODE" in install|check) ;; *) dx_guard hooks "usage: $0 [install|check]" ;; esac
dx_require_local hooks
TARGET=hooks
cd "$DX_ROOT"

REF=refs/remotes/origin/develop
# The pre-push people copied by hand before `make hooks`; it carries no marker.
OLD_PRE_PUSH=85b16df2ca55c54281b9d0abd81dba5fcd3ce5f3

if ! common="$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)"; then
  dx_warn hooks "not a git checkout"
  dx_result "$TARGET"
fi
if [ -n "$(git config --get core.hooksPath || true)" ]; then
  dx_warn hooks "core.hooksPath is set, so git ignores .git/hooks: nothing installed (git config --unset core.hooksPath)"
  dx_result "$TARGET"
fi
if ! git cat-file -e "$REF:scripts/dev/hooks/pre-commit" 2>/dev/null; then
  dx_warn hooks "origin/develop carries no pre-commit hook here: git fetch origin"
  dx_result "$TARGET"
fi

dir="$common/hooks"
# quasar-leak-scan is not a git hook name: it is the scan both hooks run, so always ours.
for pair in quasar-leak-scan:scripts/dev/leak-scan.sh pre-commit:scripts/dev/hooks/pre-commit pre-push:scripts/dev/hooks/pre-push; do
  name="${pair%%:*}" src="${pair#*:}" dst="$dir/${pair%%:*}"
  want="$(git rev-parse "$REF:$src")"
  have=""
  [ ! -f "$dst" ] || have="$(git hash-object --no-filters "$dst")"
  if [ -L "$dst" ] || { [ -e "$dst" ] && [ ! -f "$dst" ]; } ||
     { [ -n "$have" ] && [ "$name" != quasar-leak-scan ] && [ "$have" != "$OLD_PRE_PUSH" ] && ! grep -q '^# quasar-hook: ' "$dst"; }; then
    dx_warn "$name" "a hook that is not Quasar's is installed: left alone (merge scripts/dev/hooks/$name into it by hand)"
  elif [ "$have" = "$want" ] && [ -x "$dst" ]; then
    dx_pass "$name" "current"
  elif [ "$MODE" = check ]; then
    if [ -n "$have" ]; then state=stale; else state=missing; fi
    dx_warn "$name" "$state: run make hooks"
  else
    mkdir -p "$dir"
    tmp="$(mktemp "$dir/.$name.XXXXXX")"
    git cat-file blob "$want" > "$tmp"
    chmod 0755 "$tmp"
    mv -f "$tmp" "$dst"
    dx_pass "$name" "installed from origin/develop"
  fi
done
dx_result "$TARGET"

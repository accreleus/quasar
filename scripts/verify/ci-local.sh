#!/usr/bin/env bash
# ci-local.sh: run what CI would run for this change, on this machine.
#
#   make ci            the gates whose area changed since origin/develop, uncommitted and
#                      untracked files included
#   make ci ALL=1      every gate
#   make ci BASE=integration/0.7   compare with another branch of origin
#
# The change goes through CI's own area map (ci-changed-areas.sh; agent-live.yml's path filter
# for the live gates), ci-jobs.txt says which gate stands for which CI job, and ci-gate.sh runs
# it. Every gate but the cheap first one holds the machine-wide lock while it runs
# (QUASAR_GATE_LOCK, default /tmp/quasar-heavy-gate.lock) and gives it back between gates, so
# never wrap this command in that lock. One run at a time per worktree.
#
# One GATE line per gate, then exactly one RESULT line, also written to quasar-ci-result in this
# worktree's git directory, with the gates' logs beside it in quasar-ci/. Exit 0 only when
# every gate passed and the tree did not change during the run.
#
# It runs a pull request's jobs (a push runs every area: ALL=1) on this tree as it is; CI tests
# the merge with the base. What differs from CI is on ci-jobs.txt's ci-only lines, printed at
# the end. leak-scan.yml and the image builds of images.yml are not run here.
set -uo pipefail   # not -e: every gate runs, then the verdict

status=failed reason=interrupted head=unknown tree=unknown scope=unknown base_at=-
passed=0 failed=0 executed=0 skipped=0 result_file="" index="" objects="" gate=""
# shellcheck disable=SC2329  # invoked by the trap below
finish() {
  local line="RESULT status=$status target=ci head=$head tree=$tree base=$base_at scope=$scope gates=$((passed + failed)) failed=$failed executed=$executed skipped=$skipped${reason:+ reason=$reason}"
  if [ -n "$result_file" ] && ! echo "$line" > "$result_file"; then
    line="RESULT status=failed target=ci head=$head reason=cannot-write-$result_file" status=failed
  fi
  [ -z "$gate" ] || kill -TERM -- "-$gate" 2>/dev/null   # its whole process group
  [ -z "$index" ] || rm -rf "$index" "$objects"
  echo "$line"
  [ "$status" = ok ] && exit 0
  exit 1
}
trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP
die() { echo "ci-local: $1" >&2; reason="${1// /-}"; exit 1; }

cd "$(dirname "${BASH_SOURCE[0]}")/../.." || die "no repository root"
for t in git flock setsid awk sed sort; do command -v "$t" >/dev/null || die "missing tool: $t"; done
[ -s scripts/verify/ci-jobs.txt ] || die "no scripts/verify/ci-jobs.txt"
gitdir="$(git rev-parse --absolute-git-dir)" || die "not a git checkout"
lock="${QUASAR_GATE_LOCK:-/tmp/quasar-heavy-gate.lock}"
for fd in /proc/self/fd/*; do
  [ -e "$lock" ] && [ "$fd" -ef "$lock" ] && die "already inside the gate lock: run make ci without flock"
done
{ exec 8>"$gitdir/quasar-ci.lock"; } && flock -n 8 || die "another make ci is running in this worktree"
logs="$gitdir/quasar-ci" counts=.diagnostics/ci-counts
rm -f "$gitdir/quasar-ci-result" && result_file="$gitdir/quasar-ci-result" || die "cannot clear the previous result"
rm -rf "$logs" "$counts" && mkdir -p "$logs" "$counts" || die "cannot make $logs and $counts"

# One line per repository (this one, then each initialized submodule): path, HEAD, and the tree
# of everything in it now but ignored files, whatever the index and the git config say. It is
# taken at the start and the end of the run, so an edit undone in between is not seen. The
# objects it writes go to a throwaway directory, not the repository's.
submodules="$([ ! -f .gitmodules ] || git config -f .gitmodules --get-regexp '\.path$' | cut -d' ' -f2)"
for sub in $submodules; do
  # A copy of a submodule's files with no checkout behind it could hold any edit.
  [ -e "$sub/.git" ] || [ -z "$(ls -A "$sub" 2>/dev/null)" ] ||
    die "$sub has files but is not a git checkout: git submodule update --init $sub, or empty it"
done
index="$(mktemp -u)" objects="$(mktemp -d)" || die "mktemp failed"
in_scratch() { # in_scratch <dir> <git args...>: git, writing objects to the throwaway directory
  local dir="$1" real; shift
  real="$(git -C "$dir" rev-parse --path-format=absolute --git-path objects)" &&
    GIT_OBJECT_DIRECTORY="$objects" GIT_ALTERNATE_OBJECT_DIRECTORIES="$real" git -C "$dir" "$@"
}
snapshot() {
  local dir at now sub others=()
  for sub in $submodules; do others+=(":(exclude)$sub"); done
  for dir in . $submodules; do
    [ "$dir" = . ] || [ -e "$dir/.git" ] || continue
    rm -f "$index"
    GIT_INDEX_FILE="$index" in_scratch "$dir" read-tree HEAD &&
      GIT_INDEX_FILE="$index" in_scratch "$dir" add -A -- . "${others[@]}" &&
      now="$(GIT_INDEX_FILE="$index" in_scratch "$dir" write-tree)" &&
      at="$(git -C "$dir" rev-parse HEAD)" && echo "$dir $at $now" || return
    others=()
  done
}
before="$(snapshot)" || die "cannot read the working tree"
read -r _ head work_tree <<<"$before"
tree=clean
while read -r dir at now; do
  [ "$now" = "$(git -C "$dir" rev-parse "$at^{tree}")" ] || tree=dirty
  [ "$dir" = . ] || [ "$at" = "$(git rev-parse "HEAD:$dir")" ] || tree=dirty
done <<<"$before"

declare -A area=([go]=true [web]=true [rust]=true [site]=true [deploy]=true [deps]=true [live]=true)
scope=all
case "${ALL:-0}" in
  1) ;;
  0)
    base="origin/${BASE:-develop}"
    git rev-parse --verify --quiet "refs/remotes/$base^{commit}" >/dev/null || die "no $base here: git fetch origin, or set BASE"
    merge_base="$(git merge-base "refs/remotes/$base" HEAD)" || die "no merge base with $base"
    base_at="$base@${merge_base:0:12}"
    changed="$(in_scratch . diff --name-only --no-renames --ignore-submodules=none -z "$merge_base" "$work_tree" | tr '\0' '\n')" || die "could not list the changed paths"
    while read -r dir at now; do
      [ "$dir" = . ] || { [ "$at" = "$(git rev-parse "$merge_base:$dir")" ] && [ "$now" = "$(git -C "$dir" rev-parse "$at^{tree}")" ]; } || changed+=$'\n'"$dir"
    done <<<"$before"
    areas="$(bash scripts/verify/ci-changed-areas.sh <<<"$changed")" || die "ci-changed-areas.sh failed"
    for a in go web rust site deploy deps; do
      [ "$(grep -cE "^$a=(true|false)$" <<<"$areas")" -eq 1 ] || die "ci-changed-areas.sh gave an unusable answer"
      grep -qx "$a=true" <<<"$areas" || area[$a]=false
    done
    # agent-live.yml's own filter: the first `paths:` list in it.
    mapfile -t globs < <(awk '/^ *paths:$/ { on = 1; next } on && /^ *- / { gsub(/^ *- |[\x27"]/, ""); print; next } on { exit }' .github/workflows/agent-live.yml)
    [ "${#globs[@]}" -gt 0 ] || die "no path filter in agent-live.yml"
    area[live]=false
    for g in "${globs[@]}"; do
      [ "${g:0:1}" != '!' ] || die "cannot read the path filter in agent-live.yml: $g"
      # shellcheck disable=SC2254  # the filter's globs are meant to match as globs
      while IFS= read -r p; do case "$p" in $g) area[live]=true ;; esac; done <<<"$changed"
    done
    scope=""
    for a in go web rust site deploy deps live; do [ "${area[$a]}" = false ] || scope+="${scope:+,}$a"; done
    scope="${scope:-none}"
    ;;
  *) die "ALL must be 0 or 1" ;;
esac
echo "ci-local: $head ($tree) against $base_at, areas: $scope"

run_gate() { # run_gate <name> <suites>
  local name="$1" suites="$2" log="$logs/$1.log" rc=0 start n_exec=- n_skip=- why="" s e k got
  : > "$counts/$name"
  if [ "$name" != areas ]; then
    { exec 9>>"$lock"; } 2>/dev/null || { why="cannot open the lock $lock"; rc=1; }
    if [ -z "$why" ] && ! flock -n 9; then echo "ci-local: $name waits for $lock"; flock 9 || { why="flock failed"; rc=1; }; fi
  fi
  start=$SECONDS
  if [ -z "$why" ]; then
    # In a process group of its own, so the exit trap can stop all of it. It inherits both
    # locks: if this script is killed outright, they stay held until the gate itself ends.
    CI_COUNTS="$counts/$name" setsid bash scripts/verify/ci-gate.sh "$name" </dev/null >"$log" 2>&1 &
    gate=$!
    wait "$gate"
    rc=$?
    gate=""
    [ "$rc" -eq 0 ] || why="exit $rc"
  fi
  exec 9>&-
  if [ "$suites" != - ]; then
    n_exec=0 n_skip=0
    while read -r s _ e k; do
      if [[ "$e $k" =~ ^[0-9]+\ [0-9]+$ ]]; then n_exec=$((n_exec + e)) n_skip=$((n_skip + k)); fi
    done < "$counts/$name"
    # Every suite the gate owes must have been counted by ci-count.sh, once each.
    for s in ${suites//,/ }; do
      got="$(grep -cE "^$s ok [0-9]+ [0-9]+$" "$counts/$name")"
      [ "$got" = 1 ] || why="${why:+$why; }suite $s counted ok $got times, not once"
    done
    executed=$((executed + n_exec)) skipped=$((skipped + n_skip))
  fi
  if [ -z "$why" ]; then passed=$((passed + 1)); else failed=$((failed + 1)); fi
  printf 'GATE %-12s %-4s rc=%s executed=%s skipped=%s seconds=%s%s\n' \
    "$name" "$([ -z "$why" ] && echo ok || echo FAIL)" "$rc" "$n_exec" "$n_skip" "$((SECONDS - start))" "${why:+  ($why)}"
  [ -z "$why" ] || { echo "---- the end of $log"; tail -n 25 "$log"; echo "----"; } >&2
}

gates=0
while read -r kind name when suites _ || [ -n "${kind:-}" ]; do
  [ "$kind" = gate ] || continue
  gates=$((gates + 1))
  case "$when" in
    always) ;;
    go|web|rust|site|deploy|deps|live) [ "${area[$when]}" = true ] || { echo "GATE $(printf %-12s "$name") not needed (no $when change)"; continue; } ;;
    *) die "ci-jobs.txt: unknown condition $when" ;;
  esac
  run_gate "$name" "$suites" </dev/null
done < scripts/verify/ci-jobs.txt
[ "$gates" -gt 0 ] || die "ci-jobs.txt names no gate"
sed -nE 's/^ci-only ([^ ]+) (.*)/CI-ONLY \1: \2/p' scripts/verify/ci-jobs.txt

reason=""
if [ "$failed" -gt 0 ]; then
  reason="gates-failed"
elif ! after="$(snapshot)" || [ "$after" != "$before" ]; then
  reason="tree-changed-during-the-run"
else
  status=ok
fi

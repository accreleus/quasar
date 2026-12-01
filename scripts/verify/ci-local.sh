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
# never wrap this command in that lock.
#
# One GATE line per gate, then exactly one RESULT line, also written to quasar-ci-result in this
# worktree's git directory, with the gates' logs beside it in quasar-ci/. Exit 0 only when
# every gate passed and the tree did not change during the run.
#
# It tests this tree as it is; CI tests a pull request merged into its base. ci.yml and
# agent-live.yml only: leak-scan.yml and the image builds of images.yml are not run here.
set -uo pipefail   # not -e: every gate runs, then the verdict

status=failed reason=interrupted head=unknown tree=unknown scope=unknown base_at=unknown
passed=0 failed=0 executed=0 skipped=0 result_file=""
# shellcheck disable=SC2329  # invoked by the trap below
finish() {
  local line="RESULT status=$status target=ci head=$head tree=$tree base=$base_at scope=$scope gates=$((passed + failed)) failed=$failed executed=$executed skipped=$skipped${reason:+ reason=$reason}"
  if [ -n "$result_file" ] && ! echo "$line" > "$result_file"; then
    line="RESULT status=failed target=ci head=$head reason=cannot-write-$result_file" status=failed
  fi
  echo "$line"
  [ "$status" = ok ] && exit 0
  exit 1
}
trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP
die() { echo "ci-local: $1" >&2; reason="${1// /-}"; exit 1; }

cd "$(dirname "${BASH_SOURCE[0]}")/../.." || die "no repository root"
for t in git flock awk sed sort; do command -v "$t" >/dev/null || die "missing tool: $t"; done
gitdir="$(git rev-parse --absolute-git-dir)" || die "not a git checkout"
rm -f "$gitdir/quasar-ci-result" || die "cannot clear the previous result"
result_file="$gitdir/quasar-ci-result"
logs="$gitdir/quasar-ci"
rm -rf "$logs" && mkdir -p "$logs" || die "cannot make $logs"
head="$(git rev-parse --verify HEAD)" || die "no HEAD"

lock="${QUASAR_GATE_LOCK:-/tmp/quasar-heavy-gate.lock}"
for fd in /proc/self/fd/*; do
  [ -e "$lock" ] && [ "$fd" -ef "$lock" ] && die "already inside the gate lock: run make ci without flock"
done

# Everything the gates read: the commit, uncommitted edits, and untracked files.
fingerprint() {
  { git rev-parse HEAD; git status --porcelain --untracked-files=all; git diff HEAD --binary --no-ext-diff
    git ls-files -z --others --exclude-standard | xargs -0 git hash-object --no-filters; } 2>&1 | git hash-object --stdin
}
before="$(fingerprint)"
porcelain="$(git status --porcelain --untracked-files=all)" || die "git status failed"
if [ -z "$porcelain" ]; then tree=clean; else tree=dirty; fi

declare -A area=([go]=true [web]=true [rust]=true [site]=true [deploy]=true [live]=true)
scope=all
case "${ALL:-0}" in
  1) base_at=- ;;
  0)
    base="origin/${BASE:-develop}"
    git rev-parse --verify --quiet "refs/remotes/$base^{commit}" >/dev/null || die "no $base here: git fetch origin, or set BASE"
    merge_base="$(git merge-base "refs/remotes/$base" HEAD)" || die "no merge base with $base"
    base_at="$base@${merge_base:0:12}"
    changed="$({ git diff --name-only --no-renames --ignore-submodules=none -z "$merge_base" HEAD &&
      git diff --name-only --no-renames --ignore-submodules=none -z HEAD &&
      git ls-files -z --others --exclude-standard; } | tr '\0' '\n' | sort -u)" || die "could not list the changed paths"
    areas="$(bash scripts/verify/ci-changed-areas.sh <<<"$changed")" || die "ci-changed-areas.sh failed"
    [ "$(grep -c -E '^(go|web|rust|site|deploy)=(true|false)$' <<<"$areas")" -eq 5 ] || die "ci-changed-areas.sh gave an unusable answer"
    for a in go web rust site deploy; do grep -qx "$a=true" <<<"$areas" || area[$a]=false; done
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
    for a in go web rust site deploy live; do [ "${area[$a]}" = false ] || scope+="${scope:+,}$a"; done
    scope="${scope:-none}"
    ;;
  *) die "ALL must be 0 or 1" ;;
esac
echo "ci-local: $head ($tree) against $base_at, areas: $scope"

run_gate() { # run_gate <name> <suites>
  local name="$1" suites="$2" log="$logs/$1.log" rc=0 start n_exec=- n_skip=- why="" s want got
  if [ "$name" != areas ]; then
    { exec 9>>"$lock"; } 2>/dev/null || { why="cannot open the lock $lock"; rc=1; }
    if [ -z "$why" ] && ! flock -n 9; then echo "ci-local: $name waits for $lock"; flock 9 || { why="flock failed"; rc=1; }; fi
  fi
  start=$SECONDS
  if [ -z "$why" ]; then
    bash scripts/verify/ci-gate.sh "$name" </dev/null >"$log" 2>&1 9>&-
    rc=$?
    [ "$rc" -eq 0 ] || why="exit $rc"
  fi
  exec 9>&-
  if [ "$suites" != - ]; then
    n_exec=0 n_skip=0
    while read -r e s; do n_exec=$((n_exec + e)) n_skip=$((n_skip + s)); done < <(
      sed -nE 's/^ci-count: suite=.* executed=([0-9]+) skipped=([0-9]+) .*/\1 \2/p' "$log")
    # Every suite the gate owes must have been counted, as often as it is listed.
    for s in $(tr ',' '\n' <<<"$suites" | sort -u); do
      want="$(tr ',' '\n' <<<"$suites" | grep -cx -- "$s")"
      got="$(grep -c "^ci-count: suite=$s status=ok " "$log")"
      [ "$got" -ge "$want" ] || why="${why:+$why; }suite $s counted ok $got of $want times"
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
  case "$kind" in gate) ;; *) continue ;; esac
  gates=$((gates + 1))
  case "$when" in
    always) ;;
    go|web|rust|site|deploy|live) [ "${area[$when]}" = true ] || { echo "GATE $(printf %-12s "$name") not needed (no $when change)"; continue; } ;;
    *) die "ci-jobs.txt: unknown condition $when" ;;
  esac
  run_gate "$name" "$suites" </dev/null
done < scripts/verify/ci-jobs.txt
[ "$gates" -gt 0 ] || die "ci-jobs.txt names no gate"
sed -nE 's/^ci-only ([^ ]+) (.*)/CI-ONLY \1: \2/p' scripts/verify/ci-jobs.txt

reason=""
if [ "$failed" -gt 0 ]; then
  reason="gates-failed"
elif [ "$passed" -eq 0 ]; then
  reason=no-gate-ran
elif [ "$(fingerprint)" != "$before" ]; then
  reason="tree-changed-during-the-run"
else
  status=ok
fi

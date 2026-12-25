#!/usr/bin/env bash
# shellcheck shell=bash
#
# scripts/dx/bench_check.sh — the quasar-bench landing gate and review-status read.
#
#   bench_check.sh check  [BASE=<sha>] [WINDOW=impaired] [ARGS='--head <sha> --keys a,b']
#   bench_check.sh status [SPRINT=<slug>] [REPO=accreleus/quasar]
#   make bench-check      [BASE=<sha>] [WINDOW=impaired]
#   make bench-status     [SPRINT=<slug>]
#
# check — `qbench check` from the repo root: judges git HEAD against the nearest
# ancestor commit that has bench runs (or BASE), per scenario that ran at both.
# It posts nothing. It reads the check once, as JSON (--json), and prints it through
# scripts/dx/bench_pairs.py. Exit codes are qbench's own, passed straight through,
# except 6, which is this script's:
#
#   0  clean       nothing crossed its threshold in any scenario run at both commits
#   3  regressed   a scenario is regressed or mixed. A streaming-path change does
#                  not land until each regressed metric is explained or fixed
#                  (the quasar-bench-regressions skill walks it)
#   4  nothing comparable — NOT a pass. HEAD has no runs, no earlier commit has
#                  any, or no scenario ran at both. The landing summary must say so.
#   5  key missing or rejected — run `qbench doctor`
#   6  not like for like — NOT a verdict. The server pairs runs by suite, scenario
#      and host only. On a 0 or 3, a judged pair whose two runs differ in the transport
#      they asked for, in whether they fell back part-way (tag `fallback`, or
#      summary `fb_at_s`), or in clear method (tag `clear`) refuses the verdict.
#      Each such pair is printed with both run ids and the differing fact. Re-run
#      the unlike side, or pass BASE=<sha> for a base made the same way.
#      Also 6, instead of 3, when every regressed metric is one the two runs'
#      metrics_manifest versions measure differently on their transport
#      (docs/session-trace/metric-changes.json). Whenever the versions differ a
#      NOTE lists those metrics, on a 0 too. The commit that bumps the manifest
#      has no base on its own version: judge the listed metrics by hand on that
#      check. Later checks can pass BASE=<a commit benched on the new version>
#   1  any other error (the message names the HTTP status and the server's reason),
#      python3 missing, or JSON that is not the shape a verdict has
#
# `make bench-check` fails on every non-zero exit (make itself then exits 2); the
# RESULT line's `result=` and `rc=` carry which one it was.
#
# status — what is waiting on you when you resume work: with SPRINT, that
# sprint report's review status and unresolved comments (`qbench sprint status`);
# without, the repo's recent sprint reports plus every commit report whose review
# is `changes_requested`. Read-only. Review status is the reviewer's to set,
# never yours.
#
# The server and key resolve the way qbench does: BENCH_URL / BENCH_KEY, else
# ${XDG_CONFIG_HOME:-~/.config}/qbench/{url,key}. No default server. The CLI is an
# installed `qbench`, else scripts/dx/vendor/qbench; QBENCH=<path> overrides.
#
# Exit (status): 0 ok, 1 error, 2 usage, 5 key.

set -uo pipefail

# shellcheck source=scripts/dx/common.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"
set +e   # after common.sh: the gate must reach its own exit-code mapping

VERB="${1:-check}"
REPO="${REPO:-accreleus/quasar}"
dx_require_safe bench-check REPO "$REPO" '^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$' "It is an OWNER/NAME slug."

# No dx_bench_require here: qbench resolves the server and key by the same rules
# and reports a missing one as exit 5 with the next step, which is the contract.
dx_qbench
cd "$DX_ROOT" || dx_guard "bench-$VERB" "cannot cd to the repo root $DX_ROOT"

case "$VERB" in
  check)
    TARGET=bench-check
    args=(check --repo "$REPO")
    if [ -n "${BASE:-}" ]; then
      dx_require_safe "$TARGET" BASE "$BASE" "$DX_RE_REF" "It is a commit sha or ref."
      args+=(--base "$BASE")
    fi
    if [ -n "${WINDOW:-}" ]; then
      dx_require_safe "$TARGET" WINDOW "$WINDOW" '^[A-Za-z0-9_-]+$' \
        "It is a phase window name: impaired, baseline, recovery, observe, settled, …"
      args+=(--window "$WINDOW")
    fi
    dx_env_argv "$TARGET" ARGS
    args+=(${DX_ARGV[@]+"${DX_ARGV[@]}"})

    dx_info "qbench ${args[*]}   (HEAD $(git rev-parse --short=12 HEAD 2>/dev/null || echo '?'))"
    qrc=0
    if ! dx_have python3; then
      dx_fail bench-check "python3 is missing — qbench and the pair check (scripts/dx/bench_pairs.py) both need it"
      printf 'RESULT status=failed target=bench-check repo=%s result=error rc=1\n' "$REPO"
      exit 1
    fi
    out="$(mktemp)"
    "${DX_QBENCH[@]}" "${args[@]}" --json > "$out" || qrc=$?
    # One read: the verdict printed and the pairs judged are the same.
    python3 "$DX_DIR/bench_pairs.py" "$qrc" < "$out"; rc=$?
    rm -f "$out"
    printf '\n'
    case "$rc" in
      0) dx_pass bench-check "clean — quote the verdict text above in the landing summary, with its scope (which scenarios ran at both commits) and n=1"
         result=clean ;;
      3) dx_fail bench-check "REGRESSED — do not land this streaming-path change until each regressed metric is explained (harness mismatch, noise with evidence) or fixed; the quasar-bench-regressions skill walks it"
         result=regressed ;;
      4) printf '%s\n' \
           "WARN bench-check — ======================================================================" \
           "WARN bench-check — NOTHING COMPARABLE. This is NOT a pass. No verdict exists for this change." \
           "WARN bench-check — Post runs for this commit (every run carries --repo $REPO --commit <sha>)," \
           "WARN bench-check — or pass BASE=<sha> — and if you land anyway, the summary MUST say" \
           "WARN bench-check — \"qbench check: nothing comparable\" rather than implying it passed." \
           "WARN bench-check — ======================================================================" >&2
         result=nothing_comparable ;;
      6) dx_fail bench-check "NOT LIKE FOR LIKE — the UNLIKE pairs above compared runs made or measured differently, so those verdicts mean nothing (qbench's own result, rc $qrc, still stands for the other pairs); re-run the unlike side the same way, or pass BASE=<sha>. For a manifest difference, judge the listed metrics by hand: the commit that bumps the manifest has no base on its own version (a later check can pass BASE=<a commit benched on it>)"
         result=unlike ;;
      5) dx_fail bench-check "the bench key is missing or rejected — run \`qbench doctor\`; on a rejected key, ask the operator for one (never retry blindly)"
         result=key ;;
      *) dx_fail bench-check "qbench check failed (rc $rc) — the message above names the HTTP status and the server's reason"
         result=error ;;
    esac
    printf 'RESULT status=%s target=bench-check repo=%s result=%s rc=%d\n' \
      "$([ "$rc" = 0 ] && echo ok || echo failed)" "$REPO" "$result" "$rc"
    exit "$rc"
    ;;
  status)
    TARGET=bench-status
    rc=0
    if [ -n "${SPRINT:-}" ]; then
      dx_require_safe "$TARGET" SPRINT "$SPRINT" '^[A-Za-z0-9._-]+$' "It is a sprint slug such as c15 or 2026-w38."
      "${DX_QBENCH[@]}" sprint status --repo "$REPO" --sprint "$SPRINT" || rc=$?
    else
      dx_info "sprint reports (newest first) — pass SPRINT=<slug> for one report's comments"
      "${DX_QBENCH[@]}" sprint list --repo "$REPO" --limit 10 || rc=$?
      printf '\n'
      dx_info "commit reports waiting on you (review_status=changes_requested)"
      [ "$rc" != 0 ] || "${DX_QBENCH[@]}" report list --repo "$REPO" --review-status changes_requested --limit 20 || rc=$?
    fi
    printf 'RESULT status=%s target=bench-status repo=%s rc=%d\n' \
      "$([ "$rc" = 0 ] && echo ok || echo failed)" "$REPO" "$rc"
    exit "$rc"
    ;;
  *)
    dx_guard bench-check "unknown verb '$VERB' (check|status)"
    ;;
esac

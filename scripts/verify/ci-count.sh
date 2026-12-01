#!/usr/bin/env bash
# ci-count.sh: run one test suite and fail unless its tests really ran.
#
#   scripts/verify/ci-count.sh <suite> <command...>
#
# A filter that matches nothing exits 0 from cargo, go and vitest alike, so an exit code
# alone proves nothing. This runs the command, keeps its own exit code, counts what it
# executed and what it skipped, and checks both against the suite's row in ci-floors.txt.
# It fails on: a failing command, output it cannot count, zero tests, fewer than the floor,
# more skipped than the ceiling, an unknown suite. Its last line is the machine line:
#
#   ci-count: suite=<s> status=ok|FAIL executed=<n> skipped=<n> rc=<n>[: why]
set -uo pipefail   # not -e: the command's exit code is data

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
suite="${1:-}"
executed='?' skipped='?' rc='?'
verdict() { # verdict ok | verdict FAIL <why>
  printf '\nci-count: suite=%s status=%s executed=%s skipped=%s rc=%s%s\n' \
    "${suite:-?}" "$1" "$executed" "$skipped" "$rc" "${2:+: $2}"
  [ "$1" = ok ] && exit 0
  if [ -n "${GITHUB_ACTIONS:-}" ]; then echo "::error title=ci-count $suite::$2"; fi
  if [ "$rc" = '?' ] || [ "$rc" -eq 0 ]; then exit 1; fi
  exit "$rc"
}
[ $# -ge 2 ] || verdict FAIL "usage: ci-count.sh <suite> <command...>"
shift

row="$(awk -v s="$suite" '$1 == s' "$here/ci-floors.txt")" || verdict FAIL "cannot read ci-floors.txt"
[[ "$row" =~ ^[^[:space:]]+[[:space:]]+([a-z-]+)[[:space:]]+(=?)([1-9][0-9]*)[[:space:]]+([0-9]+)[[:space:]]*$ ]] ||
  verdict FAIL "ci-floors.txt has no single well-formed row for $suite"
parser="${BASH_REMATCH[1]}" exact="${BASH_REMATCH[2]}" min="${BASH_REMATCH[3]}" max="${BASH_REMATCH[4]}"

log="$(mktemp)" || verdict FAIL "mktemp failed"
trap 'rm -f "$log"' EXIT
"$@" 2>&1 | tee "$log"
rc="${PIPESTATUS[0]}"

# Each parser prints "<executed> <skipped>", or nothing when the output is not what it expects.
export LC_ALL=C
plain() { sed $'s/\x1b\\[[0-9;]*[A-Za-z]//g' "$log" | tr -d '\000\r'; }
# A cargo result with tests filtered out is a narrowed run, or a test re-running its own binary
# for one case: neither counts. `cargo-filtered` is for the suites that filter by design.
cargo() {
  plain | awk -v all="$1" '
    /^test result: (ok|FAILED)\. [0-9]+ passed; [0-9]+ failed; [0-9]+ ignored; [0-9]+ measured; [0-9]+ filtered out/ {
      if (!all && $12 > 0) next
      n++; e += $4 + $6; s += $8
    }
    END { if (n) print e, s }'
}
case "$parser" in
  cargo) counts="$(cargo 0)" ;;
  cargo-filtered) counts="$(cargo 1)" ;;
  go) counts="$(plain | awk '/^go-test-parallel: tests: [0-9]+ executed, [0-9]+ skipped$/ { n++; e = $3; s = $5 } END { if (n == 1) print e, s }')" ;;
  go-v) counts="$(plain | awk '/^ *--- (PASS|FAIL): / { n++; e++ } /^ *--- SKIP: / { n++; s++ } END { if (n) print e + 0, s + 0 }')" ;;
  vitest) counts="$(plain | awk '
    /^ *Tests  .*\([0-9]+\) *$/ { n++; line = $0 }
    END {
      if (n != 1) exit
      sub(/^ *Tests +/, "", line); sub(/ *\([0-9]+\) *$/, "", line)
      k = split(line, part, / *\| */)
      for (i = 1; i <= k; i++) {
        split(part[i], w, " ")
        if (w[1] !~ /^[0-9]+$/) exit
        if (w[2] == "passed" || w[2] == "failed" || w[2] == "expected") e += w[1]
        else if (w[2] == "skipped" || w[2] == "todo") s += w[1]
        else exit
      }
      print e + 0, s + 0
    }')" ;;
  node) counts="$(plain | awk '
    /^(#|ℹ) (pass|fail|skipped|todo) [0-9]+$/ { c[$2]++; v[$2] = $3 }
    END { if (c["pass"] == 1 && c["fail"] == 1 && c["skipped"] == 1 && c["todo"] == 1) print v["pass"] + v["fail"], v["skipped"] + v["todo"] }')" ;;
  engines) counts="$(plain | awk '
    /^RESULT engine-suite: [0-9]+ passed, [0-9]+ skipped, [0-9]+ known, [0-9]+ failed/ { n++; e = $3 + $7 + $9; s = $5 }
    END { if (n == 1) print e, s }')" ;;
  lint) counts="$(plain | awk '/^lint: [0-9]+ check\(s\), [0-9]+ failed$/ { n++; e = $2 } END { if (n == 1) print e, 0 }')" ;;
  *) verdict FAIL "ci-floors.txt: unknown parser $parser" ;;
esac
[[ "$counts" =~ ^([0-9]+)\ ([0-9]+)$ ]] || counts=""
[ -z "$counts" ] || { executed="${counts% *}" skipped="${counts#* }"; }

[ "$rc" -eq 0 ] || verdict FAIL "the command failed"
[ -n "$counts" ] || verdict FAIL "could not count the tests in its output"
[ "$executed" -gt 0 ] || verdict FAIL "it executed zero tests"
[ "$executed" -ge "$min" ] || verdict FAIL "executed $executed, under the floor of $min (ci-floors.txt)"
[ -z "$exact" ] || [ "$executed" -eq "$min" ] || verdict FAIL "executed $executed, not exactly $min (ci-floors.txt)"
[ "$skipped" -le "$max" ] || verdict FAIL "skipped $skipped, over the ceiling of $max (ci-floors.txt)"
verdict ok

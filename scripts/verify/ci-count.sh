#!/usr/bin/env bash
# ci-count.sh: run one test suite and fail unless its tests really ran.
#
#   scripts/verify/ci-count.sh <suite> <command...>
#
# A filter that matches nothing exits 0 from cargo, go and vitest alike, so an exit code alone
# proves nothing. This runs the command, keeps its own exit code, and checks how many tests it
# executed and skipped against the suite's row in ci-floors.txt. The numbers come from a report
# the runner writes (vitest JSON, node JUnit read as XML elements, go test -json, a file the
# script under test fills), not from what tests print. Two runners have none: cargo, whose totals must agree with
# each test binary cargo says it runs, and the engine suite, whose total must agree with its
# cases. A test that prints those lines itself can still forge them.
#
# With CI_COUNTS set, the verdict is also appended to that file (relative to the repository):
# `<suite> ok|FAIL <executed> <skipped>`. `make ci` reads that, never the log.
#
# cargo counts a test that returned early as passed, so one that cannot run here says so
# (node-agent/src/test_skip.rs) and this lists them by reason, also in the GitHub job summary.
set -uo pipefail   # not -e: the command's exit code is data

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
suite="${1:-}" out="${CI_COUNTS:-}"
unset CI_COUNTS CI_REPORT   # a test must not inherit them
executed='?' skipped='?' rc='?'
verdict() { # verdict ok | verdict FAIL <why>
  if [ -n "$out" ] && ! echo "$suite $1 $executed $skipped" >> "$here/../../$out"; then
    set -- FAIL "cannot write $out"
  fi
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
kind="${BASH_REMATCH[1]}" exact="${BASH_REMATCH[2]}" min="${BASH_REMATCH[3]}" max="${BASH_REMATCH[4]}"

work="$(mktemp -d)" || verdict FAIL "mktemp failed"
trap 'rm -rf "$work"' EXIT
log="$work/log" report="$work/report"
case "$kind" in
  vitest) set -- "$@" --reporter=default ${GITHUB_ACTIONS:+--reporter=github-actions} --reporter=json --outputFile.json="$report" ;;
  node) export NODE_OPTIONS="--test-reporter=spec --test-reporter-destination=stdout --test-reporter=junit --test-reporter-destination=$report" ;;
  file) export CI_REPORT="$report" ;;
  go|cargo|cargo-filtered|engines) ;;
  *) verdict FAIL "ci-floors.txt: unknown kind $kind" ;;
esac
"$@" 2>&1 | tee "$log"
pipe=("${PIPESTATUS[@]}")
rc="${pipe[0]}"
unset NODE_OPTIONS

# Each prints "<executed> <skipped>", "contradiction", or nothing it can make sense of.
plain() { sed $'s/\x1b\\[[0-9;]*[A-Za-z]//g' "$log" | tr -d '\000\r'; }
cargo() { # every binary cargo runs has one result, for as many tests as it announced
  plain | LC_ALL=C awk -v all="$1" '
    function done() { if (n && results != want) bad = 1 }
    /^ +(Running .*\(.*\)|Doc-tests .*)$/ {
      done(); n++; results = 0; announced = ""
      want = !/ tests\/engine_suite\/main\.rs /   # the one test with its own harness (the engines suite counts it)
    }
    /^running [0-9]+ tests?$/ && announced == "" { announced = $2 }
    /^test result: (ok|FAILED)\. [0-9]+ passed; [0-9]+ failed; [0-9]+ ignored; [0-9]+ measured; [0-9]+ filtered out/ {
      # Filtered: a narrowed run, or a test re-running its own binary for one case. Neither counts.
      if (!all && $12 > 0) next
      results++; e += $4; s += $8
      if ($4 + $8 + $10 != announced) bad = 1   # a failed test is not accounted for either
    }
    END { done(); if (!n) exit; if (bad) print "contradiction"; else print e, s }'
}
self_skips() { # the tests that said `SELF-SKIP <test>: <why>`, by what would run them, then by why
  plain | grep -ao 'SELF-SKIP .*' | sort -u | LC_ALL=C awk '
    { sub(/^SELF-SKIP /, ""); at = index($0, ": "); if (!at) next
      test = substr($0, 1, at - 1); why = substr($0, at + 2)
      kind = why ~ /^needs the toolchain image: / ? 1 : why ~ /^needs a GPU: / ? 2 : 3
      sub(/^needs (the toolchain image|a GPU): /, "", why)
      if (!(test in seen)) { seen[test]; n++ }
      if (!((kind, why) in tests)) { order[++m] = why; kinds[m] = kind }
      tests[kind, why] = tests[kind, why] "\n      " test; c[kind, why]++ }
    END { if (!n) exit
      print "self-skipped=" n ": these tests did not run here (or not in full), and cargo counts them as passed"
      head[1] = "Need an element the live gate has; run: bash scripts/verify/ci-gate.sh live (a gate of make ci)"
      head[2] = "Need a GPU or other hardware: no hosted job runs these"
      head[3] = "Cannot run as this user or on this machine"
      for (k = 1; k <= 3; k++) for (i = 1; i <= m; i++) if (kinds[i] == k) {
        if (head[k] != "") { print "  " head[k]; head[k] = "" }
        print "    " c[k, order[i]] " because " order[i] ":" tests[k, order[i]] } }'
}
if [[ "$kind" == cargo* ]]; then
  said="$(self_skips)"
  [ -z "$said" ] || printf '\nci-count: suite=%s %s\n' "$suite" "$said"
  [ -z "$said" ] || [ -z "${GITHUB_STEP_SUMMARY:-}" ] ||
    printf '%s\n' "### $suite" '<pre>' "$said" '</pre>' >> "$GITHUB_STEP_SUMMARY"
fi
counts=""
case "$kind" in
  cargo) counts="$(cargo 0)" ;;
  cargo-filtered) counts="$(cargo 1)" ;;
  file) counts="$(cat "$report" 2>/dev/null)" ;;
  go) counts="$(python3 "$here/ci-go-json.py" "$log" "$report" >&2 && cat "$report" || echo contradiction)" ;;
  vitest) counts="$(node -e '
    const r = JSON.parse(require("fs").readFileSync(process.argv[1], "utf8")), c = {};
    for (const f of r.testResults) for (const t of f.assertionResults) c[t.status] = (c[t.status] || 0) + 1;
    const all = Object.values(c).reduce((a, b) => a + b, 0), passed = c.passed || 0;
    const agree = r.success && !c.failed && all === r.numTotalTests && passed === r.numPassedTests;
    console.log(agree ? `${passed} ${all - passed}` : "contradiction");' "$report")" ;;
  node) [ ! -e "$report" ] || counts="$(python3 -c '
import sys, xml.etree.ElementTree as ET
try:
    root = ET.parse(sys.argv[1], ET.XMLParser(target=ET.TreeBuilder(insert_comments=True))).getroot()
except ET.ParseError:
    sys.exit(print("malformed"))
cases = list(root.iter("testcase"))
skipped = sum(1 for c in cases if c.find("skipped") is not None)
failed = any(c.find("failure") is not None for c in cases)
# The runner'"'"'s own totals close the report, as its last eight comments: a parent test that
# skipped the rest of its subtests shows only there. Comments anywhere else are test words.
keys = ["tests", "suites", "pass", "fail", "cancelled", "skipped", "todo", "duration_ms"]
tail = [(c.text or "").split() for c in list(root)[-8:] if c.tag is ET.Comment]
tot = {w[0]: float(w[1]) for w in tail if len(w) == 2 and w[1].replace(".", "", 1).isdigit()}
if failed or list(tot) != keys or tot["fail"] or tot["cancelled"]:
    print("contradiction")
elif tot["skipped"] + tot["todo"] != skipped or tot["pass"] < len(cases) - skipped:
    print(f"disagree:it says pass {tot['"'"'pass'"'"']:.0f}, skipped {tot['"'"'skipped'"'"'] + tot['"'"'todo'"'"']:.0f}; its report has {len(cases) - skipped} run, {skipped} skipped")
else:
    print(f"{len(cases) - skipped} {skipped}")' "$report")" ;;
  engines) counts="$(plain | awk '
    $1 == "engine-suite" && $4 ~ /^(PASS|SKIP|KNOWN|FAIL)$/ { c[$4]++ }
    /^RESULT engine-suite: [0-9]+ passed, [0-9]+ skipped, [0-9]+ known, [0-9]+ failed/ { n++; p = $3; s = $5; k = $7; f = $9 }
    END { if (n) print (n == 1 && !f && p == c["PASS"] + 0 && s == c["SKIP"] + 0 && k == c["KNOWN"] + 0 ? p + k " " s : "contradiction") }')" ;;
esac
[[ "$counts" =~ ^[0-9]+\ [0-9]+$ ]] && executed="${counts% *}" skipped="${counts#* }"

[ "$rc" -eq 0 ] || verdict FAIL "the command failed"
[ "${pipe[1]}" -eq 0 ] || verdict FAIL "could not capture its output"
[ "$counts" != contradiction ] || verdict FAIL "its test counts contradict themselves"
[ "$counts" != malformed ] || verdict FAIL "its report is malformed"
[ "${counts%%:*}" != disagree ] || verdict FAIL "the runner's own totals disagree with its report (${counts#disagree:})"
[ "$executed" != '?' ] || verdict FAIL "could not count its tests"
[ "$executed" -gt 0 ] || verdict FAIL "it executed zero tests"
[ "$executed" -ge "$min" ] || verdict FAIL "executed $executed, under the floor of $min (ci-floors.txt)"
[ -z "$exact" ] || [ "$executed" -eq "$min" ] || verdict FAIL "executed $executed, not exactly $min (ci-floors.txt)"
[ "$skipped" -le "$max" ] || verdict FAIL "skipped $skipped, over the ceiling of $max (ci-floors.txt)"
verdict ok

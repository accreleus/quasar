#!/usr/bin/env bash
# Planted-bad tests for `make ci`: each guard against its own message, on copies with stubs.
# Seconds, no docker, no toolchain.
set -euo pipefail
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fail() { echo "ci-local test: $*" >&2; exit 1; }
# Planted failures must not raise annotations on a green CI run.
unset GITHUB_ACTIONS GITHUB_STEP_SUMMARY GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE CI_COUNTS CI_REPORT
cases=0
expect() { # expect <exit> <text it must print> <command...>
  local want="$1" text="$2" out rc=0
  shift 2
  out="$("$@" 2>&1)" || rc=$?
  [ "$rc" -eq "$want" ] || fail "[$*] exit $rc, want $want: $out"
  grep -qF -- "$text" <<<"$out" || fail "[$*] missing '$text' in: $out"
  cases=$((cases + 1))
}
stub() { mkdir -p "$(dirname "$1")"; printf '#!/usr/bin/env bash\n%s\n' "$2" > "$1"; chmod +x "$1"; }

# ── ci-count.sh ──────────────────────────────────────────────────────────────
v="$work/count/scripts/verify"
mkdir -p "$v"
cp "$repo"/scripts/verify/{ci-count.sh,ci-go-json.py} "$v/"
cat > "$v/ci-floors.txt" <<'T'
# suite kind min max
c    cargo          5 2
cf   cargo-filtered 2 0
v    vitest         5 1
n    node           5 0
np   node           1 0
g    go             2 1
e    engines        5 3
f    file           5 0
x    file           =5 0
zero cargo          0 0
bad  nope           1 1
dup  cargo          1 1
dup  cargo          1 1
T
count() { bash "$v/ci-count.sh" "$@"; }
# tell <suite> <exit> <output> [report]: the command prints <output>, and the runner writes
# <report> where ci-count.sh asked for one.
stub "$work/cmd" 'cat "$0.out"; report="${CI_REPORT:-}"
for a in "$@" ${NODE_OPTIONS:-}; do case "$a" in *outputFile.json=*|*destination=/*) report="${a#*=}" ;; esac; done
[ -z "$report" ] || [ ! -e "$0.report" ] || cp "$0.report" "$report"
exit "$1"'
tell() {
  printf '%s\n' "$3" > "$work/cmd.out"; rm -f "$work/cmd.report"
  [ $# -lt 4 ] || printf '%s\n' "$4" > "$work/cmd.report"
  count "$1" "$work/cmd" "$2"
}
ok() { expect 0 "ci-count: suite=$1 status=ok executed=$2 skipped=$3 rc=0" tell "$1" 0 "${@:4}"; }
no() { expect 1 "ci-count: suite=$1 status=FAIL executed=$2 skipped=$3 rc=0: $4" tell "$1" 0 "${@:5}"; }
contradiction() { no "$1" '?' '?' "its test counts contradict themselves" "${@:2}"; }
res() { echo "test result: ${5:-ok}. $1 passed; $2 failed; $3 ignored; 0 measured; $4 filtered out; finished in 0.01s"; }
bin() { printf '     Running unittests src/lib.rs (target/debug/%s)\n\nrunning %s tests\n%s\n' "$RANDOM" "$1" "$(res "${@:2}")"; }

ok c 7 2 "$(bin 5 4 0 1 0)"$'\n'"$(bin 4 3 0 1 0)"
ok c 5 0 "$(bin 5 5 0 0 0)"$'\n'"   Doc-tests quasar"$'\n\n'"running 0 tests"$'\n'"$(res 0 0 0 0)"
ok c 5 0 "$(printf '\e[1m     Running\e[0m tests/a.rs (x)\nrunning 5 tests\nrunning 1 test\n%s\n%s' "$(res 1 0 0 4)" "$(res 5 0 0 0)")"   # a test re-running its own binary
own="     Running tests/engine_suite/main.rs (x)"$'\n'"engine-suite: tables checked; no engine targeted"
ok c 5 0 "$own"$'\n'"$(bin 5 5 0 0 0)"                                 # the one binary without libtest
contradiction c "$own"$'\n'"$(res 5 0 0 0)"                          # and it owes no result
no c 0 0 "it executed zero tests" "$(bin 0 0 0 0 0)"
contradiction c "$(bin 0 0 0 0 3122)"                                 # a filter that matches nothing
contradiction c "$(bin 40 40 0 0 3082)"                               # -- --ignored
contradiction c "$(bin 0 0 0 0 0)"$'\n'"$(res 3500 0 0 0)"            # a total a test printed
contradiction c "$(bin 9 5 0 0 0)"                                    # fewer results than announced
contradiction c "     Running tests/a.rs (x)"                         # a binary without a result
contradiction c "$(bin 9 8 1 0 0 FAILED)"                             # failures, but exit 0
no c '?' '?' "could not count its tests" "$(res 9 0 0 0)"             # no binary ran
no c 4 0 "executed 4, under the floor of 5" "$(bin 4 4 0 0 0)"
no c 9 3 "skipped 3, over the ceiling of 2" "$(bin 12 9 0 3 0)"
expect 7 "status=FAIL executed=9 skipped=0 rc=7: the command failed" tell c 7 "$(bin 9 9 0 0 0)"   # green-looking output
expect 127 "rc=127: the command failed" count c no-such-tool-here
# Tests that returned early are named by what would run them and why, on the log and in the
# GitHub job summary (#1785). Only the first group is what the live gate runs.
said="self-skipped=4: these tests did not run here (or not in full), and cargo counts them as passed
  Need an element the live gate has; run: bash scripts/verify/ci-gate.sh live (a gate of make ci)
    2 because no \"b\":
      m::one
      m::two
  Need a GPU or other hardware: no hosted job runs these
    1 because no device: x:
      m::gpu
  Cannot run as this user or on this machine
    2 because root:
      m::root
      m::two"
selfskip="$(printf '%s\n' 'test m::two ... SELF-SKIP m::two: needs the toolchain image: no "b"' ok \
  'SELF-SKIP m::one: needs the toolchain image: no "b"' 'SELF-SKIP m::one: needs the toolchain image: no "b"' \
  'SELF-SKIP m::two: root' 'SELF-SKIP m::root: root' 'SELF-SKIP m::gpu: needs a GPU: no device: x' \
  "$(bin 9 9 0 0 0)")"
out="$(GITHUB_STEP_SUMMARY="$work/summary" tell c 0 "$selfskip")" || fail "self-skips changed the verdict: $out"
for where in "$out" "$(cat "$work/summary")"; do
  [[ "$where" == *"$said"* ]] || fail "self-skips are not named: $where"
done
[[ "$out" == *"status=ok executed=9 skipped=0"* ]] || fail "self-skips changed the counts: $out"
[[ "$(tell c 0 "$(bin 9 9 0 0 0)")" != *self-skipped* ]] || fail "self-skips named where there are none"
[[ "$(tell c 0 "SELF-SKIP m::gpu: needs a GPU: no device"$'\n'"$(bin 9 9 0 0 0)")" != *ci-gate.sh* ]] ||
  fail "the live gate is offered for a test that needs a GPU"
cases=$((cases + 1))
stub "$work/tee/tee" 'cat; exit 1'
printf '%s\n' "$(bin 9 9 0 0 0)" > "$work/cmd.out"
expect 1 "could not capture its output" env PATH="$work/tee:$PATH" bash "$v/ci-count.sh" c "$work/cmd" 0
ok cf 3 0 "$(bin 3 3 0 0 3000)"
no cf 0 0 "it executed zero tests" "$(bin 0 0 0 0 3000)"
contradiction cf "$(bin 3 3 0 0 3000)"$'\n'"$(res 90 0 0 5)"
vit() { # vit <success> <total> <passed> <failed> <pending>: a vitest JSON report
  local t="" i
  for ((i = 0; i < $3; i++)); do t+='{"status":"passed"},'; done
  for ((i = 0; i < $4; i++)); do t+='{"status":"failed"},'; done
  for ((i = 0; i < $5; i++)); do t+='{"status":"pending"},'; done
  echo "{\"success\":$1,\"numTotalTests\":$2,\"numPassedTests\":$3,\"testResults\":[{\"assertionResults\":[${t%,}]}]}"
}
ok v 6 1 "" "$(vit true 7 6 0 1)"
no v 0 1 "it executed zero tests" "      Tests  2300 passed (2300)" "$(vit true 1 0 0 1)"   # vitest -t <nothing>, and a forged summary
no v '?' '?' "could not count its tests" "      Tests  2300 passed (2300)"
contradiction v "" "$(vit true 2300 6 0 0)"
contradiction v "" "$(vit true 7 6 1 0)"
contradiction v "" "$(vit false 6 6 0 0)"
junit() { # junit <testcases> <skipped> <tests in the summary> [inside the first testcase]: node's shape
  local i
  echo '<testsuites>'
  for ((i = 0; i < $1; i++)); do
    echo '  <testcase name="t" time="0.1">'
    [ "$i" -ge "$2" ] || echo '    <skipped type="skipped"/>'
    [ "$i" -gt 0 ] || echo "    ${4:-}"
    echo '  </testcase>'
  done
  printf '  <!-- %s -->\n' "tests $3" "suites 0" "pass $(($1 - $2))" "fail 0" "cancelled 0" "skipped $2" "todo 0" "duration_ms 7.5"
  echo '</testsuites>'
}
ok n 6 0 "" "$(junit 6 0 6)"
ok n 6 0 "" "$(junit 6 0 6 '<!-- tests 5 --><!-- checking <failure> XML --><!-- pass 3 -->')"   # a test's own words count for nothing
# Node's own output for a parent test that runs one subtest, then skips the rest (t.skip): the
# report has a passing child and no skipped case; only the runner's totals show the skip.
parent='<testsuites>
	<testcase name="flat" time="0.1" classname="test"/>
	<testsuite name="parent" time="0.1" disabled="0" errors="0" tests="1" failures="0" skipped="0">
		<testcase name="child" time="0.1" classname="test"/>
	</testsuite>
	<!-- tests exercised the fallback -->
	<!-- tests 3 --><!-- suites 0 --><!-- pass 2 --><!-- fail 0 --><!-- cancelled 0 --><!-- skipped 1 --><!-- todo 0 --><!-- duration_ms 70.1 -->
</testsuites>'
no np '?' '?' "the runner's own totals disagree with its report (it says pass 2, skipped 1; its report has 2 run, 0 skipped)" "" "$parent"
ok np 2 0 "" "${parent/skipped 1/skipped 0}"                                # an honest parent: pass counts it too
contradiction n "" "$(junit 6 0 6 | grep -v duration_ms)"                  # no totals from the runner
contradiction n "" "$(junit 6 0 6 | sed 's/fail 0/fail 1/')"
no n '?' '?' "its report is malformed" "" "$(junit 6 0 6 | grep -v '</testcase>')"
no n 0 0 "it executed zero tests" "# pass 55" "$(junit 0 0 0)"
no n 5 1 "skipped 1, over the ceiling of 0" "" "$(junit 6 1 6)"
no n '?' '?' "could not count its tests" "# pass 55"
ok n 6 0 "" "$(junit 6 0 60)"                                   # nor does the runner's summary comment
contradiction n "" "$(junit 6 0 6 '<failure type="x"/>')"
ok f 5 0 "" "5 0"
ok x 5 0 "" "5 0"
no f '?' '?' "could not count its tests" "go-test-parallel: tests: 3400 executed, 0 skipped"
no x 4 0 "executed 4, under the floor of 5" "" "4 0"
no x 6 0 "executed 6, not exactly 5" "" "6 0"
case_lines() { for ((i = 0; i < $1; i++)); do echo "engine-suite docker-rootful  restart  $2  why"; done; }
ok e 10 3 "$(case_lines 10 PASS; case_lines 3 SKIP)
RESULT engine-suite: 10 passed, 3 skipped, 0 known, 0 failed (targets: x)"
for cases_of in "0 3 0" "10 0 0" "10 3 1"; do
  read -r np ns nk <<<"$cases_of"
  contradiction e "$(case_lines "$np" PASS; case_lines "$ns" SKIP; case_lines "$nk" KNOWN)
RESULT engine-suite: 10 passed, 3 skipped, 0 known, 0 failed (targets: x)"
done
contradiction e "$(case_lines 9 PASS; case_lines 1 FAIL)
RESULT engine-suite: 9 passed, 0 skipped, 0 known, 1 failed (targets: x)"
no e 6 4 "skipped 4, over the ceiling of 3" "$(case_lines 6 PASS; case_lines 4 SKIP)
RESULT engine-suite: 6 passed, 4 skipped, 0 known, 0 failed (targets: x)"
ev() { printf '{"Action":"%s","Package":"p"%s%s}\n' "$1" "${2:+,\"Test\":\"$2\"}" "${3:+,\"Output\":\"$3\"}"; }
run() { ev run "$1"; ev "$2" "$1"; }
ok g 2 1 "$(run A pass; run B skip; run B/x pass; ev output '' 'PASS\n'; ev pass)"
contradiction g "$(ev pass A; run B pass; run C pass; ev pass)"       # a result without a start
contradiction g "$(ev run A; run B pass; run C pass; ev pass)"        # a start without a result
contradiction g "$(run A pass; run A pass; ev pass)"                  # started twice
contradiction g "$(run A fail; run B pass; ev pass)"                  # a failed test in a passing package
contradiction g "$(run A pass; run B pass)"                           # no package result
contradiction g "$(run A pass; run B pass; ev pass; ev fail)"           # a package reported twice
expect 1 "ci-go-json: contradiction: package p reported twice" tell g 0 "$(run A pass; run B pass; ev pass; ev pass)"
expect 1 "ci-go-json: contradiction: package p ran no tests" tell g 0 "$(ev output '' 'testing: warning: no tests to run\n'; ev pass)"
ok g 2 0 "$(run A pass; run B pass; ev pass; printf '{"Action":"skip","Package":"q"}\n')"   # a package with no test files
{ run A pass; ev output A 'a log\n'; run C fail; ev output C 'c log\n'; ev fail; echo 'not json'; } > "$work/go.json"
[ "$(python3 "$v/ci-go-json.py" "$work/go.json" "$work/go.counts")" = $'c log\nnot json' ] || fail "ci-go-json.py: wrong text"
expect 1 "ci-floors.txt has no single well-formed row for unknown" count unknown true
expect 1 "no single well-formed row for zero" count zero true
expect 1 "no single well-formed row for dup" count dup true
expect 1 "unknown kind nope" count bad true
expect 1 "usage: ci-count.sh" count c
CI_COUNTS=counts ok f 5 0 "ci-count: suite=f status=ok executed=9000 skipped=0 rc=0" "5 0"
CI_COUNTS=counts no f 0 0 "it executed zero tests" "" "0 0"
[ "$(cat "$work/count/counts")" = $'f ok 5 0\nf FAIL 0 0' ] || fail "CI_COUNTS: $(cat "$work/count/counts")"
CI_COUNTS=none/counts expect 1 "cannot write none/counts" tell f 0 "" "5 0"
# shellcheck disable=SC2016  # expanded by the stub's own shell
CI_COUNTS=counts expect 1 "inherited: -" count f sh -c 'echo "inherited: ${CI_COUNTS:-}-"'
rm "$v/ci-floors.txt"
expect 1 "cannot read ci-floors.txt" count c true

# ── go-test-parallel.sh: every worker's end is accounted for ─────────────────
gtp="$work/gtp" bin="$work/gtp/bin"
mkdir -p "$gtp/scripts/verify" "$gtp/control-plane"
cp "$repo"/scripts/verify/{go-test-parallel.sh,ci-go-json.py} "$gtp/scripts/verify/"
stub "$bin/psql" 'exit 0'
gostub() { stub "$bin/go" 'case "$*" in
  list*) printf "1 0 x/control-plane/%s\n" a b ;;
  *"-run ^\$"*) ;;                              # the pre-build: no test runs
  *) p="${*: -1}" R="${R:-pass}"
     [ "$R" != other ] || { p=elsewhere R=pass; }
     [ "$R" != nameless ] || { printf "{\"Action\":\"run\",\"Test\":\"T\"}\n{\"Action\":\"pass\",\"Test\":\"T\"}\n{\"Action\":\"pass\"}\n"; exit 0; }
     [ "$R" = skip ] && { printf "{\"Action\":\"skip\",\"Package\":\"%s\"}\n" "$p"; exit 0; }
     [ "$R" = none ] || printf "{\"Action\":\"run\",\"Package\":\"%s\",\"Test\":\"T\"}\n{\"Action\":\"%s\",\"Package\":\"%s\",\"Test\":\"T\"}\n" "$p" "$R" "$p"
     printf "{\"Action\":\"%s\",\"Package\":\"%s\"}\n" "${R/none/pass}" "$p"; [ "$R" != fail ] ;;
esac'; }
gostub
gtp() { env "$@" PATH="$bin:$PATH" TEST_DATABASE_URL=postgres://u@h/d CI_REPORT="$gtp/report" bash "$gtp/scripts/verify/go-test-parallel.sh" -j 2; }
expect 0 "go-test-parallel: tests: 2 executed, 0 skipped" gtp
[ "$(cat "$gtp/report")" = "2 0" ] || fail "go report: $(cat "$gtp/report")"
expect 1 "go-test-parallel: FAILED packages:" gtp R=fail
expect 1 "package x/control-plane/a ran no tests" gtp R=none
expect 1 "package x/control-plane/a ran no tests" gtp R=skip               # [no test files] under other flags
expect 1 "a report for another package: elsewhere" gtp R=other
expect 2 "go-test-parallel: GOFLAGS carries a flag not allowed here: -skip=^TestOne$" env GOFLAGS="-mod=mod -skip=^TestOne$" PATH="$bin:$PATH" TEST_DATABASE_URL=postgres://u@h/d bash "$gtp/scripts/verify/go-test-parallel.sh"
expect 1 "an event without a package" gtp R=nameless
for flag in -count=2 -test.count=2 -tags=integration -shuffle=on -run; do
  expect 2 "go-test-parallel: go test flag not allowed here: ${flag%%=*}" env PATH="$bin:$PATH" TEST_DATABASE_URL=postgres://u@h/d bash "$gtp/scripts/verify/go-test-parallel.sh" "$flag"
done
expect 0 "go-test-parallel: tests: 2 executed" env PATH="$bin:$PATH" TEST_DATABASE_URL=postgres://u@h/d bash "$gtp/scripts/verify/go-test-parallel.sh" -j 2 -count=1 -v -run T
stub "$bin/flock" 'kill -9 $PPID'
expect 1 "go-test-parallel: did not finish exactly once:" gtp R=fail
expect 1 "go-test-parallel: did not finish exactly once:" gtp
rm "$bin/flock"
stub "$bin/xargs" 'head -n 1 | /usr/bin/xargs "$@"'
expect 1 "go-test-parallel: did not finish exactly once:" gtp
stub "$bin/xargs" '/usr/bin/xargs "$@"; exit 123'
expect 1 "go-test-parallel: a worker failed (xargs exit 123)" gtp
rm "$bin/xargs"
stub "$bin/python3" 'echo broken; exit 3'
expect 1 "go-test-parallel: FAILED packages:" gtp

# ── ci-gate.sh and ci-agent-live.sh ──────────────────────────────────────────
mkdir "$work/path"
for t in bash dirname; do ln -s "$(command -v "$t")" "$work/path/$t"; done
for g in lint go-tests compose web-webgpu engines live; do
  expect 1 "ci-gate $g: missing tool: docker" env PATH="$work/path" bash "$repo/scripts/verify/ci-gate.sh" "$g"
done
stub "$work/path/docker" 'exit 1'
expect 1 "ci-gate node-agent: missing image: quasar-devtools:local" env PATH="$work/path" bash "$repo/scripts/verify/ci-gate.sh" node-agent
expect 1 "ci-gate nope: unknown gate" bash "$repo/scripts/verify/ci-gate.sh" nope
live() { PATH="$work/bin:$PATH" bash "$repo/scripts/verify/ci-agent-live.sh" "$@"; }
image() { stub "$work/bin/docker" "$1"; }
three='echo "test webtransport::a_session_runs_from_hello_through_decodable_frames_to_a_clean_close ... ok"
echo "test webtransport::input_arrives_by_datagram_and_control_stream_only_after_hello_ack ... ok"
echo "test webtransport::a_client_that_falls_back_leaves_no_client_no_held_key_and_a_live_session ... ok"'
image 'echo "the suite ran"; exit 9'
for c in live webtransport; do expect 9 "the suite ran" live "$c" img; done
image 'exit 0'; expect 1 "missing or failed: a_session_runs" live webtransport img
image "$three"; expect 0 "a_client_that_falls_back" live webtransport img
image 'echo 1.0'; expect 1 "is not the GStreamer deploy/pins.env pins" live check-image img
image 'exit 1'; expect 1 "Could not read the base image" live image

# ── ci-rust.sh ───────────────────────────────────────────────────────────────
rust() { PATH="$work/bin:$PATH" bash "$repo/scripts/verify/ci-rust.sh" "$@"; }
image 'echo "docker $*"; exit 9'
expect 0 "$repo/node-agent" rust run pwd                              # no container: right here
expect 9 "docker exec -u ci " env QUASAR_RUST_CONTAINER=c PATH="$work/bin:$PATH" \
  bash "$repo/scripts/verify/ci-rust.sh" run cargo test
expect 2 "QUASAR_RUST_CONTAINER must name the container" rust start img
expect 9 "-v /dev/input:/dev/input" rust uinput img
image '[ "$1" != exec ] || { cat > "$0.stdin"; exit 9; }'             # the preparation fails
expect 9 "" env QUASAR_RUST_CONTAINER=c PATH="$work/bin:$PATH" bash "$repo/scripts/verify/ci-rust.sh" start img
grep -q '^for element in interpipesink waylanddisplaysrc; do$' "$work/bin/docker.stdin" || fail "ci-rust.sh sent no preparation"
d="$work/prune/node-agent/target/debug"
mkdir -p "$work/prune/scripts/verify" "$d"/{incremental,deps,.fingerprint/quasar-a,.fingerprint/serde-b,build}
cp "$repo/scripts/verify/ci-cargo-prune.sh" "$work/prune/scripts/verify/"
touch "$d"/{quasar,deps/libserde.rlib,deps/libquasar.rlib}
for f in "$d"/deps/{a_test,libm.so}; do stub "$f" :; done
expect 0 "" bash "$work/prune/scripts/verify/ci-cargo-prune.sh"
[ "$(cd "$d" && find . -mindepth 1 | LC_ALL=C sort | tr '\n' ' ')" = "./.fingerprint ./.fingerprint/serde-b ./build ./deps ./deps/libm.so ./deps/libserde.rlib " ] ||
  fail "ci-cargo-prune.sh left: $(cd "$d" && find . -mindepth 1)"

# ── ci-local.sh ──────────────────────────────────────────────────────────────
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid
export GIT_CONFIG_GLOBAL="$work/gitconfig" QUASAR_GATE_LOCK="$work/gate.lock"
git config --file "$GIT_CONFIG_GLOBAL" protocol.file.allow always
unset ALL BASE
git init -q -b main "$work/sub"; echo a > "$work/sub/openapi.yaml"
git -C "$work/sub" add -A; git -C "$work/sub" commit -qm sub
r="$work/repo"
mkdir -p "$r/scripts/verify" "$r/.github/workflows" "$r/control-plane"
cp "$repo"/scripts/verify/{ci-local.sh,ci-changed-areas.sh} "$r/scripts/verify/"
echo .diagnostics/ > "$r/.gitignore"
jobs='gate areas    always -   ci.yml:changes
gate go-tests go     g,h ci.yml:go
gate live     live   a   agent-live.yml:live
ci-only ci.yml:gather gathers the results of other jobs'
echo "$jobs" > "$r/scripts/verify/ci-jobs.txt"
printf "on:\n  pull_request:\n    paths:\n      - 'node-agent/**'\n      - 'deploy/pins.env'\n  push:\n" > "$r/.github/workflows/agent-live.yml"
printf 'exec bash "%s" "$@"\n' "$work/gate.sh" > "$r/scripts/verify/ci-gate.sh"
gate() { printf '%s\n' "$1" > "$work/gate.sh"; }   # outside the repository: not a change
git -C "$r" init -q -b develop
git -C "$r" submodule --quiet add "$work/sub" protocol
git -C "$r" add -A && git -C "$r" commit -qm base
git -C "$r" update-ref refs/remotes/origin/develop HEAD
git -C "$r" switch -qc work
say() { git -C "$r" add -A; git -C "$r" commit -qm work; }
restore() { git -C "$r" checkout -q .; }
local_ci() { # local_ci <exit> <text it must print> [env...]: one RESULT line, last, and the same in the file
  local want="$1" text="$2" out rc=0; shift 2
  out="$(env "$@" bash "$r/scripts/verify/ci-local.sh" 2>/dev/null)" || rc=$?
  [ "$rc" -eq "$want" ] || fail "exit $rc, want $want: $out"
  grep -qF -- "$text" <<<"$out" || fail "missing '$text' in: $out"
  [ "$(grep -c '^RESULT ' <<<"$out")" = 1 ] || fail "not one RESULT line: $out"
  [ "$(tail -n 1 <<<"$out")" = "$(cat "$r/.git/quasar-ci-result")" ] || fail "the file differs from the last line: $out"
  cases=$((cases + 1))
}
good='case $1 in go-tests) printf "g ok 5 1\nh ok 6 1\n" ;; live) echo a ok 2 0 ;; esac >> "$CI_COUNTS"'

gate "$good"
local_ci 0 "scope=none gates=1 failed=0 executed=0"
local_ci 0 "CI-ONLY ci.yml:gather: gathers the results of other jobs"
local_ci 0 "GATE go-tests     not needed (no go change)"
echo x > "$r/control-plane/a.go"                                # untracked counts as a change
local_ci 0 "GATE go-tests     ok   rc=0 executed=11 skipped=2"
local_ci 0 "tree=dirty"
gate 'echo "ci-count: suite=g status=ok executed=2300 skipped=0 rc=0"; echo "h ok 6 1" >> "$CI_COUNTS"'
local_ci 1 "(suite g counted ok 0 times, not once)"             # a line in the log is no count
gate '[ $1 = areas ] || printf "g FAIL 0 0\nh ok 6 1\n" >> "$CI_COUNTS"'
local_ci 1 "(suite g counted ok 0 times, not once)"
gate '[ $1 = areas ] || printf "g ok 5 1\ng ok 5 1\nh ok 6 1\n" >> "$CI_COUNTS"'
local_ci 1 "(suite g counted ok 2 times, not once)"
gate "$good"; say
local_ci 0 "RESULT status=ok target=ci head=$(git -C "$r" rev-parse HEAD) tree=clean base=origin/develop@"
local_ci 0 "scope=go gates=2 failed=0 executed=11 skipped=2"
local_ci 0 "scope=all gates=3" ALL=1
gate "$good; [ \$1 != go-tests ] || exit 3"
local_ci 1 "GATE go-tests     FAIL rc=3 executed=11 skipped=2"  # output that looks green
local_ci 1 "failed=1 executed=11 skipped=2 reason=gates-failed"
gate "$good; [ \$1 != areas ] || no-such-tool-here"
local_ci 1 "GATE areas        FAIL rc=127"
gate "$good; echo changed >> '$r/control-plane/a.go'"
local_ci 1 "reason=tree-changed-during-the-run"; restore
ln -s nowhere "$r/a-broken-link"; echo a > "$r/b"               # an unreadable path hides no other
gate "$good; echo changed >> '$r/b'"
local_ci 1 "reason=tree-changed-during-the-run"; rm "$r/a-broken-link" "$r/b"
# Submodule content, with git told to ignore it.
git -C "$r" config submodule.protocol.ignore all
gate "$good"; echo b >> "$r/protocol/openapi.yaml"
local_ci 0 "tree=dirty"
local_ci 0 "scope=go,web,site gates=2"
git -C "$r/protocol" commit -qam other
local_ci 0 "tree=dirty"
git -C "$r/protocol" reset -q --hard HEAD~1
local_ci 0 "tree=clean"
gate "$good; echo b >> '$r/protocol/openapi.yaml'"
local_ci 1 "reason=tree-changed-during-the-run"; git -C "$r/protocol" checkout -q .
# A copy of the submodule's files is refused; nothing goes into the repository's objects.
gate "$good"
mv "$r/protocol" "$work/protocol"; mkdir "$r/protocol"; cp "$work/protocol/openapi.yaml" "$r/protocol/"
local_ci 1 "reason=protocol-has-files-but-is-not-a-git-checkout"
rm -r "$r/protocol"; mv "$work/protocol" "$r/protocol"
loose="$(git -C "$r" count-objects)"; echo "unique $RANDOM$RANDOM" > "$r/never-stored"
local_ci 0 "tree=dirty"; rm "$r/never-stored"
[ "$(git -C "$r" count-objects)" = "$loose" ] || fail "make ci wrote objects: $loose -> $(git -C "$r" count-objects)"
gate "$good"; mkdir -p "$r/node-agent"; echo x > "$r/node-agent/x.rs"; say
local_ci 0 "scope=go,rust,live gates=3"
git -C "$r" rm -q node-agent/x.rs; say
local_ci 0 "scope=go gates=2"
local_ci 1 "reason=no-origin/nope-here" BASE=nope
local_ci 1 "reason=ALL-must-be-0-or-1" ALL=yes
local_ci 1 "cannot open the lock" QUASAR_GATE_LOCK="$work/none/lock"
expect 1 "reason=already-inside-the-gate-lock" timeout 20 flock "$work/gate.lock" bash "$r/scripts/verify/ci-local.sh"
# A second run in the worktree refuses and leaves the first one's result alone.
gate "touch '$work/started'; while [ ! -e '$work/go' ]; do sleep 0.1; done; $good"
bash "$r/scripts/verify/ci-local.sh" > "$work/first" 2>&1 & pid=$!
for _ in $(seq 100); do [ -e "$work/started" ] && break; sleep 0.1; done
expect 1 "reason=another-make-ci-is-running-in-this-worktree" timeout 20 bash "$r/scripts/verify/ci-local.sh"
[ ! -e "$r/.git/quasar-ci-result" ] || fail "the refused run wrote a result"
touch "$work/go"; wait "$pid" || fail "the first run: $(cat "$work/first")"
# Stopped, the run stops its gate; killed outright, it leaves the gate holding both locks.
gate "[ \$1 = areas ] || echo \$\$ > '$work/pid'; [ \$1 = areas ] || exec sleep 30"
bash "$r/scripts/verify/ci-local.sh" > "$work/killed" 2>&1 & pid=$!
for _ in $(seq 100); do [ -s "$work/pid" ] && break; sleep 0.1; done
kill -TERM "$pid"; wait "$pid" && fail "a stopped run exited 0"
grep -q '^RESULT status=failed .*reason=interrupted$' "$work/killed" || fail "stopped: $(cat "$work/killed")"
sleep 0.5; ! kill -0 "$(cat "$work/pid")" 2>/dev/null || fail "the gate outlived the run that was stopped"
rm "$work/pid"
bash "$r/scripts/verify/ci-local.sh" > "$work/killed" 2>&1 & pid=$!
for _ in $(seq 100); do [ -s "$work/pid" ] && break; sleep 0.1; done
kill -KILL "$pid"; wait "$pid" 2>/dev/null || true
expect 1 "reason=another-make-ci-is-running-in-this-worktree" timeout 20 bash "$r/scripts/verify/ci-local.sh"
expect 1 "" flock -n "$QUASAR_GATE_LOCK" true
kill "$(cat "$work/pid")"
gate "$good"
printf 'gate areas always - ci.yml:changes\ngate live always a ci.yml:go' > "$r/scripts/verify/ci-jobs.txt"
local_ci 0 "gates=2"                                            # no newline at the end of the map
echo '# none' > "$r/scripts/verify/ci-jobs.txt"; local_ci 1 "reason=ci-jobs.txt-names-no-gate"
echo 'gate a never -' > "$r/scripts/verify/ci-jobs.txt"; local_ci 1 "reason=ci-jobs.txt:-unknown-condition-never"
rm "$r/scripts/verify/ci-jobs.txt"
expect 1 "reason=no-scripts/verify/ci-jobs.txt" bash "$r/scripts/verify/ci-local.sh"
restore; printf 'on:\n' > "$r/.github/workflows/agent-live.yml"; local_ci 1 "reason=no-path-filter-in-agent-live.yml"
restore; printf 'for i in 1 2 3 4 5; do echo rust=false; done\n' > "$r/scripts/verify/ci-changed-areas.sh"
local_ci 1 "reason=ci-changed-areas.sh-gave-an-unusable-answer"

# ── ci-parity.py ─────────────────────────────────────────────────────────────
p="$work/parity"
ci="$p/.github/workflows/ci.yml" map="$p/scripts/verify/ci-jobs.txt"
fresh() {
  rm -rf "$p"; mkdir -p "$p/scripts/verify" "$p/.github"
  cp -r "$repo/.github/workflows" "$p/.github/"; cp "$repo/scripts/verify/ci-jobs.txt" "$map"
}
parity() { expect "$1" "$2" python3 "$repo/scripts/verify/ci-parity.py" "$p"; fresh; }
edit() { # edit <file> <sed script>: it must change something
  local was; was="$(cat "$1")"
  sed -i "$2" "$1"; [ "$(cat "$1")" != "$was" ] || fail "the edit changed nothing: $2"
}
fresh; parity 0 "19 jobs accounted for, 5 required checks present"
for wf in ci agent-live; do
  printf '  sneaky:\n    runs-on: ubuntu-26.04\n' >> "$p/.github/workflows/$wf.yml"
  parity 1 "$wf.yml:sneaky is in the workflow but not in ci-jobs.txt"
done
printf '  "quoted":\n    runs-on: ubuntu-26.04\n' >> "$ci"
parity 1 'ci.yml: cannot read this line as a job: "quoted":'
edit "$map" '/^gate site /d'; parity 1 "ci.yml:site is in the workflow but not in ci-jobs.txt"
echo 'ci-only ci.yml:ghost for some good reason' >> "$map"
parity 1 "ci-jobs.txt names ci.yml:ghost, which is not in the workflow"
echo 'ci-only ci.yml:ghost' >> "$map"; parity 1 "ci-jobs.txt: not a gate, or a ci-only line with a reason: ci-only ci.yml:ghost"
for name in 'lint (scripts\/verify\/lint.d)' 'changed areas' 'control-plane (build + vet + test)' \
            'web (typecheck + build + vitest)' 'node-agent (fmt + clippy + test)'; do
  text="${name//\\/}"
  edit "$ci" "s/^    name: $name\$/    name: renamed/"; parity 1 "0 jobs are named \`$text\`, which develop requires"
  edit "$ci" "/^    name: $name\$/d"; parity 1 "0 jobs are named \`$text\`, which develop requires"
  printf '  twin:\n    name: %s\n' "$text" >> "$ci"; parity 1 "2 jobs are named \`$text\`, which develop requires"
done
for key in paths paths-ignore; do
  for on in push pull_request; do
    edit "$ci" "s/^  $on:\$/&\n    $key: ['docs']/"
    parity 1 "ci.yml has a path filter, so a required check would never report"
  done
done
for job in go web; do
  edit "$ci" "/^  $job:\$/,/^    steps:/{/^    if: always()\$/d}"; parity 1 "ci.yml:$job must run \`if: always()\`"
done
echo "ci-local test: ok ($cases cases)"

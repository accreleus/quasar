#!/usr/bin/env bash
# Planted-bad tests for `make ci`: ci-count.sh, ci-local.sh, ci-gate.sh, ci-go-json.py and
# ci-parity.py, on copies with stubs. Seconds, no docker, no toolchain.
set -euo pipefail
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fail() { echo "ci-local test: $*" >&2; exit 1; }
# Planted failures must not raise annotations on a green CI run.
unset GITHUB_ACTIONS GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE
cases=0
expect() { # expect <exit> <text it must print> <command...>
  local want="$1" text="$2" out rc=0
  shift 2
  out="$("$@" 2>&1)" || rc=$?
  [ "$rc" -eq "$want" ] || fail "[$*] exit $rc, want $want: $out"
  grep -qF -- "$text" <<<"$out" || fail "[$*] missing '$text' in: $out"
  cases=$((cases + 1))
}

# ── ci-count.sh ──────────────────────────────────────────────────────────────
mkdir "$work/count"
cp "$repo/scripts/verify/ci-count.sh" "$work/count/"
cat > "$work/count/ci-floors.txt" <<'T'
# suite parser min max
c    cargo          5 2
cf   cargo-filtered 2 0
v    vitest         5 1
n    node           5 0
g    go             5 1
gv   go-v           2 1
e    engines        5 3
l    lint           2 0
x    lint           =17 0
zero cargo          0 0
bad  nope           1 1
dup  cargo          1 1
dup  cargo          1 1
T
count() { bash "$work/count/ci-count.sh" "$@"; }
says() { printf '%s\n' "$@"; }
res() { echo "test result: ${5:-ok}. $1 passed; $2 failed; $3 ignored; 0 measured; $4 filtered out; finished in 0.01s"; }
runs() { # runs <suite> <exit of the command> <output lines...>
  local suite="$1" rc="$2"; shift 2
  printf '%s\n' "$@" > "$work/out"
  # shellcheck disable=SC2016  # expanded by the stub's own shell
  count "$suite" sh -c 'cat "$0"; exit "$1"' "$work/out" "$rc"
}
ok() { expect 0 "ci-count: suite=$1 status=ok executed=$2 skipped=$3 rc=0" runs "$1" 0 "${@:4}"; }
no() { expect 1 "ci-count: suite=$1 status=FAIL executed=$2 skipped=$3 rc=0: $4" runs "$1" 0 "${@:5}"; }

ok c 7 2 "$(res 4 0 1 0)" "$(res 3 0 1 0)"
ok c 5 0 "$(res 5 0 0 0)" "$(res 1 0 0 3000)"     # a test re-running its own binary is not a test
no c '?' '?' "could not count" "nothing here"
no c 0 0 "it executed zero tests" "$(res 0 0 0 0)"
no c '?' '?' "could not count" "$(res 0 0 0 3122)"                    # a filter that matches nothing
no c '?' '?' "could not count" "$(res 40 0 0 3082)"                   # -- --ignored
no c 4 0 "executed 4, under the floor of 5" "$(res 4 0 0 0)"
no c 9 3 "skipped 3, over the ceiling of 2" "$(res 9 0 3 0)"
no c '?' '?' "could not count" "test result: ok. many passed; 0 failed"
expect 7 "status=FAIL executed=9 skipped=0 rc=7: the command failed" runs c 7 "$(res 9 0 0 0)"   # green-looking output
expect 101 "status=FAIL executed=9 skipped=0 rc=101" runs c 101 "$(res 8 1 0 0 FAILED)"
expect 127 "rc=127: the command failed" count c no-such-tool-here
ok cf 3 0 "$(res 3 0 0 3000)"
no cf 0 0 "it executed zero tests" "$(res 0 0 0 3000)"
e=$'\e'
ok v 8 1 "${e}[2m      Tests ${e}[22m ${e}[1m${e}[32m8 passed${e}[39m${e}[22m${e}[90m | ${e}[33m1 skipped${e}[39m (9)${e}[39m"
ok v 6 1 "      Tests  1 failed | 5 passed | 1 todo (7)"
no v 0 9 "it executed zero tests" "      Tests  9 skipped (9)"        # vitest -t <nothing>
no v '?' '?' "could not count" "      Tests  no tests"
no v '?' '?' "could not count" "      Tests  8 passed (8)" "      Tests  8 passed (8)"
no v '?' '?' "could not count" "      Tests  8 wondered (8)"
ok n 6 0 "# tests 6" "# pass 6" "# fail 0" "# cancelled 0" "# skipped 0" "# todo 0"
ok n 6 0 "ℹ pass 6" "ℹ fail 0" "ℹ skipped 0" "ℹ todo 0"
no n 0 0 "it executed zero tests" "# pass 0" "# fail 0" "# skipped 0" "# todo 0"
no n 6 1 "skipped 1, over the ceiling" "# pass 6" "# fail 0" "# skipped 0" "# todo 1"
no n '?' '?' "could not count" "# pass 6"
ok g 5 1 "go-test-parallel: tests: 5 executed, 1 skipped"
no g 0 0 "it executed zero tests" "go-test-parallel: tests: 0 executed, 0 skipped"
no g '?' '?' "could not count" "ok  example.invalid/x 0.01s [no tests to run]"
ok gv 2 1 "--- PASS: TestA (0.00s)" "    --- PASS: TestA/x (0.00s)" "--- SKIP: TestB (0.00s)"
no gv '?' '?' "could not count" "testing: warning: no tests to run" "PASS"
ok e 10 3 "RESULT engine-suite: 10 passed, 3 skipped, 0 known, 0 failed (targets: docker-rootful)"
no e 7 4 "skipped 4, over the ceiling" "RESULT engine-suite: 6 passed, 4 skipped, 1 known, 0 failed (targets: x)"
ok l 15 0 "lint: 15 check(s), 0 failed"
no l 1 0 "executed 1, under the floor of 2" "lint: 1 check(s), 0 failed"
ok x 17 0 "lint: 17 check(s), 0 failed"
no x 16 0 "executed 16, under the floor of 17" "lint: 16 check(s), 0 failed"
no x 18 0 "executed 18, not exactly 17" "lint: 18 check(s), 0 failed"
expect 1 "status=FAIL executed=? skipped=? rc=?: ci-floors.txt has no single well-formed row for unknown" count unknown true
expect 1 "no single well-formed row for zero" count zero true
expect 1 "no single well-formed row for dup" count dup true
expect 1 "unknown parser nope" count bad true
expect 1 "usage: ci-count.sh" count c
rm "$work/count/ci-floors.txt"
expect 1 "cannot read ci-floors.txt" count c true

# ── ci-go-json.py ────────────────────────────────────────────────────────────
ev() { printf '{"Action":"%s","Package":"p"%s%s}\n' "$1" "${2:+,\"Test\":\"$2\"}" "${3:+,\"Output\":\"$3\"}"; }
{ ev run A; ev output A 'a log\n'; ev pass A; ev run B; ev output B 'b log\n'; ev skip B
  ev output C 'c log\n'; ev pass C/x; ev fail C; ev output '' 'FAIL p 0.1s\n'; echo 'not json'; } > "$work/go.json"
python3 "$repo/scripts/verify/ci-go-json.py" "$work/go.json" "$work/go.counts" > "$work/go.txt"
[ "$(cat "$work/go.counts")" = "3 1" ] || fail "go counts: $(cat "$work/go.counts"), want 3 1"
[ "$(cat "$work/go.txt")" = $'c log\nFAIL p 0.1s\nnot json' ] || fail "go text: $(cat "$work/go.txt")"

# ── ci-gate.sh ───────────────────────────────────────────────────────────────
mkdir "$work/path"
for t in bash dirname; do ln -s "$(command -v "$t")" "$work/path/$t"; done
for g in lint go-tests compose web-webgpu engines live; do
  expect 1 "ci-gate $g: missing tool: docker" env PATH="$work/path" bash "$repo/scripts/verify/ci-gate.sh" "$g"
done
printf '#!/bin/sh\nexit 1\n' > "$work/path/docker"; chmod +x "$work/path/docker"
expect 1 "ci-gate node-agent: missing image: quasar-devtools:local" env PATH="$work/path" bash "$repo/scripts/verify/ci-gate.sh" node-agent
expect 1 "ci-gate nope: unknown gate" bash "$repo/scripts/verify/ci-gate.sh" nope

# ── ci-agent-live.sh: its exit code in CI is the suite's, on a stub docker ───
mkdir "$work/bin"
agent_live() { PATH="$work/bin:$PATH" bash "$repo/scripts/verify/ci-agent-live.sh" "$@"; }
image() { printf '#!/usr/bin/env bash\n%s\n' "$1" > "$work/bin/docker"; chmod +x "$work/bin/docker"; }
three='echo "test webtransport::a_session_runs_from_hello_through_decodable_frames_to_a_clean_close ... ok"
echo "test webtransport::input_arrives_by_datagram_and_control_stream_only_after_hello_ack ... ok"
echo "test webtransport::a_client_that_falls_back_leaves_no_client_no_held_key_and_a_live_session ... ok"'
many='for i in $(seq 80); do echo "test webtransport::t$i ... ok"; done'
image 'echo "test result: ok. 4000 passed"; exit 9'
for c in live webtransport; do expect 9 "4000 passed" agent_live "$c" img; done
image 'exit 0'; expect 1 "missing or failed: a_session_runs" agent_live webtransport img
image "$three"; expect 1 "" agent_live webtransport img
image "$three; $many"; expect 0 "" agent_live webtransport img
image "$three; $many; exit 101"; expect 101 "" agent_live webtransport img
image 'echo 1.0'; expect 1 "is not the GStreamer deploy/pins.env pins" agent_live check-image img
image 'exit 1'; expect 1 "Could not read the base image" agent_live image

# ── ci-local.sh ──────────────────────────────────────────────────────────────
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid
export QUASAR_GATE_LOCK="$work/gate.lock"
unset ALL BASE
r="$work/repo"
mkdir -p "$r/scripts/verify" "$r/.github/workflows" "$r/control-plane"
cp "$repo"/scripts/verify/{ci-local.sh,ci-changed-areas.sh} "$r/scripts/verify/"
cat > "$r/scripts/verify/ci-jobs.txt" <<'T'
gate areas    always -   ci.yml:changes
gate go-tests go     g,g ci.yml:go
gate live     live   a   agent-live.yml:live
ci-only ci.yml:gather gathers the results
T
printf "on:\n  pull_request:\n    paths:\n      - 'node-agent/**'\n      - 'deploy/pins.env'\n  push:\n" > "$r/.github/workflows/agent-live.yml"
printf 'exec bash "%s" "$@"\n' "$work/stub.sh" > "$r/scripts/verify/ci-gate.sh"
stub() { printf '%s\n' "$1" > "$work/stub.sh"; }   # outside the repository: not a change
git -C "$r" init -q -b develop
stub 'echo hello'
git -C "$r" add -A && git -C "$r" commit -qm base
git -C "$r" update-ref refs/remotes/origin/develop HEAD
git -C "$r" switch -qc work
say() { git -C "$r" add -A; git -C "$r" commit -qm "${1:-work}"; }
result() { cat "$r/.git/quasar-ci-result"; }
local_ci() { # local_ci <exit> <text it must print> [env...]: one RESULT line, last, and the same in the file
  local want="$1" text="$2" out rc=0; shift 2
  out="$(env "$@" bash "$r/scripts/verify/ci-local.sh" 2>/dev/null)" || rc=$?
  [ "$rc" -eq "$want" ] || fail "exit $rc, want $want: $out"
  grep -qF -- "$text" <<<"$out" || fail "missing '$text' in: $out"
  [ "$(grep -c '^RESULT ' <<<"$out")" = 1 ] || fail "not one RESULT line: $out"
  [ "$(tail -n 1 <<<"$out")" = "$(result)" ] || fail "the file differs from the last line: $out / $(result)"
  cases=$((cases + 1))
}
counted() { echo "echo 'ci-count: suite=$1 status=ok executed=$2 skipped=1 rc=0'"; }
g2="case \$1 in go-tests) $(counted g 5); $(counted g 6);; live) $(counted a 2);; esac"

local_ci 0 "scope=none gates=1 failed=0 executed=0"
local_ci 0 "CI-ONLY ci.yml:gather: gathers the results"
local_ci 0 "GATE go-tests     not needed (no go change)"
echo x > "$r/control-plane/a.go"                                # untracked counts as a change
local_ci 1 "(suite g counted ok 0 of 2 times)"                  # a test gate that counted nothing
stub "[ \$1 = areas ] || { $(counted g 5); }"
local_ci 1 "(suite g counted ok 1 of 2 times)"                  # one of its two runs is missing
stub "[ \$1 = areas ] || echo 'ci-count: suite=g status=FAIL executed=0 skipped=0 rc=0: it executed zero tests'"
local_ci 1 "(suite g counted ok 0 of 2 times)"
stub "$g2"
local_ci 0 "GATE go-tests     ok   rc=0 executed=11 skipped=2"
local_ci 0 "tree=dirty"
say
local_ci 0 "tree=clean"
local_ci 0 "scope=go gates=2 failed=0 executed=11 skipped=2"
local_ci 0 "RESULT status=ok target=ci head=$(git -C "$r" rev-parse HEAD) tree=clean base=origin/develop@"
local_ci 0 "scope=all gates=3" ALL=1
stub "$g2; [ \$1 != go-tests ] || exit 3"
local_ci 1 "GATE go-tests     FAIL rc=3 executed=11 skipped=2"  # output that looks green
local_ci 1 "status=failed"
grep -q 'failed=1 .* reason=gates-failed$' <<<"$(result)" || fail "result file: $(result)"
stub "$g2; [ \$1 != areas ] || no-such-tool-here"
local_ci 1 "GATE areas        FAIL rc=127"
stub "$g2; echo changed >> '$r/control-plane/a.go'"
local_ci 1 "reason=tree-changed-during-the-run"
git -C "$r" checkout -q .
stub "$g2"
mkdir -p "$r/node-agent"; echo x > "$r/node-agent/x.rs"; say
local_ci 0 "scope=go,rust,live gates=3"
git -C "$r" rm -q node-agent/x.rs; say
local_ci 0 "scope=go gates=2"
local_ci 1 "reason=no-origin/nope-here" BASE=nope
local_ci 1 "reason=ALL-must-be-0-or-1" ALL=yes
local_ci 1 "cannot open the lock" QUASAR_GATE_LOCK="$work/none/lock"
expect 1 "reason=already-inside-the-gate-lock" timeout 20 flock "$work/gate.lock" bash "$r/scripts/verify/ci-local.sh"
git -C "$r" checkout -q .
stub "echo \$\$ > '$work/pid'; exec sleep 30"
bash "$r/scripts/verify/ci-local.sh" > "$work/killed" 2>&1 & pid=$!
for _ in $(seq 100); do [ -s "$work/pid" ] && break; sleep 0.1; done
kill -TERM "$pid"; kill -TERM "$(cat "$work/pid")"; wait "$pid" && fail "a killed run exited 0"
grep -q '^RESULT status=failed .*reason=interrupted$' "$work/killed" || fail "killed: $(cat "$work/killed")"
git -C "$r" checkout -q .
printf 'gate areas always - ci.yml:changes\ngate go-tests always g ci.yml:go' > "$r/scripts/verify/ci-jobs.txt"
stub "$g2"; local_ci 0 "gates=2"                                # no newline at the end of the map
git -C "$r" checkout -q .
sed -i '/^gate/d' "$r/scripts/verify/ci-jobs.txt"; local_ci 1 "reason=ci-jobs.txt-names-no-gate"
rm "$r/scripts/verify/ci-jobs.txt"; local_ci 1 "status=failed"
git -C "$r" checkout -q .
printf 'on:\n' > "$r/.github/workflows/agent-live.yml"; local_ci 1 "reason=no-path-filter-in-agent-live.yml"
git -C "$r" checkout -q .
printf '#!/bin/sh\necho go=true\n' > "$r/scripts/verify/ci-changed-areas.sh"; local_ci 1 "gave-an-unusable-answer"

# ── ci-parity.py ─────────────────────────────────────────────────────────────
p="$work/parity"
fresh() {
  rm -rf "$p"; mkdir -p "$p/scripts" "$p/.github"
  cp -r "$repo/scripts/verify" "$p/scripts/"; cp -r "$repo/.github/workflows" "$p/.github/"; cp "$repo/Makefile" "$p/"
}
parity() { expect "$1" "$2" python3 "$repo/scripts/verify/ci-parity.py" "$p"; fresh; }
ci="$p/.github/workflows/ci.yml" live="$p/.github/workflows/agent-live.yml" map="$p/scripts/verify/ci-jobs.txt"
edit() { # edit <file> <sed script>: it must change something
  local was; was="$(cat "$1")"
  sed -i "$2" "$1"; [ "$(cat "$1")" != "$was" ] || fail "the edit changed nothing: $2"
}
fresh; parity 0 "ci-parity: "
printf '  sneaky:\n    runs-on: ubuntu-26.04\n' >> "$ci"
parity 1 "ci.yml:sneaky is in the workflow but not in ci-jobs.txt"
printf '  nightly:\n    runs-on: ubuntu-26.04\n' >> "$live"
parity 1 "agent-live.yml:nightly is in the workflow but not in ci-jobs.txt"
printf '  "quoted":\n    runs-on: ubuntu-26.04\n' >> "$ci"
parity 1 "cannot read this job line"
printf '  loose:\n    steps:\n    - run: cargo test\n' >> "$ci"
parity 1 "cannot read this job key: - run: cargo test"
printf '  quoted:\n    "if": false\n' >> "$ci"
parity 1 "cannot read this job key"
printf '  flow:\n    steps:\n      - {run: cargo test}\n' >> "$ci"
parity 1 "cannot read this step: - {run: cargo test}"
printf '  odd:\n    steps:\n      - name: a\n        "run": cargo test\n' >> "$ci"
parity 1 "cannot read this step key"
printf '  empty:\n    uses: ./x.yml\n' >> "$ci"
parity 1 "ci.yml:empty has no steps this check can read"
edit "$ci" 's/^jobs:/jobz:/'
parity 1 "expected one \`jobs:\` line, found 0"
# The five checks develop requires. job: edit one job of ci.yml, found by its name.
cat > "$work/job.py" <<'T'
import re, sys
path, name, how = sys.argv[1:4]
s = open(path).read()
k = s.index(f"    name: {name}\n")
key = re.compile(r"^  [\w-]+:$", re.M)
a = max(m.start() for m in key.finditer(s[:k]))
m = key.search(s[k:])
b = k + m.start() if m else len(s)
job, line = s[a:b], f"    name: {name}\n"
if how == "rename":
    job = job.replace(line, f"    name: {name} 2\n")
elif how == "remove":
    job = ""
elif how == "noif":
    job, n = re.subn(r"^    if:.*\n", "", job, count=1, flags=re.M)
    assert n == 1
elif how == "if":
    job = re.sub(r"^    if:.*\n", "", job, flags=re.M).replace(line, line + "    if: false\n")
elif how == "continue":
    job = job.replace(line, line + "    continue-on-error: true\n")
open(path, "w").write(s[:a] + job + s[b:])
T
job() { python3 "$work/job.py" "$ci" "$@"; }
for name in 'lint (scripts/verify/lint.d)' 'changed areas' 'control-plane (build + vet + test)' \
            'web (typecheck + build + vitest)' 'node-agent (fmt + clippy + test)'; do
  for how in rename remove; do
    job "$name" "$how"; parity 1 "ci.yml has no job named \`$name\`, which develop requires"
  done
  job "$name" if; parity 1 "required job \`$name\` must have "
  job "$name" continue; parity 1 "no job or step may set continue-on-error: true"
  printf '  twin:\n    name: %s\n' "$name" >> "$p/.github/workflows/pages.yml"
  parity 1 "more than one job or step is named \`$name\`"
done
for name in 'control-plane (build + vet + test)' 'web (typecheck + build + vitest)'; do
  job "$name" noif; parity 1 "required job \`$name\` must have \`if: always()\`, not \`None\`"
done
job 'node-agent (fmt + clippy + test)' noif
parity 1 "must have \`if: needs.changes.outputs.rust == 'true'\`, not \`None\`"
for key in paths paths-ignore; do
  for on in push pull_request; do
    edit "$ci" "s/^  $on:\$/&\n    $key: ['docs']/"
    parity 1 "ci.yml has a path filter, so a required check would never report: $key: ['docs']"
  done
done
edit "$map" '/^gate site /d'
parity 1 "ci.yml:site is in the workflow but not in ci-jobs.txt"
echo 'ci-only ci.yml:ghost for some good reason' >> "$map"
parity 1 "ci-jobs.txt names ci.yml:ghost, which is not in the workflow"
echo 'ci-only ci.yml:ghost' >> "$map"
parity 1 "not a gate, a pin, or a ci-only line with a reason"
edit "$map" 's/^gate site /gate sight /'
parity 1 "gate sight is not in ci-gate.sh"
edit "$ci" 's/ci-count.sh node-agent cargo test --workspace/ci-count.sh node-agent cargo test --workspace --locked/'
parity 1 "ci.yml:rust runs \`cargo test --workspace --locked\`, which no local gate runs"
for tail in '' ' --workspace || true' ' --workspace -p quasar-runtime'; do
  edit "$ci" "s/ci-count.sh node-agent cargo test --workspace/ci-count.sh node-agent cargo test$tail/"
  parity 1 "ci.yml:rust runs \`cargo test$tail\`, which no local gate runs"
done
# Steps that cannot be compared are pinned whole: narrowing one, or giving a plain step a
# condition or an environment, changes or needs a pin.
pinned() { edit "$@"; parity 1 "is new or changed. If that is meant: pin "; }
pinned "$ci" 's/run --shard=\${{ matrix.shard }}\/2/& src\/lib/'
pinned "$ci" 's/shard: \[1, 2\]/shard: [1]/'
pinned "$ci" 's/target: \[docker-rootful, /target: [/'
pinned "$ci" 's/go-test-parallel.sh -j 4 -count=1$/& -run TestNothing/'
pinned "$ci" 's/-v .\/...$/& || true/'
pinned "$ci" 's/--lib uinput_ -- --ignored/--lib nothing_ -- --ignored/'
pinned "$ci" 's/ci-count.sh engines "$suite"/ci-count.sh engines "$suite" identity/'
pinned "$ci" 's/^          GTP_SKIP:.*/          GTP_SKIP: "."/'
pinned "$ci" 's/^      - name: Clippy$/&\n        if: false/'
pinned "$ci" 's/^      - name: rustfmt$/&\n        env:\n          RUSTFMT: "true"/'
pinned "$ci" 's/^        run: cargo fmt --all --check$/        run: |\n          cargo fmt --all --check\n          true/'
pinned "$ci" 's/\[ "$TESTS" = success \]/true/'
pinned "$live" 's/ci-agent-live.sh live "$IMAGE"/& -e RUST_TEST_THREADS=1/'
pinned "$live" 's/^          mkdir -p .*/&\n          set +e/'
edit "$ci" 's/ci-count.sh udprelay go test -count=1 -v/ci-count.sh udprelay go test -count=1 -v -run TestNothing/'
parity 1 "ci.yml:go-tests runs \`go test -count=1 -v -run TestNothing ./...\`, which no local gate runs"
edit "$ci" 's/ci-count.sh udprelay //'
parity 1 "runs tests without ci-count.sh"
edit "$ci" 's/^      - name: Clippy$/      - name: Sneaky\n        run: npx playwright test\n&/'
parity 1 "ci.yml:rust runs tests without ci-count.sh: npx playwright test"
edit "$p/scripts/verify/ci-agent-live.sh" 's/ci-count.sh agent-live //; s/bash ..\/$here\/cargo/cargo/'
parity 1 "ci-agent-live.sh runs tests without ci-count.sh"
edit "$map" 's/^pin ci.yml:go-tests \([0-9a-f]*\) gofmt/pin ci.yml:go-tests 000000000000 gofmt/'
parity 1 "ci-jobs.txt has a stale pin: pin ci.yml:go-tests 000000000000 gofmt"
edit "$ci" '/^  web-vitest:$/,/^    steps:/s/^    if:.*/    if: false/'
parity 1 "ci.yml:web-vitest must have \`if: needs.changes.outputs.web == 'true'\`, not \`false\`"
edit "$ci" 's/^    name: web WebGPU.*/&\n    if: always()/; /^  web-webgpu:/,/^    steps:/{/^    if: needs/d}'
parity 1 "ci.yml:web-webgpu must have"
edit "$ci" 's/^      - name: Clippy$/&\n        shell: bash +e {0}/'
parity 1 "no job or step may set shell: bash +e {0}"
edit "$ci" 's/^permissions:$/defaults:\n  run:\n    shell: bash +e {0}\n&/'
parity 1 "no job or step may set shell: bash +e {0}"
edit "$ci" 's/bash ..\/scripts\/verify\/ci-count.sh node-agent //'
parity 1 "ci.yml:rust runs tests without ci-count.sh: cargo test --workspace"
edit "$ci" 's/bash ..\/scripts\/verify\/ci-count.sh webgpu //'
parity 1 "CI does not count suite webgpu"
edit "$ci" 's/suite: go-session/suite: go-rest/'
parity 1 "CI does not count suite go-session"
edit "$live" 's/ci-agent-live.sh webtransport/ci-agent-live.sh live/'
parity 1 "CI does not count suite webtransport"
edit "$p/scripts/verify/ci-floors.txt" '/^site /d'
parity 1 "gate site: suite site has no row in ci-floors.txt"
echo "ci-local test: ok ($cases cases)"

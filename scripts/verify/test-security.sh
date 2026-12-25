#!/usr/bin/env bash
# Self-test for security.sh (#1842), no network and no Docker: PATH stubs stand in for the
# tools and print the report each case is about.
set -euo pipefail
unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE   # set inside a hook: `git add` below is for the scratch repo
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cases=0
fail() { echo "security test: $*" >&2; exit 1; }

r="$work/repo" out="$work/out" bin="$work/bin"
mkdir -p "$r"/{scripts/verify,deploy,control-plane,node-agent,web,site} "$out" "$bin"
cp "$repo/scripts/verify/security.sh" "$r/scripts/verify/"
cp "$repo/deploy/Dockerfile.control.prod" "$r/deploy/"
touch "$r/node-agent/Cargo.lock"
git -C "$r" init -q && git -C "$r" add -A

# Each stub prints $out/<tool> and exits with $out/<tool>.rc.
stub() { printf '#!/usr/bin/env bash\n%s\n' "$2" > "$bin/$1"; chmod +x "$bin/$1"; }
say() { printf 'cat "%s"; exit "$(cat "%s")"' "$out/$1" "$out/$1.rc"; }
name=cargo-audit-x86_64-unknown-linux-musl-v$(sed -n 's/^CARGO_AUDIT=//p' "$repo/scripts/verify/security.sh")
mkdir "$work/$name"
stub cargo-audit "$(say cargo)"; mv "$bin/cargo-audit" "$work/$name/"
tar -czf "$work/tool.tgz" -C "$work" "$name"
stub uname 'echo Linux x86_64'
stub sha256sum 'cat >/dev/null; exit "$(cat "'"$out"'/sha.rc")"'
stub curl 'while [ $# -gt 0 ]; do [ "$1" != -o ] || cp "'"$work"'/tool.tgz" "$2"; shift; done'
stub docker "$(say go)"
stub npm "$(say npm)"

accept="$r/scripts/verify/accepted-advisories.txt"
cargo_report() { # cargo_report [id]
  local n=0 list=""
  [ -z "${1:-}" ] || { n=1; list='{"advisory":{"id":"'$1'","title":"t"},"package":{"name":"p","version":"1.0.0"}}'; }
  echo '{"database":{"advisory-count":9},"lockfile":{"dependency-count":3},"vulnerabilities":{"count":'$n',"list":['"$list"']}}'
}
npm_report() { # npm_report [id]
  if [ -z "${1:-}" ]; then
    echo '{"auditReportVersion":2,"vulnerabilities":{},"metadata":{"vulnerabilities":{"total":0},"dependencies":{"total":5}}}'
  else
    echo '{"auditReportVersion":2,"vulnerabilities":{"a":{"via":["b"]},"b":{"via":[{"url":"https://github.com/advisories/'"$1"'","name":"b","range":"<2","title":"t","severity":"low"}]}},"metadata":{"vulnerabilities":{"total":2},"dependencies":{"total":5}}}'
  fi
}
go_finding() { # go_finding <id> [function]
  echo '{"finding":{"osv":"'"$1"'","fixed_version":"v2.0.0","trace":[{"module":"m","version":"v1.0.0"'"${2:+,\"function\":\"$2\"}"'}]}}'
}
config='{"config":{"scanner_name":"govulncheck"}}'
clean() {
  : > "$accept"
  cargo_report > "$out/cargo"; npm_report > "$out/npm"; printf '%s\n%s\n' "$config" "$config" > "$out/go"
  for f in cargo npm go sha; do echo 0 > "$out/$f.rc"; done
}
audit() { # audit <exit> <text it must print>
  local want="$1" text="$2" got rc=0
  got="$(PATH="$bin:$PATH" bash "$r/scripts/verify/security.sh" 2>&1)" || rc=$?
  [ "$rc" -eq "$want" ] || fail "exit $rc, want $want: $got"
  grep -qF -- "$text" <<<"$got" || fail "missing '$text' in: $got"
  cases=$((cases + 1))
}

clean; audit 0 "dependency audit: ok"

# A new advisory fails, from each tool.
clean; cargo_report RUSTSEC-1 > "$out/cargo"; echo 1 > "$out/cargo.rc"
audit 1 "FAIL cargo audit node-agent/Cargo.lock: RUSTSEC-1 p 1.0.0: t"
clean; npm_report GHSA-1 > "$out/npm"; echo 1 > "$out/npm.rc"
audit 1 "FAIL npm audit site: GHSA-1 b <2: t (low)"
clean; go_finding GO-1 f >> "$out/go"
audit 1 "FAIL govulncheck control-plane: GO-1 m v1.0.0: fixed in v2.0.0"
clean; go_finding GO-1 >> "$out/go"                              # required, never called
audit 0 "PASS govulncheck control-plane"

# Accepted: only that advisory, only until its date, only with a reason.
clean; go_finding GO-1 f >> "$out/go"; echo "GO-1 control-plane 2999-01-01 never called" > "$accept"
audit 0 "accepted until 2999-01-01: govulncheck control-plane: GO-1"
go_finding GO-2 f >> "$out/go"; audit 1 "FAIL govulncheck control-plane: GO-2"
clean; echo "GO-1 control-plane $(date -u +%F) last day" > "$accept"; audit 0 "dependency audit: ok"
echo "GO-1 control-plane 2000-01-01 too late" > "$accept"; audit 1 "GO-1 (control-plane) expired on 2000-01-01"
printf 'GO-1 control-plane 2000-01-01 no newline' > "$accept"; audit 1 "GO-1 (control-plane) expired on 2000-01-01"
echo "GO-1 control-plane 2999-01-01" > "$accept"; audit 1 "want '<id> <where> <YYYY-MM-DD> <reason>': GO-1"
echo "GO-1 control-plane soon a reason" > "$accept"; audit 1 "want '<id> <where> <YYYY-MM-DD> <reason>': GO-1"
clean; npm_report GHSA-1 > "$out/npm"; echo "GHSA-1 site 2999-01-01 build only" > "$accept"   # for site/, not for web/
audit 1 "accepted until 2999-01-01: npm audit site: GHSA-1"
audit 1 "FAIL npm audit web: GHSA-1"
rm "$accept"; audit 1 "accepted-advisories.txt is missing"

clean; mkdir -p "$r/node-agent/.cargo"; touch "$r/node-agent/.cargo/audit.toml"; git -C "$r" add -A
audit 1 "audit.toml is tracked"
git -C "$r" rm -qf node-agent/.cargo/audit.toml

# No database, or half an answer, is never a pass.
clean; : > "$out/cargo"; echo 1 > "$out/cargo.rc"; audit 1 "cargo audit node-agent/Cargo.lock: could not check"
clean; sed -i 's/"advisory-count":9/"advisory-count":0/' "$out/cargo"; audit 1 "Cargo.lock: could not check"
clean; echo 1 > "$out/sha.rc"; audit 1 "cargo audit: could not check"
clean; echo '{"message":"request failed","error":{}}' > "$out/npm"; echo 1 > "$out/npm.rc"; audit 1 "npm audit web: could not check"
clean; sed -i 's/"total":0/"total":2/' "$out/npm"; audit 1 "npm audit web: could not check"   # counts some, names none
clean; echo 1 > "$out/go.rc"; audit 1 "govulncheck control-plane: could not check"
clean; echo "$config" > "$out/go"; audit 1 "govulncheck control-plane: could not check"  # one scan of two
clean; sed -i 's/^FROM golang@.*/FROM golang:latest AS builder/' "$r/deploy/Dockerfile.control.prod"
audit 1 "govulncheck: could not check"

echo "security test: ok ($cases cases)"

#!/usr/bin/env bash
# security.sh: the dependency audit. CI's `dependency audit` job, `make ci` and
# `verify.sh full` run it, on the host: it needs Docker, node/npm, jq and curl.
#
#   cargo audit   every tracked Cargo.lock
#   govulncheck   control-plane/, its source and its built binary, inside the Go image
#                 deploy/Dockerfile.control.prod builds with, so the standard library it
#                 judges is the one that ships
#   npm audit     what web/ and site/ install without their dev dependencies
#
# Any advisory that is not in accepted-advisories.txt fails it: any npm severity; for Go only
# vulnerable code that is called or linked in; for Rust not the informational ones
# (unmaintained, unsound, yanked). Not covered: scripts/validate and the scripts/harness Go
# modules, dev tools that do not ship. Images are scanned at release instead
# (scripts/release/scan-release-image.sh).
set -uo pipefail   # not -e: every audit runs, then the verdict
export LC_ALL=C
cd "$(dirname "${BASH_SOURCE[0]}")/../.." || exit

# A new cargo-audit version needs both digests: the `digest` of its GitHub release assets.
CARGO_AUDIT=0.23.0
CARGO_AUDIT_SHA256_X86_64=4f01c74ed84b2dffd0b1d37012a62cdf2a92c96e25bdf8eec7fcc0d4d3eb7811
CARGO_AUDIT_SHA256_AARCH64=00eff3158429b9629abe8748e971f29f99ee53d4cff54a25072cbb15167bdda8
GOVULNCHECK=v1.11.0

failed=0
bad() { echo "FAIL $*" >&2; failed=1; }

for t in docker npm jq curl git tar sha256sum; do
  command -v "$t" >/dev/null || { echo "FAIL dependency audit: missing tool: $t" >&2; exit 1; }
done
work="$(mktemp -d)" || exit 1
trap 'rm -rf "$work"' EXIT

list=scripts/verify/accepted-advisories.txt
today="$(date -u +%F)"
declare -A accepted=()
[ -f "$list" ] || bad "$list is missing"
while read -r id where expires reason || [ -n "$id" ]; do
  case "$id" in ''|'#'*) continue ;; esac
  if ! [[ "$expires" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]] || [ -z "$reason" ]; then
    bad "$list: want '<id> <where> <YYYY-MM-DD> <reason>': $id $where $expires $reason"
  elif [[ "$expires" < "$today" ]]; then
    bad "$list: $id ($where) expired on $expires: fix it, or decide again"
  else
    accepted["$where $id"]="$expires"
  fi
done < <(cat "$list")

# judge <label> <report> <jq: is it a complete report?> <jq: "id<tab>what" per advisory>
# The tools' exit codes do not tell "vulnerable" from "no database", so the report decides:
# one that is missing or cut short is a failure, never a pass.
judge() {
  # An advisory is accepted for one audit, named by the last word of its label.
  local label="$1" report="$2" complete="$3" advisories="$4" found id what until n=0
  if ! jq -es "$complete" <<<"$report" >/dev/null 2>&1 ||
     ! found="$(jq -rs "[$advisories] | unique[]" <<<"$report")"; then
    bad "$label: could not check"
    return
  fi
  while IFS=$'\t' read -r id what; do
    [ -n "$id" ] || continue
    until="${accepted["${label##* } $id"]:-}"
    if [ -n "$until" ]; then
      echo "accepted until $until: $label: $id $what"
    else
      echo "FAIL $label: $id $what" >&2
      n=$((n + 1))
    fi
  done <<<"$found"
  [ "$n" -gt 0 ] || echo "PASS $label"
}

# ── cargo audit ──
# It reads ignores from .cargo/audit.toml too, which have no reason and no expiry date.
if [ -n "$(git ls-files -- .cargo/audit.toml '*/.cargo/audit.toml')" ]; then
  bad "cargo audit: .cargo/audit.toml is tracked: accept an advisory in $list"
fi
case "$(uname -sm)" in
  'Linux x86_64') target=x86_64-unknown-linux-musl sha="$CARGO_AUDIT_SHA256_X86_64" ;;
  'Linux aarch64') target=aarch64-unknown-linux-gnu sha="$CARGO_AUDIT_SHA256_AARCH64" ;;
  *) target=none sha="" ;;
esac
name="cargo-audit-$target-v$CARGO_AUDIT"
locks="$(git ls-files -- Cargo.lock '*/Cargo.lock')"
if [ -z "$locks" ]; then
  bad "cargo audit: could not check: no tracked Cargo.lock"
elif ! { curl -fsSL --retry 3 -o "$work/cargo-audit.tgz" \
           "https://github.com/rustsec/rustsec/releases/download/cargo-audit/v$CARGO_AUDIT/$name.tgz" &&
         echo "$sha  $work/cargo-audit.tgz" | sha256sum -c - >/dev/null &&
         tar -xzf "$work/cargo-audit.tgz" -C "$work"; }; then
  bad "cargo audit: could not check: cargo-audit $CARGO_AUDIT for $(uname -sm) did not install"
else
  while IFS= read -r lock; do
    # A database of its own, so a stale copy is never what answers.
    judge "cargo audit $lock" \
      "$("$work/$name/cargo-audit" audit --json --db "$work/advisory-db" --file "$lock")" \
      '.[0] | .database["advisory-count"] > 0 and .lockfile["dependency-count"] > 0
         and .vulnerabilities.count == (.vulnerabilities.list | length)' \
      '.[0].vulnerabilities.list[] | "\(.advisory.id)\t\(.package.name) \(.package.version): \(.advisory.title)"'
  done <<<"$locks"
fi

# ── govulncheck ──
go_image="$(sed -n 's/^FROM \(golang@sha256:[0-9a-f]\{64\}\) AS builder$/\1/p' deploy/Dockerfile.control.prod)"
if [ -z "$go_image" ]; then
  bad "govulncheck: could not check: no digest-pinned Go builder in deploy/Dockerfile.control.prod"
else
  # With -format json it exits 0 on findings, so any other exit is a scan that did not finish.
  # The binary is not stripped, unlike the shipped one: without symbols it cannot tell which
  # vulnerable code is linked in.
  report="$(docker run --rm -e CGO_ENABLED=0 -v "$PWD/control-plane:/src:ro" -w /src "$go_image" sh -ec "
    go install golang.org/x/vuln/cmd/govulncheck@$GOVULNCHECK
    govulncheck -format json ./...
    go build -o /tmp/quasar-control ./cmd/quasar-control
    govulncheck -mode=binary -format json /tmp/quasar-control")" || report=""
  judge "govulncheck control-plane" "$report" \
    '[.[] | select(.config)] | length == 2' \
    '.[].finding | select(.trace[0].function) | "\(.osv)\t\(.trace[0].module) \(.trace[0].version): fixed in \(.fixed_version // "no release yet")"'
fi

# ── npm audit ──
for dir in web site; do
  # --offline=false: with npm set offline it reports no vulnerabilities instead of an error.
  judge "npm audit $dir" \
    "$(cd "$dir" && npm audit --json --omit=dev --package-lock-only --offline=false --registry=https://registry.npmjs.org/)" \
    '.[0] | .auditReportVersion == 2 and .metadata.dependencies.total > 0
       and (.metadata.vulnerabilities.total > 0) == ([.vulnerabilities[].via[] | objects] | length > 0)' \
    '.[0].vulnerabilities[].via[] | objects | "\(.url | split("/") | last)\t\(.name) \(.range): \(.title) (\(.severity))"'
done

[ "$failed" -eq 0 ] || { echo "dependency audit: failed" >&2; exit 1; }
echo "dependency audit: ok"

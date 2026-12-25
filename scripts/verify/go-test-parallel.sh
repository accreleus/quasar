#!/usr/bin/env bash
# go-test-parallel.sh: the control-plane Go tests, several packages at once, each
# package against its own database (#919).
#
#   TEST_DATABASE_URL=postgres://user:pass@host:port/db?sslmode=disable \
#     scripts/verify/go-test-parallel.sh [-j N] [-count=1] [-v] [-run <regexp>]
#
# `go test -p 1 ./...` ran one package at a time because every package shares the one
# database and truncates it in setup. Here each package gets a fresh, empty database
# on the same server (its tests migrate it themselves), so packages cannot see each
# other's rows and run side by side. TEST_DATABASE_URL names the server and a database
# the user can connect to; that database is only used to create the others.
#
# GTP_ONLY and GTP_SKIP, extended regexes on the import path, choose a subset of the
# packages, so CI can give a slow package a runner of its own (#928).
#
# The tests run with -json so they can be counted (a -run that matches nothing exits 0). With
# CI_REPORT set, "<executed> <skipped>" is written to that file (ci-count.sh).
#
# Needs `psql`, `flock` and `python3`. -j defaults to the CPU count. The other flags go to every
# `go test`; any other flag is refused, since one that changes which tests or files run (-tags,
# -test.count, -shuffle...) would change the count. Exit status is 1 when any package failed; the
# failed ones are listed last.
set -euo pipefail

jobs="$(nproc)"
if [ "${1:-}" = -j ]; then jobs="$2"; shift 2; fi
: "${TEST_DATABASE_URL:?TEST_DATABASE_URL must name the Postgres server to create the test databases on}"
check=("$@")
while [ "${#check[@]}" -gt 0 ]; do
  case "${check[0]}" in
    -count=1|-v|-run=?*) check=("${check[@]:1}") ;;
    -run) [ "${#check[@]}" -ge 2 ] && check=("${check[@]:2}") || check=(-run=) ;;
    *) echo "go-test-parallel: go test flag not allowed here: ${check[0]} (allowed: -count=1, -v, -run <regexp>)" >&2; exit 2 ;;
  esac
done
# GOFLAGS reaches every go test too: the same flags, and only the build flags that pick no tests.
read -ra check <<<"${GOFLAGS:-}"
for flag in ${check[@]+"${check[@]}"}; do
  case "$flag" in
    -count=1|-v|-run=?*|-mod=*|-modcacherw|-buildvcs=*|-trimpath) ;;
    *) echo "go-test-parallel: GOFLAGS carries a flag not allowed here: $flag" >&2; exit 2 ;;
  esac
done
for tool in psql flock go python3; do
  command -v "$tool" >/dev/null || { echo "go-test-parallel: $tool is required" >&2; exit 2; }
done

report="${CI_REPORT:-}"
unset CI_REPORT   # a test must not inherit it
GTP_HERE="$(cd "$(dirname "$0")" && pwd)"
export GTP_HERE
cd "$GTP_HERE/../../control-plane"

# postgres://u:p@h:port/db?query -> server part, database, query (kept for every database).
case "$TEST_DATABASE_URL" in
  postgres://*/*|postgresql://*/*) ;;
  *) echo "go-test-parallel: TEST_DATABASE_URL must be postgres://user:pass@host:port/db[?...]" >&2; exit 2 ;;
esac
url="${TEST_DATABASE_URL%%\?*}"
query=""
case "$TEST_DATABASE_URL" in *\?*) query="?${TEST_DATABASE_URL#*\?}" ;; esac
export GTP_SERVER="${url%/*}" GTP_QUERY="$query"
GTP_LOGS="$(mktemp -d)"
export GTP_LOGS
trap 'rm -rf "$GTP_LOGS"' EXIT

# Packages that have tests, the ones with the most test files first so the long ones
# start early and do not finish alone at the end.
go list -f '{{if or .TestGoFiles .XTestGoFiles}}{{len .TestGoFiles}} {{len .XTestGoFiles}} {{.ImportPath}}{{end}}' ./... |
  awk 'NF == 3 { print $1 + $2, $3 }' | sort -rn | cut -d' ' -f2 > "$GTP_LOGS/packages"
if [ -n "${GTP_ONLY:-}" ]; then grep -E "$GTP_ONLY" "$GTP_LOGS/packages" > "$GTP_LOGS/picked" || true; mv "$GTP_LOGS/picked" "$GTP_LOGS/packages"; fi
if [ -n "${GTP_SKIP:-}" ]; then grep -vE "$GTP_SKIP" "$GTP_LOGS/packages" > "$GTP_LOGS/picked" || true; mv "$GTP_LOGS/picked" "$GTP_LOGS/packages"; fi
[ -s "$GTP_LOGS/packages" ] || { echo "go-test-parallel: no test packages found (GTP_ONLY='${GTP_ONLY:-}' GTP_SKIP='${GTP_SKIP:-}')" >&2; exit 2; }

# The packages share one server, so a test that reads the server-wide views
# (pg_stat_activity, pg_locks) sees the other packages' sessions too and can stop waiting
# on someone else's lock. Each read must be scoped, in the rest of its SQL string, to its
# own database (current_database()) or a known backend (pid = $n). Go and SQL line
# comments are dropped first so a comment cannot satisfy the rule.
unscoped="$(find . -name '*_test.go' -exec perl -0777 -ne '
  s#//[^\n]*##g; s#--[^\n]*##g;
  while (/(?:FROM|JOIN)\s+pg_(?:stat_activity|locks)\b(?=([^`"]*))/g) {
    my $rest = $1;
    next if $rest =~ /current_database\(\)|\bpid\s*=\s*\$/;
    my $line = 1 + (substr($_, 0, $-[0]) =~ tr/\n//);
    print "$ARGV:$line\n";
  }' {} +)"
if [ -n "$unscoped" ]; then
  echo "go-test-parallel: these reads of pg_stat_activity/pg_locks are not scoped to current_database():" >&2
  while IFS= read -r u; do echo "  $u" >&2; done <<<"$unscoped"
  exit 2
fi

# Distinct database names, or two packages would share one.
names="$(sed 's#^.*/control-plane/##' "$GTP_LOGS/packages" | tr -c '[:alnum:]\n' '_' | tr '[:upper:]' '[:lower:]' | sed 's/^/gtp_/' | cut -c1-63)"
dupes="$(sort <<<"$names" | uniq -d)"
[ -z "$dupes" ] || { echo "go-test-parallel: two packages map to one database name: $dupes" >&2; exit 2; }

run_package() {
  local pkg=$1; shift
  # A database name from the package path: lower case, [a-z0-9_], at most 63 bytes.
  local db
  db="gtp_$(printf '%s' "${pkg#*/control-plane/}" | tr -c '[:alnum:]' '_' | tr '[:upper:]' '[:lower:]')"
  db="${db:0:63}"
  local log="$GTP_LOGS/$db.log" rc=0
  local json="$GTP_LOGS/$db.json"
  {
    PGOPTIONS="-c client_min_messages=warning" psql "$TEST_DATABASE_URL" -X -q -v ON_ERROR_STOP=1 \
      -c "DROP DATABASE IF EXISTS $db WITH (FORCE)" -c "CREATE DATABASE $db" &&
      TEST_DATABASE_URL="$GTP_SERVER/$db$GTP_QUERY" go test -json "$@" "$pkg"
  } >"$json" 2>&1 || rc=$?
  python3 "$GTP_HERE/ci-go-json.py" "$json" "$GTP_LOGS/$db.counts" "$pkg" >"$log" 2>&1 || rc=1
  # One package's output at a time, never interleaved with another's.
  flock "$GTP_LOGS/.print" cat "$log"
  # The record that this worker got here: one that was killed leaves none.
  echo "$pkg $rc" >> "$GTP_LOGS/finished"
  [ "$rc" -eq 0 ]
}
export -f run_package

start=$SECONDS
# Compile every test binary first, at full parallelism: a compile error stops here with
# one message instead of in whichever packages it reaches, and the timed runs below do not
# share the CPU with compilers. -run '^$' runs no test, only each package's TestMain.
mapfile -t picked < "$GTP_LOGS/packages"
if ! go test "$@" -run '^$' "${picked[@]}" > "$GTP_LOGS/build.log" 2>&1; then
  cat "$GTP_LOGS/build.log"
  echo "go-test-parallel: the test binaries did not build (or a TestMain failed)" >&2
  exit 1
fi
echo "go-test-parallel: test binaries built in $((SECONDS - start)) s"
fanout=0
xargs -P "$jobs" -I{} bash -c 'run_package "$@"' _ {} "$@" < "$GTP_LOGS/packages" || fanout=$?
echo "go-test-parallel: $(wc -l < "$GTP_LOGS/packages") package(s) $jobs at a time ($((SECONDS - start)) s)"
touch "$GTP_LOGS/finished"
failed="$(awk '$2 != 0 { print "  " $1 }' "$GTP_LOGS/finished" | sort)"
[ -z "$failed" ] || printf 'go-test-parallel: FAILED packages:\n%s\n' "$failed"
# Every package finished (and wrote its counts): one that never ran, or whose worker died, is not green.
lost="$(cut -d' ' -f1 "$GTP_LOGS/finished" | sort | comm -3 - <(sort "$GTP_LOGS/packages") | tr -d '\t')"
[ -z "$lost" ] || printf 'go-test-parallel: did not finish exactly once:\n%s\n' "$lost" >&2
[ "$fanout" -eq 0 ] || echo "go-test-parallel: a worker failed (xargs exit $fanout)" >&2
[ -z "$failed$lost" ] && [ "$fanout" -eq 0 ] || exit 1
read -r executed skipped < <(cat "$GTP_LOGS"/*.counts | awk '{ e += $1; s += $2 } END { printf "%d %d\n", e, s }')
echo "go-test-parallel: tests: $executed executed, $skipped skipped"
[ -z "$report" ] || echo "$executed $skipped" > "$report"

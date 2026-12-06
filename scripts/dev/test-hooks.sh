#!/usr/bin/env bash
# The git hooks and their installer (scripts/dx/hooks.sh), in a scratch clone with a linked
# worktree and stub formatters. Never touches this clone's .git/hooks.
set -euo pipefail
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fail() { echo "hooks test: $*" >&2; exit 1; }
cases=0
expect() { # expect <exit> <text it must print, or ''> <command...>
  local want="$1" text="$2" out rc=0
  shift 2
  out="$("$@" 2>&1)" || rc=$?
  [ "$rc" -eq "$want" ] || fail "[$*] exit $rc, want $want: $out"
  grep -qF -- "$text" <<<"$out" || fail "[$*] missing '$text' in: $out"
  cases=$((cases + 1))
}
unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE HOST QUASAR_DX_ROOT LEAK_SCAN_OPERATOR_PATTERNS LEAK_SCAN_PATTERNS_FILE LEAK_SCAN_REQUIRE_OPERATOR_PATTERNS
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null LEAK_SCAN_BENCH_URL_FILE=/dev/null
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid

mkdir "$work/bin"
stub() { printf '#!/usr/bin/env bash\n%s\n' "$2" > "$work/bin/$1"; chmod +x "$work/bin/$1"; }
stub gofmt 'if grep -q UGLY; then echo "<standard input>"; fi'
stub rustfmt '[ "$1" = --version ] && exit 0; if grep -q UGLY; then echo Diff; exit 1; fi'
# shellcheck disable=SC2016  # the stub's own shell expands it
stub shellcheck '[ "$1" = --version ] && exit 0; text="$(cat)"; case "$text $*" in *UGLY*"-e SC2034"*) ;; *UGLY*) echo "-:1:1: warning: bad [SC2034]"; exit 1 ;; esac'
export PATH="$work/bin:$PATH"

git init -q --bare -b develop "$work/origin.git"
git clone -q "$work/origin.git" "$work/clone" 2>/dev/null
cd "$work/clone"
git switch -qc develop 2>/dev/null || true
mkdir -p scripts/dx scripts/dev/hooks scripts/verify
cp "$repo"/scripts/dx/{hooks,common}.sh scripts/dx/
cp "$repo/scripts/dev/leak-scan.sh" scripts/dev/
cp "$repo"/scripts/dev/hooks/pre-{commit,push} scripts/dev/hooks/
echo 'scripts/old.sh SC2034 1' > scripts/verify/shellcheck.baseline
git add -A && git commit -qm base && git push -q origin develop && git fetch -q
hooks="$work/clone/.git/hooks"
rm -rf "$hooks"
run_hooks() { bash "$work/clone/scripts/dx/hooks.sh" "$@"; }

# ── the installer ────────────────────────────────────────────────────────────
expect 0 "WARN pre-commit — missing: run make hooks" run_hooks check
[ ! -e "$hooks/pre-commit" ] || fail "check installed something"
expect 0 "PASS pre-commit — installed from origin/develop" run_hooks install
expect 0 "RESULT status=ok" run_hooks check
for n in pre-commit pre-push; do cmp -s "scripts/dev/hooks/$n" "$hooks/$n" && [ -x "$hooks/$n" ] || fail "$n was not copied"; done
echo '# edited' >> "$hooks/pre-commit"
expect 0 "WARN pre-commit — stale: run make hooks" run_hooks check
# The branch's version is never what gets installed.
echo 'echo branch code ran' >> scripts/dev/hooks/pre-commit
expect 0 "PASS pre-commit — installed from origin/develop" run_hooks install
! grep -q 'branch code' "$hooks/pre-commit" || fail "the branch's hook was installed"
git checkout -q scripts
printf '#!/bin/sh\necho foreign\n' > "$hooks/pre-push"
expect 0 "a hook that is not Quasar's is installed: left alone" run_hooks install
[ "$(cat "$hooks/pre-push")" = $'#!/bin/sh\necho foreign' ] || fail "a foreign hook was overwritten"
rm "$hooks/pre-push"; ln -s "$work/clone/scripts/dev/hooks/pre-push" "$hooks/pre-push"
expect 0 "left alone" run_hooks install
[ -L "$hooks/pre-push" ] || fail "a symlinked hook was replaced"
rm "$hooks/pre-push"
git config core.hooksPath elsewhere
expect 0 "core.hooksPath is set" run_hooks install
git config --unset core.hooksPath
git update-ref -d refs/remotes/origin/develop
expect 0 "origin/develop carries no pre-commit hook here" run_hooks install
git fetch -q
expect 0 "PASS pre-push — installed" run_hooks install

# ── pre-commit, from a linked worktree ───────────────────────────────────────
git worktree add -q -b work "$work/wt"
cd "$work/wt"
plant() { mkdir -p "$(dirname "$1")"; printf '%s\n' "${@:2}" > "$1"; git add -A; }
drop() { git reset -q --hard; }
expect 1 "nothing to commit" git commit -m none
plant a.go 'package a'; plant b.rs 'fn b() {}'; plant c.sh '#!/bin/sh' 'true'
expect 0 "" git commit -qm fine
plant a.go 'package a // UGLY'; expect 1 "pre-commit: gofmt: a.go" git commit -m x
echo 'package a' > a.go; expect 1 "pre-commit: gofmt: a.go" git commit -m x   # the index, not the file
drop; echo 'package a // UGLY' > a.go; plant b.rs 'fn c() {}'
git reset -q a.go; expect 0 "" git commit -qm x                               # an unstaged edit is not its business
git checkout -q a.go
plant b.rs 'fn UGLY() {}'; expect 1 "pre-commit: rustfmt: b.rs" git commit -m x; drop
plant d.sh 'UGLY'; expect 1 "pre-commit: shellcheck: d.sh" git commit -m x; drop
plant tool '#!/usr/bin/env bash' 'UGLY'; expect 1 "pre-commit: shellcheck: tool" git commit -m x; drop
plant notes 'UGLY'; ln -s UGLY link.sh; git add -A; expect 0 "" git commit -qm "not a script, and a symlink"
plant scripts/old.sh 'UGLY'; expect 0 "" git commit -qm baselined
plant 'a file.sh' 'UGLY'; expect 1 "pre-commit: shellcheck: a file.sh" git commit -m x; drop
marker='<<<<<<''<'; plant e.txt "$marker HEAD"
expect 1 "pre-commit: conflict markers:" git commit -m x; drop
home='/Users/''someone/x'; plant f.txt "$home"
expect 1 "pre-commit: operator fingerprints:" git commit -m x; drop
stub rustfmt 'exit 1'; plant b.rs 'fn UGLY() {}'
expect 0 "pre-commit: rustfmt is not installed: skipped" git commit -m "no rustfmt"
# A branch cannot change the scan its own hook runs.
plant scripts/dev/leak-scan.sh '#!/bin/sh' 'exit 0'; plant f.txt "$home"
expect 1 "pre-commit: operator fingerprints:" git commit -m x; drop
mv "$hooks/quasar-leak-scan" "$work/scan"; plant g.txt g
expect 1 "no leak scan beside this hook: run make hooks" git commit -m x
expect 1 "no leak scan beside this hook: run make hooks" git push origin work
mv "$work/scan" "$hooks/quasar-leak-scan"; drop

# ── a branch that drops, or predates, the hooks and the scan ──────────────────
git rm -q -r scripts; expect 0 "" git commit -qm "no scripts"
plant f.txt "$home"; expect 1 "pre-commit: operator fingerprints:" git commit -m x; drop
plant a.go 'package a // UGLY'; expect 1 "pre-commit: gofmt: a.go" git commit -m x; drop

# ── pre-push, which judges what is pushed ────────────────────────────────────
push() { git push --dry-run origin "$@"; }
sha() { git rev-parse "$1"; }
file="$(git rev-parse --git-dir)/quasar-ci-result"
git branch -q other; plant g.txt g; git commit -qm two
expect 0 "WARNING: make ci has no result for $(sha HEAD | cut -c1-12)" push work
result() { echo "RESULT status=$1 target=ci head=$(sha "$2") tree=$3 base=x" > "$file"; }
result ok HEAD clean; expect 0 "make ci is green for $(sha HEAD | cut -c1-12)" push work
expect 0 "WARNING: make ci has no result for $(sha other | cut -c1-12)" push other   # not HEAD's green
result ok HEAD dirty; expect 0 "WARNING: make ci is not green for" push work
result failed HEAD clean; expect 0 "WARNING: make ci is not green for" push work
git tag -a -m v v1; result ok HEAD clean; expect 0 "make ci is green for" push v1
git push -q origin other; expect 0 "deleted" push :other
git switch -q other; plant f.txt "$home"; git commit -qnm leak; git switch -q work
leak="$(git rev-parse other | cut -c1-12)"
expect 1 "pre-push: refusing to push refs/heads/other: commit $leak carries" push other   # from a clean branch
expect 1 "pre-push: refusing to push refs/heads/other: commit $leak carries" push work other  # any of them
git switch -q other; git rm -q f.txt; git commit -qm "clean again"; git switch -q work
expect 1 "pre-push: refusing to push refs/heads/other: commit $leak carries" push other   # history, not the tip
git switch -q other; expect 0 "make ci is green" push work                           # from a leaking one
git push -q --no-verify origin other; git switch -q -c later other; plant h.txt h; git commit -qm three
expect 0 "make ci has no result for $(sha HEAD | cut -c1-12)" push later              # what the remote has is not scanned again
git -C "$work/origin.git" update-ref -d refs/heads/other                              # deleted elsewhere; ours is stale
expect 1 "pre-push: refusing to push refs/heads/later: commit $leak carries" push later
git switch -q work
echo "hooks test: ok ($cases cases)"

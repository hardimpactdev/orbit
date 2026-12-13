#!/usr/bin/env bash
# The combined repository's Orbit task check (a Project's task_check), for Linux Instance containers:
#
#   cd /srv/workspace && monorepo/task-check.sh                     # base: refs/remotes/origin/main
#   cd /srv/workspace && TASK_CHECK_BASE=<40-hex commit> monorepo/task-check.sh
#   cd /srv/workspace && monorepo/task-check.sh --plan              # print the selection only
#
# Orbit runs task_check with non-login bash -e in the Instance's application folder (`/srv/workspace/<root>`,
# a `docs` root override included), with HOME and USER set and no profile loaded. So this script reads no
# profile: PATH is Orbit's read-only runtime folder, the Instance user's rustup toolchains, the system and
# Homebrew, in that order. It selects Python 3.11+ explicitly (a Mac's /usr/bin/python3 is older) and puts a
# private `python3` link to it first on PATH, so every step and nested tool that runs bare python3 uses it. It requires
# git, cargo, rustup and node, resolves the base with checked assignments, and runs
# `monorepo/check.py run --strict` on base's merge base..HEAD. The strict run fails a missing tool,
# an empty selection or a run where no step executed, and reports platform and live steps as
# inapplicable, never as passed. A task check never replaces CI's hosted Required checks.
set -euo pipefail

fail() { printf 'task-check: %s\n' "$*" >&2; exit 1; }

mode=run
case "$#:${1:-}" in
  0:) ;;
  1:--plan) mode=plan ;;
  *) printf 'usage: %s [--plan]\n' "$0" >&2; exit 2 ;;
esac

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
cd "$root"

[ -n "${HOME:-}" ] || fail "HOME is not set"
export PATH="/opt/orbit-runtime/bin:$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin:/opt/homebrew/bin"

python=""
for name in python3.15 python3.14 python3.13 python3.12 python3.11 python3; do
  candidate=$(command -v "$name") || continue
  if "$candidate" -c 'import sys; sys.exit(sys.version_info < (3, 11))' 2>/dev/null; then
    python=$candidate
    break
  fi
done
[ -n "$python" ] || fail "needs Python 3.11 or later (python3 is $(python3 --version 2>&1 || echo missing))"
for tool in git cargo rustup node; do
  command -v "$tool" >/dev/null || fail "needs $tool on $PATH"
done

head=$(git rev-parse --verify --quiet 'HEAD^{commit}') || fail "HEAD is not a commit"
if [ -n "${TASK_CHECK_BASE:-}" ]; then
  [[ "$TASK_CHECK_BASE" =~ ^[0-9a-f]{40}$ ]] ||
    fail "TASK_CHECK_BASE must be a full 40-character commit id, not $(printf '%q' "$TASK_CHECK_BASE")"
  base=$(git rev-parse --verify --quiet --end-of-options "$TASK_CHECK_BASE^{commit}") ||
    fail "TASK_CHECK_BASE $TASK_CHECK_BASE is not a commit in this clone"
  source="TASK_CHECK_BASE"
else
  base=$(git rev-parse --verify --quiet --end-of-options 'refs/remotes/origin/main^{commit}') ||
    fail "no refs/remotes/origin/main in this clone (another remote branch is never used instead): fetch main, or set TASK_CHECK_BASE to a trusted commit id"
  source="refs/remotes/origin/main"
fi
merge=$(git merge-base "$base" "$head") || fail "HEAD $head shares no history with $source ($base)"
[ "$merge" != "$head" ] || fail "HEAD $head is already in $source ($base): no commit to check"

# Steps and the tools they start call `python3` by name: a private link makes that the selected Python.
shim=$(mktemp -d "${TMPDIR:-/tmp}/task-check.XXXXXX")
trap 'rm -rf "$shim"' EXIT
ln -s "$python" "$shim/python3"
export PATH="$shim:$PATH"

printf 'task-check: %s..%s (merge base of %s %s and HEAD; %s)\n' "$merge" "$head" "$source" "$base" "$python"
status=0
if [ "$mode" = plan ]; then
  "$python" -I monorepo/check.py plan --diff "$merge..$head" || status=$?
else
  "$python" -I monorepo/check.py run --strict --diff "$merge..$head" || status=$?
fi
exit "$status"

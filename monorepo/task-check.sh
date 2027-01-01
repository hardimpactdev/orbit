#!/usr/bin/env bash
# Orbit runs this project check automatically at handoff. It always selects the `--task-check` profile.
# Use `--plan` to inspect the selection.
#
#   cd /srv/workspace && monorepo/task-check.sh                     # base: refs/remotes/origin/main
#   cd /srv/workspace && TASK_CHECK_BASE=<40-hex commit> monorepo/task-check.sh
#   cd /srv/workspace && monorepo/task-check.sh --plan              # print the selection only
#   cd /srv/workspace && monorepo/task-check.sh --report <file>     # also write check.py's JSON report
#
# Exit codes: 0 every check passed, 1 an executed check failed (including a stale base behind refs/remotes/origin/main
# or TASK_CHECK_BASE), 2 a setup, infrastructure or usage failure (check.py's contract; a check failure wins when both
# occur). With --report, a failure of this script before check.py runs writes a report of the same shape, with that
# failure as its only step.
#
# Orbit runs task_check with bash -e in the Instance's application folder (`/srv/workspace/<root>`, a `docs`
# root override included). On Linux the launcher starts from a fresh environment (HOME, USER, Conn Server's unit
# variables and the system PATH) and sources Orbit's runtime profile, which puts Orbit's runtime folders first. On a
# Mac, `vmpal exec` runs it with the guest account's tool folders and Homebrew ahead of the system. This script reads
# no profile and keeps that environment: PATH is the launcher's own PATH in its order, so Orbit's managed runtime
# keeps its precedence, then any of the user's tool folders it lacks (`~/.vite-plus/bin`, `~/.local/bin`, rustup's
# `~/.cargo/bin`, `~/.bun/bin`), then Orbit's runtime, the system and Homebrew, each folder once and only absolute ones. It selects Python 3.11+ explicitly
# (a Mac's /usr/bin/python3 is older) and puts a private `python3` link to it first on PATH, so every step and nested
# tool that runs bare python3 uses it. It requires git, cargo, rustup and node, resolves the base with checked
# assignments, and runs `monorepo/check.py run --strict --task-check --since <merge base>`: the branch's commits plus
# staged, unstaged and untracked changes, so nothing has to be committed first. In a clean tree that is merge base..HEAD.
# It never edits a tracked file, and runs builds and tests one at a time. The strict run fails
# a missing tool, an empty selection or a run where no step executed, and reports platform and live steps as
# inapplicable, never as passed. --task-check runs contracts/check-hub-api.sh when a Hub API input changed, and skips, as
# `skipped` with its reason, the multi-target, release and negative-proof steps hosted CI runs on its parallel runners
# (check.py's TASK_CHECK_DEFERRED). A task check never
# replaces CI's hosted Required checks.
set -euo pipefail

usage() { printf 'usage: %s [--plan | --report <file>]\n' "$0" >&2; exit 2; }

mode=run
report=""
case "$#:${1:-}" in
  0:) report=${ORBIT_CHECK_REPORT_PATH:-} ;;
  1:--plan) mode=plan ;;
  2:--report) report=$2 ;;
  *) usage ;;
esac
# Nested checks must not overwrite this run’s report.
unset ORBIT_CHECK_REPORT_PATH
[ "$mode" = plan ] || [ "$#" -eq 0 ] || [ -n "$report" ] || usage
# The report path is the caller's: a relative one is resolved against the folder the script started in.
case "$report" in
  "" | /*) ;;
  *) here=$(pwd -P) || { printf 'task-check: cannot resolve the current folder for the report %s\n' "$report" >&2; exit 2; }
     report=$here/$report ;;
esac

head=""
# JSON string contents: backslashes and quotes escaped, control characters as spaces.
json_text() {
  printf '%s' "$1" | tr '\000-\037' ' ' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}
write_failure_report() {
  local status=$1 code=$2 check_count=$3 setup_count=$4 step=$5 failure=$6 message=$7
  if [ -n "$report" ]; then
    local head_json=null
    [ -z "$head" ] || head_json="\"$head\""
    printf '{\n  "head": %s,\n  "status": "%s",\n  "exit_code": %s,\n  "failures": {"check": %s, "setup": %s},\n  "steps": [\n    {"group": "task-check", "step": "%s", "result": "failed", "failure": "%s", "message": "%s"}\n  ]\n}\n' \
      "$head_json" "$status" "$code" "$check_count" "$setup_count" "$step" "$failure" "$(json_text "$message")" >"$report" ||
      printf 'task-check: cannot write the report %s\n' "$report" >&2
  fi
}
# A setup failure before check.py ran: exit 2, with --report a report of check.py's shape.
fail() {
  printf 'task-check: %s\n' "$*" >&2
  write_failure_report setup_failure 2 0 1 setup setup "$*"
  exit 2
}
# A check failure detected before check.py ran (such as a branch behind its base): exit 1, with --report a check_failure report.
fail_check() {
  printf 'task-check: %s\n' "$*" >&2
  write_failure_report check_failure 1 1 0 "base current" check "$*"
  exit 1
}

unset CDPATH
# Every setup step fails through `fail` (exit 2, with its report), never through `set -e` (exit 1, no report).
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P) || fail "cannot resolve the checkout from $0"
cd "$root" || fail "cannot change to the checkout $root"

case "${HOME:-}" in
  /*) ;;
  *) fail "HOME is not an absolute path" ;;
esac
# The launcher's PATH first (Orbit's runtime profile, then the system, on Linux; the user's tool folders, Homebrew
# and the system on a Mac), then the user's tool folders it lacks, then the fallbacks: each folder once, in that order. A relative or empty entry (the current folder) is dropped.
path=""
add_path() {
  case "$1" in
    /*) case ":$path:" in *":$1:"*) ;; *) path=${path:+$path:}$1 ;; esac ;;
  esac
}
rest=${PATH:-}:
while [ -n "$rest" ]; do
  add_path "${rest%%:*}"
  rest=${rest#*:}
done
for dir in "$HOME/.vite-plus/bin" "$HOME/.local/bin" "$HOME/.local/share/orbit-python/bin" "$HOME/.cargo/bin" "$HOME/.bun/bin"; do add_path "$dir"; done
for dir in /opt/orbit-runtime/bin /usr/local/bin /usr/bin /bin /opt/homebrew/bin /opt/homebrew/sbin; do add_path "$dir"; done
export PATH=$path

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
# Untracked files count whatever the user's status.showUntrackedFiles says.
changes=$(git --no-optional-locks status --porcelain --untracked-files=normal) || fail "cannot read the working tree's changes"
[ "$merge" != "$head" ] || [ -n "$changes" ] ||
  fail "HEAD $head is already in $source ($base) and the working tree is clean: nothing to check"
if [ "$merge" != "$base" ]; then
  behind=$(git rev-list --count "$merge..$base") || fail "cannot count commits between $merge and $base"
  fail_check "HEAD $head is $behind commit(s) behind $source ($base; merge base $merge): merge $source into this branch and re-run"
fi

# Steps and the tools they start call `python3` by name: a private link makes that the selected Python.
shim=$(mktemp -d "${TMPDIR:-/tmp}/task-check.XXXXXX") || fail "cannot create a temporary folder in ${TMPDIR:-/tmp}"
trap 'rm -rf "$shim"' EXIT
ln -s "$python" "$shim/python3" || fail "cannot link python3 to $python in $shim"
export PATH="$shim:$PATH"

printf 'task-check: %s..%s%s (merge base of %s %s and HEAD; %s)\n' "$merge" "$head" "${changes:+ plus uncommitted changes}" "$source" "$base" "$python"
status=0
if [ "$mode" = plan ]; then
  "$python" -I monorepo/check.py plan --task-check --since "$merge" || status=$?
else
  # A stale report never stands for this run: check.py fills the emptied file.
  if [ -n "$report" ]; then : >"$report" || { r=$report; report=""; fail "cannot write the report $r"; }; fi
  "$python" -I monorepo/check.py run --strict --task-check --since "$merge" ${report:+--report "$report"} || status=$?
fi
case "$status" in
  0 | 1 | 2) ;;
  *) fail "check.py ended with status $status (killed or crashed): no verdict" ;;
esac
# A run that wrote no report ended before its verdict (a crash): never a check failure.
if [ -n "$report" ] && [ "$mode" = run ] && [ ! -s "$report" ]; then
  fail "check.py exited $status without writing the report $report: no verdict"
fi
exit "$status"

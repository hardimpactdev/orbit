#!/usr/bin/env bash
# The required run of the annotation overlay browser tests (CI's conn-checks.yml):
#
#   crates/conn-panel-browser/run-overlay-browser-tests.sh <browser> [<test file>]
#
# Passes <browser> as CONN_OVERLAY_TEST_CHROME with CONN_OVERLAY_TEST_REQUIRE=1, so the suite fails
# instead of skipping when the browser or WebSocket is missing. Then fails unless at least one
# case ran and every case passed: no skip, no todo, no failure. A plain local
# `node --test ...browser_annotation_overlay.test.mjs` still skips without a browser.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
fail() { printf 'overlay browser tests: %s\n' "$*" >&2; exit 1; }
[ $# -ge 1 ] && [ $# -le 2 ] || { echo "usage: $0 <browser> [<test file>]" >&2; exit 2; }
browser=$1
suite=${2:-$here/src/browser_annotation_overlay.test.mjs}
[ -n "$browser" ] && [ -x "$browser" ] && [ ! -d "$browser" ] || fail "no browser at ${browser:-<empty>}"

log=$(mktemp "${TMPDIR:-/tmp}/overlay-browser-tests.XXXXXX")
trap 'rm -f "$log"' EXIT
status=0
# The file runs directly (not `node --test`, which counts a file without cases as one passing
# test), so the summary counts only its cases. A test runner above this one (NODE_TEST_CONTEXT)
# would change how it reports, so that is cleared.
env -u NODE_TEST_CONTEXT CONN_OVERLAY_TEST_CHROME="$browser" CONN_OVERLAY_TEST_REQUIRE=1 \
  node --test-reporter=tap "$suite" >"$log" 2>&1 || status=$?
cat "$log"
[ "$status" -eq 0 ] || fail "the suite exited $status"
count() { sed -n "s/^# $1 \([0-9][0-9]*\)$/\1/p" "$log" | tail -1; }
tests=$(count tests) pass=$(count pass) skipped=$(count skipped) todo=$(count todo)
[ -n "$tests" ] && [ "$tests" -gt 0 ] || fail "no test case ran"
[ -n "$pass" ] && [ -n "$skipped" ] && [ -n "$todo" ] || fail "no test summary"
[ "$skipped" -eq 0 ] && [ "$todo" -eq 0 ] || fail "$skipped skipped and $todo todo of $tests"
[ "$pass" -eq "$tests" ] || fail "$pass of $tests passed"
if grep -Eq '^ *(not )?ok .*# (SKIP|TODO)' "$log"; then fail "a case was skipped"; fi
echo "overlay browser tests: $pass of $tests passed with $browser"

# Shared by contracts/check-hub-api.sh and contracts/check-hub-negative.sh. Source it, do
# not run it. It sets `repo` and the cargo command, and defines the helpers both scripts use.
#
# Cargo: with CI=true (hosted CI) plain `cargo`, jobs left to cargo. Otherwise (Beast, Shark)
# dev/cargo.sh at -j2, which queues on the host's build slots. CHECK_HUB_API_CARGO=<command>
# overrides either.
# shellcheck shell=bash

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
crate_rel=conn/apps/server/crates/conn-hub-api
# shellcheck disable=SC2034 # used by check-hub-api.sh, which sources this file
crate="$repo/$crate_rel"

if [ -n "${CHECK_HUB_API_CARGO:-}" ]; then
  cargo_cmd=("$CHECK_HUB_API_CARGO")
  jobs=()
elif [ "${CI:-}" = "true" ]; then
  cargo_cmd=(cargo)
  jobs=()
else
  cargo_cmd=("$repo/dev/cargo.sh")
  jobs=(-j2)
fi
export CARGO_INCREMENTAL=0

# negative_targets: sets `negative_root`, the one folder every negative proof's build uses
# (target/hub-negative/, or CHECK_HUB_NEGATIVE_TARGET), and refuses a relative one or one
# inside the checkout that Git does not ignore. No negative build shares the checkout's targets.
negative_targets() {
  negative_root="${CHECK_HUB_NEGATIVE_TARGET:-$repo/target/hub-negative}"
  case "$negative_root" in /*) ;; *) fail "CHECK_HUB_NEGATIVE_TARGET must be absolute: $negative_root" ;; esac
  case "$negative_root/" in
    "$repo"/*) git -C "$repo" check-ignore -q --no-index "${negative_root#"$repo"/}/probe" ||
      fail "$negative_root is inside the checkout and not ignored by Git" ;;
  esac
}

say() { printf '== %s\n' "$*"; }
fail() { printf '%s: %s\n' "${0##*/}" "$*" >&2; exit 1; }
sha() { sha256sum "$1" | cut -d' ' -f1; }
# run_in <dir> <cargo args...>: cargo from <dir>, so <dir>'s rust-toolchain.toml and Cargo.lock apply.
run_in() {
  local dir=$1
  shift
  (cd "$dir" && "${cargo_cmd[@]}" "$@")
}
crate_tests() { # crate_tests <crate dir> <target> [cargo test args...]
  local dir=$1 tgt=$2
  shift 2
  CARGO_TARGET_DIR="$tgt" run_in "$dir" test --locked "${jobs[@]}" "$@"
}
# expect_ran <log> <test names...>: each named test ran and passed, so a renamed test cannot
# silently match nothing.
expect_ran() {
  local log=$1 name
  shift
  for name in "$@"; do
    grep -Eq "^test (.*::)?$name \.\.\. ok$" "$log" || { cat "$log"; fail "$name did not run and pass"; }
    echo "   ok  $name"
  done
}
# run_lanes <0|1> <folder> <function...>: each function in its own shell and process group, side by side with 1,
# one after another with 0. A lane's output goes to <folder>/<function>.out and is printed whole, in the given
# order. Every lane runs to its end; then any that failed fails the script. A lane is always a background job:
# called in a condition, it would run without `set -e`.
run_lanes() {
  local side_by_side=$1 folder=$2 lane i
  shift 2
  local names=("$@")
  lane_pids=() lanes_failed=()
  for i in "${!names[@]}"; do
    lane=${names[$i]}
    set -m
    (set +m; SECONDS=0; "$lane"; echo "   ($lane: ${SECONDS}s)") >"$folder/$lane.out" 2>&1 </dev/null &
    lane_pids[i]=$!
    set +m
    [ "$side_by_side" = 1 ] || end_lane "$i" "$folder/$lane.out" "$lane"
  done
  for i in "${!lane_pids[@]}"; do end_lane "$i" "$folder/${names[$i]}.out" "${names[$i]}"; done
  [ "${#lanes_failed[@]}" = 0 ] || fail "failed: ${lanes_failed[*]}"
}
end_lane() { # end_lane <index> <output> <function>
  local status=0
  wait "${lane_pids[$1]}" || status=$?
  unset "lane_pids[$1]"
  cat "$2"
  [ "$status" = 0 ] || { lanes_failed+=("$3"); echo "== FAILED $3 (exit $status)"; }
}
# stop_lanes: for the EXIT trap. An interrupted script leaves no lane's cargo behind.
stop_lanes() {
  local pid
  for pid in "${lane_pids[@]:-}"; do [ -z "$pid" ] || kill -- "-$pid" 2>/dev/null || true; done
}
# exactly_failed <step> <log> <expected failing tests, sorted, space-separated> <diagnostics...>:
# the tests failed on exactly those tests, each binary that failed failed only on them, nothing
# failed to build, and each diagnostic was printed. Names are as cargo prints them (with their
# module path for a library's tests).
exactly_failed() {
  local step=$1 log=$2 expected=$3 message got count
  shift 3
  # Cargo reports a failed test as `error: test failed, ...` (or, with --no-fail-fast, `error: N
  # target(s) failed:`); every other error line is a build or infrastructure failure.
  if grep -E '^error(\[E[0-9]+\])?:|could not compile' "$log" |
    grep -Evq '^error: (test failed, to rerun pass|[0-9]+ targets? failed:)'; then
    cat "$log"; fail "$step failed on a build or infrastructure error, not on the contract"
  fi
  got=$(sed -n 's/^test \(.*\) \.\.\. FAILED$/\1/p' "$log" | sort | tr '\n' ' ')
  [ "$got" = "$expected " ] || { cat "$log"; fail "$step expected exactly [$expected] to fail, got [${got% }]"; }
  count=$(sed -n 's/^test result: FAILED\. [0-9]* passed; \([0-9]*\) failed;.*/\1/p' "$log" | awk '{ n += $1 } END { print n + 0 }')
  [ "$count" = "$(wc -w <<<"$expected")" ] ||
    { cat "$log"; fail "$step: the test binaries reported $count failures, not the named ones"; }
  for message in "$@"; do
    grep -qF -- "$message" "$log" || { cat "$log"; fail "$step failed without the expected diagnostic: $message"; }
  done
  echo "   failed exactly: $expected"
  for message in "$@"; do echo "   diagnostic:     $message"; done
}
# edit_rs <file> <old> <new>: replace exactly one occurrence, or fail.
edit_rs() {
  python3 -I - "$@" <<'EOF' || fail "the edit of $1 did not apply exactly once"
import sys
path, old, new = sys.argv[1:4]
src = open(path).read()
assert src.count(old) == 1, src.count(old)
open(path, "w").write(src.replace(old, new))
EOF
}
# edit_json <file> <python statements on `doc`>: load, edit and rewrite a JSON file in a temp copy.
edit_json() {
  python3 -I - "$@" <<'EOF' || fail "the edit of $1 did not apply"
import json, sys
path, code = sys.argv[1:3]
doc = json.load(open(path))
exec(code, {"doc": doc})
open(path, "w").write(json.dumps(doc, indent=2, ensure_ascii=True) + "\n")
EOF
}
# expect_lines <step> <log> <exit> <want exit> <expected lines, newline-separated> <prefix>: a
# Python checker exited with <want exit> (1: a contract failure; 2 and anything else, such as a
# traceback, fail the step) and printed exactly the expected lines that start with <prefix>.
expect_lines() {
  local step=$1 log=$2 code=$3 want=$4 expected=$5 prefix=$6 got
  [ "$code" = "$want" ] || { cat "$log"; fail "$step exited $code, not $want"; }
  ! grep -q '^Traceback' "$log" || { cat "$log"; fail "$step crashed"; }
  got=$(grep -F -- "$prefix" "$log" | grep -E "^${prefix}" | sort || true)
  [ "$got" = "$(sort <<<"$expected")" ] ||
    { cat "$log"; fail "$step expected exactly these lines:
$expected
got:
$got"; }
  sed 's/^/   refused: /' <<<"$expected"
}

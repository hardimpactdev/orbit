#!/usr/bin/env bash
set -eu
cd "$(dirname "$0")/.."
. tools/check-timeout.sh
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
check_timeout 5 true
status=0
check_timeout 5 bash -c 'exit 7' || status=$?
[ "$status" -eq 7 ]
status=0
check_timeout 1 bash -c '
  trap "" TERM
  echo $$ >"$1/root"
  bash -c '\''trap "" TERM; echo $$ >"$1/child"; exec sleep 120'\'' _ "$1" &
  wait
' _ "$scratch" || status=$?
[ "$status" -eq 124 ]
for file in "$scratch/root" "$scratch/child"; do
  pid="$(cat "$file")"
  if kill -0 "$pid" 2>/dev/null; then
    echo "Timeout left process $pid running" >&2
    exit 1
  fi
done
printf 'PASS: timeout killed the process group; exit codes preserved\n'

# The shared compiler cache starts outside the canary, whose folder it outlives, and before the check.
cat >"$scratch/sccache" <<'STUB'
#!/bin/sh
echo "$1 HOME=$HOME TMPDIR=${TMPDIR:-}" >>"$CACHE_LOG"
exit 2
STUB
chmod +x "$scratch/sccache"
mkdir "$scratch/outer-home" "$scratch/outer-tmp"
CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" \
  CACHE_LOG="$scratch/cache.log" RUSTC_WRAPPER="$scratch/sccache" \
  HOME="$scratch/outer-home" TMPDIR="$scratch/outer-tmp" bash -c '
  group=lint
  . tools/check-lib.sh
  run lint 5 "a build" sh -c '\''echo "build TMPDIR=$TMPDIR" >>"$CACHE_LOG"'\''
  [ "${#passed[@]}" -eq 1 ]
' >/dev/null
[ "$(sed -n 1p "$scratch/cache.log")" = "--start-server HOME=$scratch/outer-home TMPDIR=$scratch/outer-tmp" ]
grep -Eq '^build TMPDIR=/tmp/conn-canary\.' <<<"$(sed -n 2p "$scratch/cache.log")"
printf 'PASS: the compiler cache starts in the caller environment\n'

# Capture the real script's commands without starting any nested checks or builds.
cp tools/check.sh "$scratch/"
cat >"$scratch/check-lib.sh" <<'STUB'
uname() { echo "$test_os"; }
release=unused
run() { printf '%s\n' "$*"; }
skip() { :; }
finish() { :; }
STUB
for mode in default task tools hosted mac; do
  group=rust task=1 defer=1 test_os=Linux
  case "$mode" in
    default) task=0 ;;
    tools) defer=0 ;;
    hosted) group=lint ;;
    mac) test_os=Darwin ;;
  esac
  commands=$(test_os="$test_os" CONN_SERVER_TASK_CHECK="$task" CONN_SERVER_DEFER_RELEASE_TOOLS="$defer" \
    CONN_SERVER_PACKAGES=conn-server bash "$scratch/check.sh" --group "$group")
  flags=--all-targets
  if [ "$mode" != task ] && [ "$mode" != tools ]; then flags="$flags --all-features"; fi
  grep -Fq "cargo clippy --locked -p conn-server $flags -- -D warnings" <<< "$commands"
  grep -Fq 'cargo test check_tests' <<< "$commands"
  if [ "$mode" = task ]; then
    if grep -Fq 'release tools' <<< "$commands"; then exit 1; fi
  else
    grep -Fq 'release tools node --test' <<< "$commands"
  fi
done
fast_commands=$(test_os=Linux CONN_SERVER_TASK_CHECK=1 CONN_SERVER_DEFER_RELEASE_TOOLS=1 \
  CONN_SERVER_PACKAGES=conn-server bash "$scratch/check.sh" --group fast-lint)
grep -Fq 'fast-lint 60 toolchain pin toolchain_pin' <<< "$fast_commands"
grep -Fq 'fast-lint 120 cargo fmt --check cargo fmt --check' <<< "$fast_commands"
grep -Fq 'fast-lint 600 cargo clippy cargo clippy --locked -p conn-server --all-targets -- -D warnings' <<< "$fast_commands"
# Every other check in check.sh stays outside fast-lint so `--group fast-lint` runs only those three.
fast_only=$(awk '$1 == "fast-lint" { print $3, $4 }' <<< "$fast_commands")
expected_fast=$'toolchain pin\ncargo fmt\ncargo clippy'
[ "$fast_only" = "$expected_fast" ]
fast_scoped=$(test_os=Linux CONN_SERVER_TASK_CHECK=1 CONN_SERVER_DEFER_RELEASE_TOOLS=1 \
  CONN_SERVER_PACKAGES=conn-server CONN_SERVER_FMT_PACKAGES="conn-app-db conn-server" \
  bash "$scratch/check.sh" --group fast-lint)
grep -Fq 'fast-lint 120 cargo fmt --check cargo fmt -p conn-app-db -p conn-server -- --check' <<< "$fast_scoped"
fast_none=$(test_os=Linux CONN_SERVER_TASK_CHECK=1 CONN_SERVER_DEFER_RELEASE_TOOLS=1 \
  CONN_SERVER_PACKAGES=conn-server CONN_SERVER_FMT_PACKAGES="__NONE__" \
  bash "$scratch/check.sh" --group fast-lint)
if grep -Fq 'cargo fmt' <<< "$fast_none"; then
  echo "Unexpectedly scheduled cargo fmt when CONN_SERVER_FMT_PACKAGES=__NONE__" >&2
  exit 1
fi
fast_none_only=$(awk '$1 == "fast-lint" { print $3, $4 }' <<< "$fast_none")
expected_fast_none=$'toolchain pin\ncargo clippy'
[ "$fast_none_only" = "$expected_fast_none" ]
printf 'PASS: feature, fast-lint, and release-tool selection in all six profiles\n'

# Verify the doctest crate selector keeps blockquoted/inner-doc/indented/mixed-fence examples and skips plain text fences.
mkdir -p "$scratch/crates/quoted/src" "$scratch/crates/inner/src" "$scratch/crates/indented/src" "$scratch/crates/mixed/src" "$scratch/crates/plain/src"
cat >"$scratch/crates/quoted/src/lib.rs" <<'RS'
/// > ```rust
/// > assert_eq!(2, 1 + 1);
/// > ```
pub fn quoted() {}
RS
cat >"$scratch/crates/inner/src/lib.rs" <<'RS'
#![doc = include_str!("example.md")]
pub fn inner() {}
RS
cat >"$scratch/crates/indented/src/lib.rs" <<'RS'
/// Example:
///
///     assert_eq!(2, 1 + 1);
pub fn indented() {}
RS
cat >"$scratch/crates/mixed/src/lib.rs" <<'RS'
/// ```rust,text
/// assert_eq!(2, 1 + 1);
/// ```
pub fn mixed() {}
RS
cat >"$scratch/crates/plain/src/lib.rs" <<'RS'
/// ```text
/// not rust
/// ```
pub fn plain() {}
RS
scanner=$(sed -n "/packages=\$(cargo metadata/,/^  ' -- /p" tools/check.sh | sed '1d;$d')
selected_docs=$(node -e "$scanner" -- --workspace <<JSON
{"packages":[
  {"name":"quoted","manifest_path":"$scratch/crates/quoted/Cargo.toml","targets":[{"doctest":true}]},
  {"name":"inner","manifest_path":"$scratch/crates/inner/Cargo.toml","targets":[{"doctest":true}]},
  {"name":"indented","manifest_path":"$scratch/crates/indented/Cargo.toml","targets":[{"doctest":true}]},
  {"name":"mixed","manifest_path":"$scratch/crates/mixed/Cargo.toml","targets":[{"doctest":true}]},
  {"name":"plain","manifest_path":"$scratch/crates/plain/Cargo.toml","targets":[{"doctest":true}]}
]}
JSON
)
grep -Fxq "quoted" <<< "$selected_docs"
grep -Fxq "inner" <<< "$selected_docs"
grep -Fxq "indented" <<< "$selected_docs"
grep -Fxq "mixed" <<< "$selected_docs"
if grep -Fxq "plain" <<< "$selected_docs"; then
  echo "Unexpectedly selected plain text fence crate" >&2
  exit 1
fi
printf 'PASS: doctest selector catches blockquoted/inner/indented/mixed examples and skips plain text fences\n'

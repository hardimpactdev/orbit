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

# The compiler cache runs on a per-run private UDS started in the clean caller environment
# before the canary rewrites HOME/TMPDIR/PATH, reused across checks, and stopped on exit.
cat >"$scratch/sccache" <<'STUB'
#!/bin/sh
path_ok=no
if [ "$PATH" = "$OUTER_PATH" ]; then path_ok=yes; fi
if [ "$1" = "--start-server" ]; then
  printf '%s UDS=%s IDLE=%s HOME=%s TMPDIR=%s PATH_OK=%s CANARY=%s\n' \
    "$1" "${SCCACHE_SERVER_UDS:-}" "${SCCACHE_IDLE_TIMEOUT:-}" "$HOME" "${TMPDIR-<unset>}" "$path_ok" "${CONN_CANARY:-}" \
    >>"$CACHE_LOG"
else
  printf '%s UDS=%s HOME=%s TMPDIR=%s PATH_OK=%s\n' \
    "$1" "${SCCACHE_SERVER_UDS:-}" "$HOME" "${TMPDIR-<unset>}" "$path_ok" \
    >>"$CACHE_LOG"
fi
exit 2
STUB
chmod +x "$scratch/sccache"
mkdir "$scratch/outer-home" "$scratch/outer tmp"
CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" \
  CACHE_LOG="$scratch/cache.log" RUSTC_WRAPPER="$scratch/sccache" \
  SCCACHE_SERVER_UDS="$scratch/shared.sock" CONN_CANARY="" OUTER_PATH="$PATH" \
  HOME="$scratch/outer-home" TMPDIR="$scratch/outer tmp" bash -eu -c '
  group=lint
  . tools/check-lib.sh
  run lint 5 "first build" sh -c '\''printf "build1 UDS=%s TMPDIR=%s\n" "$SCCACHE_SERVER_UDS" "$TMPDIR" >>"$CACHE_LOG"'\''
  run lint 5 "second build" sh -c '\''printf "build2 UDS=%s TMPDIR=%s\n" "$SCCACHE_SERVER_UDS" "$TMPDIR" >>"$CACHE_LOG"'\''
  [ "${#passed[@]}" -eq 2 ]
' >/dev/null
[ "$(wc -l <"$scratch/cache.log" | tr -d ' ')" -eq 4 ]
start_line="$(sed -n 1p "$scratch/cache.log")"
build1_line="$(sed -n 2p "$scratch/cache.log")"
build2_line="$(sed -n 3p "$scratch/cache.log")"
stop_line="$(sed -n 4p "$scratch/cache.log")"
private_uds="$(printf '%s\n' "$start_line" | sed -n 's/^--start-server UDS=\([^ ]*\) .*/\1/p')"
grep -Eq '^/tmp/conn-canary\.[^/]+/sccache\.sock$' <<<"$private_uds"
[ "$private_uds" != "$scratch/shared.sock" ]
canary_dir="${private_uds%/sccache.sock}"
[ "$start_line" = "--start-server UDS=$private_uds IDLE=3600 HOME=$scratch/outer-home TMPDIR=$scratch/outer tmp PATH_OK=yes CANARY=" ]
[ "$build1_line" = "build1 UDS=$private_uds TMPDIR=$canary_dir/tmp" ]
[ "$build2_line" = "build2 UDS=$private_uds TMPDIR=$canary_dir/tmp" ]
[ "$stop_line" = "--stop-server UDS=$private_uds HOME=$scratch/outer-home TMPDIR=$scratch/outer tmp PATH_OK=yes" ]

# Unset outer TMPDIR (the container default) stays unset for start/stop under set -eu.
: >"$scratch/cache-unset.log"
env -u TMPDIR CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" \
  CACHE_LOG="$scratch/cache-unset.log" RUSTC_WRAPPER="$scratch/sccache" \
  SCCACHE_SERVER_UDS="$scratch/shared.sock" CONN_CANARY="" OUTER_PATH="$PATH" \
  HOME="$scratch/outer-home" bash -eu -c '
  group=lint
  . tools/check-lib.sh
  run lint 5 "a build" true
  [ "${#passed[@]}" -eq 1 ]
' >/dev/null
[ "$(wc -l <"$scratch/cache-unset.log" | tr -d ' ')" -eq 2 ]
unset_start="$(sed -n 1p "$scratch/cache-unset.log")"
unset_stop="$(sed -n 2p "$scratch/cache-unset.log")"
unset_uds="$(printf '%s\n' "$unset_start" | sed -n 's/^--start-server UDS=\([^ ]*\) .*/\1/p')"
grep -Eq '^/tmp/conn-canary\.[^/]+/sccache\.sock$' <<<"$unset_uds"
[ "$unset_start" = "--start-server UDS=$unset_uds IDLE=3600 HOME=$scratch/outer-home TMPDIR=<unset> PATH_OK=yes CANARY=" ]
[ "$unset_stop" = "--stop-server UDS=$unset_uds HOME=$scratch/outer-home TMPDIR=<unset> PATH_OK=yes" ]

# Standalone sealed-run helper isolates sccache on a private UDS outside the canary and is a no-op inside it.
: >"$scratch/cache-node.log"
CACHE_LOG="$scratch/cache-node.log" OUTER_PATH="$PATH" STUB_WRAPPER="$scratch/sccache" \
  OUTER_HOME="$scratch/outer-home" OUTER_TMP="$scratch/outer tmp" SHARED_SOCK="$scratch/shared.sock" \
  node --input-type=module -e '
  import assert from "node:assert/strict";
  import * as fs from "node:fs";
  import * as path from "node:path";
  import { isolateSccache } from "./tools/sealed-env.mjs";

  const baseEnv = {
    PATH: process.env.OUTER_PATH,
    HOME: process.env.OUTER_HOME,
    TMPDIR: process.env.OUTER_TMP,
    CACHE_LOG: process.env.CACHE_LOG,
    OUTER_PATH: process.env.OUTER_PATH,
    RUSTC_WRAPPER: process.env.STUB_WRAPPER,
    SCCACHE_SERVER_UDS: process.env.SHARED_SOCK,
  };
  const standalone = isolateSccache(baseEnv);
  const sock = standalone.env.SCCACHE_SERVER_UDS;
  assert.match(sock, /^\/tmp\/conn-sc-[^/]+\/s$/);
  assert.notEqual(sock, process.env.SHARED_SOCK);
  const sockDir = path.dirname(sock);
  assert.equal(fs.existsSync(sockDir), true);
  standalone.stop();
  standalone.stop();
  assert.equal(fs.existsSync(sockDir), false);

  const inCanary = isolateSccache({ ...baseEnv, CONN_CANARY_ROOT: "/tmp/conn-canary.active" });
  assert.deepEqual(inCanary.env, {});
  inCanary.stop();

  const lines = fs.readFileSync(process.env.CACHE_LOG, "utf8").trim().split("\n");
  assert.deepEqual(lines, [
    `--start-server UDS=${sock} IDLE=3600 HOME=${process.env.OUTER_HOME} TMPDIR=${process.env.OUTER_TMP} PATH_OK=yes CANARY=`,
    `--stop-server UDS=${sock} HOME=${process.env.OUTER_HOME} TMPDIR=${process.env.OUTER_TMP} PATH_OK=yes`,
  ]);
'
printf 'PASS: compiler cache runs on a per-run private UDS in the caller environment and stops on exit\n'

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

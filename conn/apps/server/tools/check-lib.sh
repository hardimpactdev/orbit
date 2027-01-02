# Canary, sealed cargo and check summaries for tools/check.sh.
# Source after setting `group`. This changes to apps/server.
# CHECK_SUMMARY=<file> also writes one line per check (`ok <name>`, `FAIL <name>`,
# `skip <name>`) to that file.
# CONN_CHECK_TIMINGS_FILE=<file> also writes JSON lines with label, result and elapsed seconds; a failed check
# also has "failure": "check", or "setup" when its exit says the environment failed, not the code (setup_exit).
# `finish` returns 0 when every check passed, 1 when a check failed and 2 when only setup failed.
# The way out of the sealed cargo runner (tools/cargo-runner.mjs) is for hand runs only.
if [ -n "${CONN_UNSEALED:-}" ]; then
  echo "${0##*/}: CONN_UNSEALED is set; checks never run unsealed. Unset it." >&2
  exit 1
fi

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
monorepo="$(cd "$repo/../.." && pwd)"
cd "$repo" || exit 1
. tools/check-timeout.sh

target_dir="${CARGO_TARGET_DIR:-$repo/target}"
release="$target_dir/release"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/conn-check.XXXXXX")"

# The canary (tools/canary.mjs): every check runs with a decoy HOME, marker variables in the
# shell, a stand-in SHELL and a TMPDIR the canary watches. The last check fails when a check
# read a decoy file, changed the decoy home, or let a marker reach its output or a file.
# Cargo and rustup keep their real folders, named here before HOME changes.
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
canary="$(mktemp -d /tmp/conn-canary.XXXXXX)"
canary_log="$canary/output.log"
canary_watch=""
sccache_socket=""
sccache_wrapper=""
sccache_stop_env=()
cleanup() {
  if [ -n "$canary_watch" ]; then
    kill "$canary_watch" 2>/dev/null || true
  fi
  if [ -n "$sccache_socket" ]; then
    "${sccache_stop_env[@]}" "SCCACHE_SERVER_UDS=$sccache_socket" "$sccache_wrapper" --stop-server </dev/null >/dev/null 2>&1 || true
  fi
  rm -rf "$scratch" "$canary"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# Isolate sccache on a per-run private UDS started in the clean caller environment before the
# canary rewrites HOME, TMPDIR, PATH, SHELL, and secret markers. Even if the private daemon
# exits or restarts mid-run, it can never poison the machine's shared compiler-cache server
# with an ephemeral canary TMPDIR, while still sharing any configured remote or disk cache.
case "${RUSTC_WRAPPER:-}" in
  sccache | */sccache)
    sccache_stop_env=(env -u TMPDIR "HOME=$HOME" "PATH=$PATH")
    if [ -n "${TMPDIR:-}" ]; then
      sccache_stop_env+=("TMPDIR=$TMPDIR")
    fi
    sccache_wrapper="$RUSTC_WRAPPER"
    sccache_socket="$canary/sccache.sock"
    export SCCACHE_SERVER_UDS="$sccache_socket"
    SCCACHE_IDLE_TIMEOUT=3600 "$sccache_wrapper" --start-server </dev/null >/dev/null 2>&1 || true
    ;;
esac
node tools/canary.mjs setup "$canary" || exit 1
# shellcheck source=/dev/null
. "$canary/env.sh"
: >"$canary_log"
node tools/canary.mjs watch "$canary" &
canary_watch=$!

# Cargo reads ~/.gitconfig through HOME (its git library ignores GIT_CONFIG_GLOBAL), so cargo
# runs with a throwaway HOME. A target runner gives the test and example binaries it starts
# the decoy HOME back, so the canary still sees what the code under test reads; their `git`
# runs get no global or system git configuration. This runner, set in the environment, wins
# over the sealed runner in .cargo/config.toml (proved by the sealed-run check): here the
# binaries must see the decoys, or the canary would prove nothing about the code. Tools that
# run cargo themselves drop it (sealedCargoEnv) and get the sealed runner.
canary_cargo_home="$canary/cargo-home"
mkdir -p "$canary_cargo_home"
cat >"$canary/runner" <<'RUNNER'
#!/bin/sh
if [ "$HOME" = "$CONN_CANARY_CARGO_HOME" ]; then HOME="$CONN_CANARY_TEST_HOME"; export HOME; fi
exec "$@"
RUNNER
chmod +x "$canary/runner"
canary_host="$(rustc -vV | sed -n 's/^host: //p' | tr 'a-z.-' 'A-Z__')"
export "CARGO_TARGET_${canary_host}_RUNNER=$canary/runner"
export CONN_CANARY_CARGO_HOME="$canary_cargo_home" CONN_CANARY_TEST_HOME="$HOME"
cargo() {
  HOME="$canary_cargo_home" GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 command cargo "$@"
}

passed=()
failed=()
setup_failed=()
skipped_tools=()
summary="${CHECK_SUMMARY:-$scratch/summary}"
: >"$summary"

# Keep the optional report out of nested checks. A write error must not change the verdict.
timings="${CONN_CHECK_TIMINGS_FILE:-}"
unset CONN_CHECK_TIMINGS_FILE
if [ -n "$timings" ]; then
  : >"$timings" || timings=""
fi

record_timing() {
  [ -n "$timings" ] || return 0
  # Escape ASCII controls as JSON Unicode escapes and copy UTF-8 bytes unchanged.
  local LC_ALL=C label="" char i
  for ((i = 0; i < ${#1}; i++)); do
    char="${1:i:1}"
    case "$char" in
      '"'|'\') char="\\$char" ;;
      [[:cntrl:]]) printf -v char '\\u%04x' "'$char" ;;
    esac
    label+="$char"
  done
  if [ -n "${4:-}" ]; then
    printf '{"label":"%s","result":"%s","seconds":%s,"failure":"%s"}\n' "$label" "$2" "$3" "$4" >>"$timings" || timings=""
  else
    printf '{"label":"%s","result":"%s","seconds":%s}\n' "$label" "$2" "$3" >>"$timings" || timings=""
  fi
}

# setup_exit <status>: the check's environment failed, not its code. 124: it timed out; 126 and 127: a command could
# not execute or was not found; 129, 130, 137 and 143: SIGHUP, SIGINT, SIGKILL or SIGTERM ended it from outside.
# A crash (134 SIGABRT, 139 SIGSEGV, ...) stays a check failure.
setup_exit() {
  case "$1" in 124 | 126 | 127 | 129 | 130 | 137 | 143) return 0 ;; *) return 1 ;; esac
}

# run <group> <limit in s> <name> <command...>: runs when `group` is all, that group, or the
# check's group is `always`.
run() {
  local check_group="$1" limit="$2" name="$3"
  shift 3
  [ "$group" = all ] || [ "$group" = "$check_group" ] || [ "$check_group" = always ] \
    || { [ "$group" = rust ] && { [ "$check_group" = lint ] || [ "$check_group" = test ] || [ "$check_group" = fast-lint ]; }; } \
    || { [ "$group" = lint ] && [ "$check_group" = fast-lint ]; } || return 0
  printf '\n==> %s\n' "$name"
  local started=$SECONDS status elapsed
  check_timeout "$limit" "$@" 2>&1 | tee -a "$canary_log"
  status=${PIPESTATUS[0]}
  node tools/canary.mjs mark "$canary" "$name"
  elapsed=$((SECONDS - started))
  if [ "$status" -eq 0 ]; then
    passed+=("$name")
    printf 'ok %s\n' "$name" >>"$summary"
    printf '<== ok    %s (%ss)\n' "$name" "$elapsed"
    record_timing "$name" passed "$elapsed"
  else
    local failure=check
    if setup_exit "$status"; then
      failure=setup
      setup_failed+=("$name")
    else
      failed+=("$name")
    fi
    printf 'FAIL %s\n' "$name" >>"$summary"
    if [ "$status" -eq 124 ]; then
      printf '<== TIMEOUT %s (%ss, limit %ss)\n' "$name" "$elapsed" "$limit"
    elif [ "$failure" = setup ]; then
      printf '<== FAIL  %s (%ss, exit %s: setup)\n' "$name" "$elapsed" "$status"
    else
      printf '<== FAIL  %s (%ss)\n' "$name" "$elapsed"
    fi
    record_timing "$name" failed "$elapsed" "$failure"
  fi
}

# skip <name> <why>: a check that cannot run here, never counted as passed.
skip() {
  printf '\n%s: skipping %s.\n' "$2" "$1"
  skipped_tools+=("$1")
  printf 'skip %s\n' "$1" >>"$summary"
  record_timing "$1" skipped 0
}

has_sdk_host() {
  [ -d helpers/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk ]
}

# The canary goes last: it reads what every check above left. Then the summary; the exit
# status is 1 when a check failed (a check failure wins), 2 when only setup failed and 0 when every check passed.
finish() {
  touch "$canary/stop"
  wait "$canary_watch"
  canary_watch=""
  canary_check() {
    node tools/canary.mjs selftest && node tools/canary.mjs verify "$canary" "$canary_log" "$scratch"
  }
  run always 120 "canary" canary_check

  printf '\n== Summary\n'
  printf 'passed  %d\n' "${#passed[@]}"
  for name in "${failed[@]+"${failed[@]}"}"; do printf 'FAILED  %s\n' "$name"; done
  for name in "${setup_failed[@]+"${setup_failed[@]}"}"; do printf 'FAILED  %s (setup)\n' "$name"; done
  for name in "${skipped_tools[@]+"${skipped_tools[@]}"}"; do
    printf 'skipped %s (see the reason above)\n' "$name"
  done
  [ "${#failed[@]}" -eq 0 ] || return 1
  [ "${#setup_failed[@]}" -eq 0 ] || return 2
  return 0
}

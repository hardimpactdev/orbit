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
printf 'PASS: feature and release-tool selection in all five profiles\n'

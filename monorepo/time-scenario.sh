#!/usr/bin/env bash
# Times one check scenario cold (fresh CARGO_TARGET_DIR) and warm (touch one changed file, run again).
#
#   monorepo/time-scenario.sh <name> <file-to-touch> <monorepo/check.py run arguments...>
#   monorepo/time-scenario.sh orbit-only crates/agent-tools/src/release.rs --diff f55cfcef0d..f46990e20d
#
# Reports go to $MONO_REPORTS (default ~/.cache/monorepo-check/<name>-{cold,warm}.{log,json}).
# The target lives in ~/cargo-target/mono-<name> and is removed before the cold run. CONN_BUN names
# a Bun matching the panels' pin when `bun` on PATH is another version.
set -u
name=$1 touchf=$2
shift 2
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
reports=${MONO_REPORTS:-$HOME/.cache/monorepo-check}
target=$HOME/cargo-target/mono-$name
mkdir -p "$reports"
rm -rf "$target" && mkdir -p "$target"
export CARGO_TARGET_DIR=$target
cd "$root"
for phase in cold warm; do
  [ "$phase" = warm ] && touch "$touchf"
  start=$(date +%s)
  python3 monorepo/check.py run "$@" --report "$reports/$name-$phase.json" > "$reports/$name-$phase.log" 2>&1
  rc=$?
  echo "$name $phase rc=$rc $(($(date +%s) - start))s target=$(du -sh "$target" | cut -f1)"
done

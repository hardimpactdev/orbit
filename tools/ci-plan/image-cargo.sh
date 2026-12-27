#!/usr/bin/env bash
# Run a planner with the runner image's own Cargo, and again with the pinned toolchains when that fails.
#
#   tools/ci-plan/image-cargo.sh python3 tools/ci-plan/plan.py --explain "$base"
#
# ci.yml's Plan job only reads the Cargo graphs (`cargo metadata --locked`). The image's stable Cargo resolves the same
# graphs, and using it saves rustup's download of every workspace's pinned toolchain on every run. Whether it can
# resolve them all is known only once the planner has done so, so the planner itself is the test. Once the pins were
# needed, the job's later planners start with them. No compile job uses this script: those build with the pins.
#
# The output is printed only from the run that succeeded, so a failed attempt leaves nothing in GITHUB_OUTPUT. When
# both fail, so does this script.
set -euo pipefail
pinned="${RUNNER_TEMP:?}/planned-with-pinned-cargo"
out=$(mktemp "$RUNNER_TEMP/image-cargo.XXXXXX")
trap 'rm -f "$out"' EXIT
if [[ ! -e "$pinned" ]]; then
  if RUSTUP_AUTO_INSTALL=0 RUSTUP_TOOLCHAIN=stable "$@" >"$out"; then
    cat "$out"
    exit 0
  fi
  echo "::notice::Planning failed with the image's stable Cargo; planning again with the pinned toolchains" >&2
  touch "$pinned"
fi
RUSTUP_AUTO_INSTALL=1 "$@" >"$out"
cat "$out"

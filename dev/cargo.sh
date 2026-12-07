#!/usr/bin/env bash
# Run cargo under the host's shared cargo slots, so builds queue instead of overloading the host.
#
#   dev/cargo.sh test --workspace
#   dev/cargo.sh clippy --workspace --all-targets -- -D warnings
#
# At most MIG_CARGO_SLOTS (default 2) cargo runs at once per host, shared with dev/fanout and the weekend tooling
# (dev/fanout/fanout-slots.sh). Each run gets half the host's cores (CARGO_BUILD_JOBS), so two slots fill the host
# without going over it. Every agent on Beast and Shark runs cargo through this script.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=fanout/fanout-slots.sh
. "$here/fanout/fanout-slots.sh"
cores=$(nproc 2>/dev/null || sysctl -n hw.ncpu)
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-$(( cores / ${MIG_CARGO_SLOTS} > 0 ? cores / ${MIG_CARGO_SLOTS} : 1 ))}"
mig_slot_acquire "cargo $* ($(basename "$PWD"))"
status=0
cargo "$@" || status=$?
mig_slot_release
exit "$status"

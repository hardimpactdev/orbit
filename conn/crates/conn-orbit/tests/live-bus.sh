#!/usr/bin/env bash
# Runs conn-orbit's realtime tests, the shared fixtures' among them, with a real `orbit-bus` built from this checkout:
#
#   conn/crates/conn-orbit/tests/live-bus.sh
#
# The `live_bus_*` tests need that program, so a plain `cargo test` ignores them. This fails when one of them did not run
# and pass. Linux only: `orbit-bus` and dev/cargo.sh are. `monorepo/check.py` runs it for a change that reaches conn-orbit.
set -euo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd -P)
cd "$root"
export CARGO_INCREMENTAL=0

changed=$(git status --porcelain)
echo "live bus tests: commit $(git rev-parse HEAD)${changed:+ with uncommitted changes}"

# Cargo says where it put the program, whatever its target folder is.
ORBIT_TEST_BUS_SERVER=$(dev/cargo.sh build --locked -p orbit-bus --bin orbit-bus --message-format=json-render-diagnostics |
  python3 -I -c '
import json, sys
built = [json.loads(line).get("executable") for line in sys.stdin if line.startswith("{")]
print(next(path for path in built if path))')
export ORBIT_TEST_BUS_SERVER

log=$(mktemp)
trap 'rm -f "$log"' EXIT
cd conn
../dev/cargo.sh test --locked -p conn-orbit --lib realtime:: -- --include-ignored 2>&1 | tee "$log"

cases=$(sed -n 's/^async fn \(live_bus_[a-z0-9_]*\)().*/\1/p' crates/conn-orbit/src/realtime/bus_tests.rs)
[ -n "$cases" ] || { echo "live bus tests: bus_tests.rs has none" >&2; exit 1; }
for case in $cases; do
  grep -qxF "test realtime::bus_tests::$case ... ok" "$log" || { echo "live bus tests: $case did not run" >&2; exit 1; }
done
echo "live bus tests: $(wc -w <<<"$cases") ran with a real orbit-bus"

#!/usr/bin/env bash
# Regenerates every consumer of the Gateway API document from the current docs/openapi.json. Run it
# from anywhere after the document changes, and again after every rebase or merge of main.
#
#   dev/regenerate-gateway-api-pins.sh
#
# 1. conn-gateway-api: regenerates src/types.rs and src/ops.rs.
# 2. The TypeScript bridge export (contracts/typescript/gateway-bridge.export.ts).
#
# Nothing pins the whole document's sha256: each consumer holds only the operations it uses. With no
# consumed operation changed it leaves the tree as it was. It does not export the document itself:
# for an operation defined in Rust, run `cargo run --locked -p orbit-gateway-openapi -- --write`
# from contracts/ first. Then run the checks: contracts/check-gateway-api.sh,
# contracts/typescript/check.sh and conn/apps/server/tools/check.sh --group rust.
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

echo "== conn-gateway-api: regenerate src/"
(cd "$repo/conn/apps/server" &&
  cargo run --locked -q --manifest-path crates/conn-gateway-api/Cargo.toml --features gen)

echo "== TypeScript bridge export"
(cd "$repo/contracts/typescript" && bun install --frozen-lockfile >/dev/null && node export.mjs)

echo "== regenerated; now run contracts/check-gateway-api.sh, contracts/typescript/check.sh and conn/apps/server/tools/check.sh --group rust"

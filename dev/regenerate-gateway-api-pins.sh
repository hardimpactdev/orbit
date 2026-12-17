#!/usr/bin/env bash
# Repins every consumer of the Gateway API document to the current docs/openapi.json. Run it from
# anywhere after the document changes, and again after every rebase or merge of main.
#
#   dev/regenerate-gateway-api-pins.sh
#
# 1. conn-gateway-api: sets the document's sha256 in openapi.source and regenerates src/.
# 2. The TypeScript bridge export (contracts/typescript/gateway-bridge.export.ts).
# 3. The digest quoted in contracts/README.md and monorepo/README.md.
#
# With nothing changed it leaves the tree as it was. It does not export the document itself: for an
# operation defined in Rust, run `cargo run --locked -p orbit-gateway-openapi -- --write` from
# contracts/ first. Then run the checks: contracts/check-gateway-api.sh,
# contracts/typescript/check.sh and conn/apps/server/tools/check.sh --group rust.
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
digest=$(sha256sum "$repo/docs/openapi.json" | cut -d' ' -f1)

echo "== conn-gateway-api: pin $digest and regenerate"
sed -i "s/^sha256 = \".*\"$/sha256 = \"$digest\"/" "$repo/conn/apps/server/crates/conn-gateway-api/openapi.source"
(cd "$repo/conn/apps/server" &&
  cargo run --locked -q --manifest-path crates/conn-gateway-api/Cargo.toml --features gen)

echo "== TypeScript bridge export"
(cd "$repo/contracts/typescript" && bun install --frozen-lockfile >/dev/null && node export.mjs)

echo "== README digests"
python3 -I - "$repo" "$digest" <<'EOF'
import re, sys
repo, digest = sys.argv[1:3]
# Each README quotes the digest in one sentence; a missing sentence fails rather than passing silently.
for path, pattern in [
    ("contracts/README.md", r"(The published digest of `docs/openapi\.json` at this tree is\s+`)[0-9a-f]{64}(`)"),
    ("monorepo/README.md", r"(At this tree that digest is `)[0-9a-f]{64}(`)"),
]:
    full = f"{repo}/{path}"
    text = open(full, encoding="utf-8").read()
    new, count = re.subn(pattern, lambda m: m.group(1) + digest + m.group(2), text)
    if count != 1:
        sys.exit(f"regenerate-gateway-api-pins: {path} no longer quotes the digest in the expected sentence")
    if new != text:
        open(full, "w", encoding="utf-8").write(new)
    print(f"   {path}")
EOF
echo "== pinned $digest; now run contracts/check-gateway-api.sh, contracts/typescript/check.sh and conn/apps/server/tools/check.sh --group rust"

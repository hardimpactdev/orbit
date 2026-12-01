#!/usr/bin/env bash
# Stages the fixture's artifacts in ../artifacts (git-ignored), from the release builds of this checkout. It builds
# nothing: it copies the two release binaries and the pinned nats-server, and checks the nats-server's version. It also
# copies the unpacked ufw/iptables packages and a Gateway schema migrated by this checkout's own migrations, and
# the Orbit CLI. It records the digests and source commits of all of them in artifacts/manifest.json.
#   stage-artifacts.sh
set -euo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SPIKE=$(cd "$HERE/../.." && pwd); REPO=$(cd "$SPIKE/../.." && pwd); A=$SPIKE/swamp/artifacts
NATS=${SPIKE_NATS_BIN:-/tmp/spike/tools/nats215/nats-server-v2.15.2-linux-amd64/nats-server}
PKG=${SPIKE_PKG_ROOT:-/tmp/spike/tools/root}
[[ $("$NATS" --version) == "nats-server: v2.15.2" ]] || { echo "not the pinned nats-server" >&2; exit 1; }
rm -rf "$A"; mkdir -p "$A/bin" "$A/lib"
cp "$SPIKE/target/release/orbit-gateway-laravel-rust-queue" "$REPO/apps/agent/target/release/orbit-agent" "$NATS" "$A/"
cp -a "$PKG" "$A/pkg-root"
cp "$REPO/apps/gateway/resources/mcp/tools.json" "$A/"
: >"$A/gateway.sqlite"
(cd "$REPO/apps/gateway" && DB_DATABASE=$A/gateway.sqlite php artisan migrate --force -q)
# The Orbit CLI, for its commands under `fx in` against the fixture's TLS front (`fx proc NAME tls-front`). Only tracked
# files of the committed tree (no local config, .env, storage or stale files), laid out as in the repository so the
# path dependency on the PHP SDK resolves, then its runtime packages from its own composer.lock without dev packages
# or scripts.
mkdir -p "$A/cli"
git -C "$REPO" archive HEAD apps/cli packages/php-sdk/src packages/php-sdk/composer.json \
    | tar -C "$A/cli" -x --exclude='apps/cli/tests' --exclude='apps/cli/design' --exclude='apps/cli/storage' --exclude='*.env*'
(cd "$A/cli/apps/cli" && composer install --no-dev --no-scripts --no-interaction --quiet --prefer-dist)
cp /usr/bin/jq "$A/bin/"
for lib in $(ldd /usr/bin/jq | awk '/=>/ {print $3}' | grep -E 'libjq|libonig'); do cp "$lib" "$A/lib/"; done
cd "$A"
# The last commit of the sources the two binaries are built from, and whether any of them changed since.
SRC=(apps/agent spikes/laravel-rust-queue/src spikes/laravel-rust-queue/Cargo.toml spikes/laravel-rust-queue/Cargo.lock)
jq -n --arg commit "$(git -C "$REPO" log -1 --format=%H -- "${SRC[@]}")" --arg dirty "$(git -C "$REPO" status --porcelain -- "${SRC[@]}" | wc -l)" \
    --argjson files "$(sha256sum orbit-gateway-laravel-rust-queue orbit-agent nats-server tools.json | jq -R -s -c 'split("\n") | map(select(length > 0) | split("  ") | {(.[1]): .[0]}) | add')" \
    --arg cli "$(git -C "$REPO" rev-parse HEAD)" \
    --arg clidirty "$(git -C "$REPO" status --porcelain -- apps/cli packages/php-sdk | wc -l)" \
    '{binary_source_commit: $commit, uncommitted_source_files: ($dirty | tonumber), cli_archived_commit: $cli,
      uncommitted_cli_files_not_staged: ($clidirty | tonumber), sha256: $files}' >manifest.json
cat manifest.json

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
cp "$SPIKE/target/release/orbit-gateway" "$REPO/apps/agent/target/release/orbit-agent" "$NATS" "$A/"
cp -a "$PKG" "$A/pkg-root"
cp "$REPO/apps/gateway/resources/mcp/tools.json" "$A/"
: >"$A/gateway.sqlite"

# The Orbit CLI, for its commands under `fx in` against the fixture's TLS front (`fx proc NAME tls-front`). Only tracked
# files of the committed tree (no local config, .env, storage or stale files), laid out as in the repository so the
# path dependency on the PHP SDK resolves, then its runtime packages from its own composer.lock without dev packages
# or scripts.
mkdir -p "$A/cli"
git -C "$REPO" archive HEAD apps/cli packages/php-sdk/src packages/php-sdk/composer.json \
    | tar -C "$A/cli" -x --exclude='apps/cli/tests' --exclude='apps/cli/design' --exclude='apps/cli/storage' --exclude='*.env*'
(cd "$A/cli/apps/cli" && composer install --no-dev --no-scripts --no-interaction --quiet --prefer-dist)
# The PHP Gateway, for parity evidence through its own public route (the public HTTP front controller): only tracked files of the
# committed tree, so no .env, cached config, storage or local state; runtime packages from its own composer.lock without
# dev packages or scripts. Each run points it at fixture-only env, caches, storage, keys and a private SQLite copy. The
# release's Rust start script comes along: the rust parity backend starts the managed units with it (fixture/managed-rust.sh).
mkdir -p "$A/php"
git -C "$REPO" archive HEAD apps/gateway packages/php-sdk/src packages/php-sdk/composer.json \
    swamp/ansible/files/gateway-web/orbit-gateway-rust-start.php | tar -C "$A/php" -x --exclude='apps/gateway/tests' --exclude='apps/gateway/storage' \
    --exclude='*.env*' --exclude='apps/gateway/bootstrap/cache/*.php'
(cd "$A/php/apps/gateway" && composer install --no-dev --no-scripts --no-interaction --quiet --prefer-dist)
# Migrate the clean archived PHP tree, using private storage, caches, DB and a generated test application key.
M=$(mktemp -d)
trap 'rm -rf "$M"' EXIT
(cd "$A/php/apps/gateway" && env -i PATH="$PATH" HOME="$M" APP_ENV=testing APP_DEBUG=false APP_KEY="base64:$(openssl rand -base64 32)" \
    DB_CONNECTION=sqlite DB_DATABASE="$A/gateway.sqlite" LARAVEL_STORAGE_PATH="$M/storage" APP_CONFIG_CACHE="$M/config.php" \
    APP_SERVICES_CACHE="$M/services.php" APP_PACKAGES_CACHE="$M/packages.php" CACHE_STORE=array QUEUE_CONNECTION=sync \
    LOG_CHANNEL=stderr php artisan migrate --force -q)
cp "$SPIKE/fixture-tools/target/release/fx-ufw-fact" /usr/bin/jq "$A/bin/"
for lib in $(ldd /usr/bin/jq | awk '/=>/ {print $3}' | grep -E 'libjq|libonig'); do cp "$lib" "$A/lib/"; done
cd "$A"
# The last commit of the sources the two binaries are built from, and whether any of them changed since.
SRC=(apps/agent apps/gateway-rust/src apps/gateway-rust/Cargo.toml apps/gateway-rust/Cargo.lock)
jq -n --arg commit "$(git -C "$REPO" log -1 --format=%H -- "${SRC[@]}")" --arg dirty "$(git -C "$REPO" status --porcelain -- "${SRC[@]}" | wc -l)" \
    --argjson files "$(sha256sum orbit-gateway orbit-agent nats-server bin/fx-ufw-fact tools.json | jq -R -s -c 'split("\n") | map(select(length > 0) | split("  ") | {(.[1]): .[0]}) | add')" \
    --arg cli "$(git -C "$REPO" rev-parse HEAD)" \
    --arg clidirty "$(git -C "$REPO" status --porcelain -- apps/cli packages/php-sdk | wc -l)" \
    --arg phpdirty "$(git -C "$REPO" status --porcelain -- apps/gateway packages/php-sdk | wc -l)" \
    '{binary_source_commit: $commit, uncommitted_source_files: ($dirty | tonumber), cli_archived_commit: $cli,
      uncommitted_cli_files_not_staged: ($clidirty | tonumber), php_gateway_archived_commit: $cli,
      uncommitted_php_gateway_files_not_staged: ($phpdirty | tonumber), sha256: $files}' >manifest.json
cat manifest.json

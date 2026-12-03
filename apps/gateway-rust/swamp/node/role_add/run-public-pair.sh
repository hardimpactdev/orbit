#!/usr/bin/env bash
set -euo pipefail

here=$(cd -- "$(dirname -- "$0")" && pwd -P)
root=$(git -C "$here" rev-parse --show-toplevel)
suite=${1:-node_roles}
export PATH="/home/agent/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/home/agent/cargo-target}"
export CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2

nats_bin="${SPIKE_NATS_BIN:-/tmp/orbit-proof-nats-server}"
[[ -x "$nats_bin" ]] || { echo "Missing pinned nats-server at $nats_bin" >&2; exit 1; }
[[ $("$nats_bin" --version) == "nats-server: v2.15.2" ]]

nested() {
    sudo -n incus exec nested-gateway -- su - orbit -c "$1"
}

nested 'systemctl is-active --quiet orbit-swamp-serve'
(cd -- "$root/apps/gateway-rust" && cargo build --locked) >&2

artifact=$(mktemp /home/agent/phase1-candidate.XXXXXXXX)
repo=$(nested 'umask 077; mktemp -d /home/orbit/phase1-proof.XXXXXXXX')
[[ "$repo" =~ ^/home/orbit/phase1-proof\.[a-zA-Z0-9]{8}$ ]]
retire() {
    rm -f -- "$artifact"
    nested "rm -rf -- '$repo' && test ! -e '$repo'" || true
}
trap retire EXIT

objcopy --strip-debug "$CARGO_TARGET_DIR/debug/orbit-gateway" "$artifact"
sha=$(sha256sum "$artifact" | cut -d' ' -f1)

nested "umask 077; mkdir '$repo/source' '$repo/bundle'"
# Archive the working tree (including staged/unstaged changes) via tar from apps/gateway, packages/php-sdk, swamp/ansible/files/gateway-web
tar -cf - -C "$root" \
    --exclude='apps/gateway/vendor' --exclude='apps/gateway/node_modules' \
    --exclude='apps/gateway/storage/logs/*' --exclude='apps/gateway/bootstrap/cache/*.php' \
    apps/gateway packages/php-sdk apps/agent/delivery swamp/ansible/files/gateway-web |
    nested "umask 077; tar -xf - -C '$repo/source'"

tar -cf - -C "$here" public-fixture.sh public-seed.php public-probe.py fixture.php subscribe.php |
    nested "umask 077; tar -xf - -C '$repo/bundle'"
nested "chmod 700 '$repo/bundle/public-fixture.sh'"
nested "umask 077; cat > '$repo/proof.yaml'" < "$here/public-pair.yaml"
nested "umask 077; cat > '$repo/bundle/nats-server'; chmod 700 '$repo/bundle/nats-server'" < "$nats_bin"
nested "umask 077; cat > '$repo/bundle/candidate'; chmod 700 '$repo/bundle/candidate'; test \"\$(sha256sum '$repo/bundle/candidate' | cut -d' ' -f1)\" = '$sha'" < "$artifact"

nested "set -eu
    src=\$(readlink -f /opt/orbit/websocket)
    dst='$repo/bundle/reverb'
    mkdir -p \"\$dst/bootstrap/cache\"
    for path in vendor artisan app config composer.lock routes; do
        cp -a --reflink=auto \"\$src/\$path\" \"\$dst/\"
    done
    cp \"\$src/bootstrap/app.php\" \"\$dst/bootstrap/\"
    echo '<?php return [];' > \"\$dst/bootstrap/providers.php\"
    cp \"\$dst/vendor/laravel/reverb/config/reverb.php\" \"\$dst/config/reverb.php\"
    installed=/home/orbit/orbit/apps/gateway
    staged='$repo/source/apps/gateway'
    cmp -s \"\$staged/composer.lock\" \"\$installed/composer.lock\"
    cp -R --reflink=auto \"\$installed/vendor\" \"\$staged/vendor\"
    mkdir -p \"\$staged/resources/mcp\"
    if test -f \"\$installed/resources/mcp/tools.json\"; then
        cp \"\$installed/resources/mcp/tools.json\" \"\$staged/resources/mcp/tools.json\"
    fi
    cd '$repo'
    umask 077
    export HOME=/home/orbit SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
    export SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1
    export DENO_DIR='$repo/deno-cache' XDG_CACHE_HOME='$repo/cache'
    swamp repo init --tool none --no-vault --json > init.json 2>&1 || { cat init.json >&2; exit 1; }
    name='phase1-public-passthrough-pair'
    swamp workflow create \"\$name\" --json > create.json 2>&1 || { cat create.json >&2; exit 1; }
    workflow=\$(find . -path ./source -prune -o -type f -path './*workflows/*.yaml' -print -quit)
    mv proof.yaml \"\$workflow\"
    swamp workflow validate \"\$name\" --json > validate.json 2>&1 || { cat validate.json >&2; exit 1; }
    if ! timeout --kill-after=5 300 swamp workflow run \"\$name\" --input runner='$repo/bundle/public-fixture.sh' --input suite='$suite' --json > run.json 2> run.err; then
        echo '=== run.err ===' >&2; cat run.err >&2 || true
        echo '=== php.err ===' >&2; cat php.err >&2 || true
        echo '=== rust.err ===' >&2; cat rust.err >&2 || true
        echo '=== compare.err ===' >&2; cat compare.err >&2 || true
        python3 -c 'import json, pathlib; r = json.loads(pathlib.Path("run.json").read_text()); print(json.dumps([{"job": j["name"], "status": j["status"], "steps": [{"name": s["name"], "status": s["status"], "stdout": s.get("outputs", {}).get("stdout"), "assert": s.get("assertResult")} for s in j["steps"]]} for j in r.get("jobs", [])], indent=2))' >&2 || true
        exit 1
    fi
    python3 -c '
import json, pathlib
run = json.loads(pathlib.Path(\"run.json\").read_text())
run_id = run.get(\"runId\") or run.get(\"id\")
status = run.get(\"status\")
summary = next((s.get(\"outputs\", {}).get(\"stdout\") for j in run.get(\"jobs\", []) for s in j.get(\"steps\", []) if s.get(\"name\") == \"exchange\"), None)
print(json.dumps({\"suite\": \"'$suite'\", \"run_id\": run_id, \"status\": status, \"candidate_sha256\": \"'$sha'\", \"summary\": json.loads(summary) if summary else None}, sort_keys=True))
assert status == \"succeeded\", run
'"

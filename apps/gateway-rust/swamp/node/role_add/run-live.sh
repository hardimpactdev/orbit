#!/usr/bin/env bash
set -euo pipefail

pin=f9f06d2cb1917ed750371897a5805e0af5b797fe
here=$(cd -- "$(dirname -- "$0")" && pwd -P)
instance=$(hostname -s)
[[ "$instance" =~ ^[a-zA-Z0-9-]+$ ]]
op=${1:-role_add}
mode=${2:-baseline}
case "$mode" in
    baseline) workflow_file=proof.yaml; suffix=php-baseline ;;
    pair) workflow_file=pair.yaml; suffix=pair ;;
    live) workflow_file=pair.yaml; suffix=pair ;;
    *) exit 2 ;;
esac
export PATH="/home/agent/.cargo/bin:$PATH"
case "$op" in
    role_add|role_converge|role_remove|executor_proof) ;;
    *) exit 2 ;;
esac
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/home/agent/cargo-target}" CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2
[[ $(df -P / | awk 'NR == 2 { sub(/%/, "", $5); print $5 }') -lt 80 ]]

nested() {
    sudo -n incus exec nested-gateway -- su - orbit -c "$1"
}

nested 'systemctl is-active --quiet orbit-swamp-serve'
repo=$(nested 'umask 077; mktemp -d /home/orbit/node-php-proof.XXXXXXXX')
[[ "$repo" =~ ^/home/orbit/node-php-proof\.[a-zA-Z0-9]{8}$ ]]
artifact=
retire_repo() {
    if [[ -n "$artifact" ]]; then
        rm -f -- "$artifact"
    fi
    if [[ "$op" == executor_proof ]]; then
        nested "sudo -n rm -rf --one-file-system -- '$repo' && test ! -e '$repo'"
    else
        nested "rm -rf -- '$repo' && test ! -e '$repo'"
    fi
}
trap retire_repo EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

nested "umask 077; mkdir '$repo/source' '$repo/bundle'"
git archive "$pin" apps/gateway packages/php-sdk swamp |
    nested "umask 077; tar -xf - -C '$repo/source'"
tar -cf - -C "$here" fixture.sh fixture.php observe.py evidence.py compare.py subscribe.php start-reverb.sh |
    nested "umask 077; tar -xf - -C '$repo/bundle'"
if [[ "$op" == executor_proof ]]; then
    [[ "$mode" == live ]]
    : "${SPIKE_EXECUTOR_BINARY:?Path to the pinned executor binary is required}"
    test "$(sha256sum "$SPIKE_EXECUTOR_BINARY" | cut -d' ' -f1)" = 8bdf19e0a891298c4e025fab1c143e3079cfc3afa1b1029f6496111f6c67d6dd
    executor_proof="$here/../../executor-proof"
    tar -cf - -C "$executor_proof" public-agent.php public-probe.py |
        nested "umask 077; tar -xf - -C '$repo/bundle'"
    nested "umask 077; cat > '$repo/bundle/executor'; chmod 700 '$repo/bundle/executor'" < "$SPIKE_EXECUTOR_BINARY"
    nested "umask 077; cat > '$repo/proof.yaml'" < "$executor_proof/public-pair.yaml"
else
    nested "umask 077; cat > '$repo/proof.yaml'" < "$here/../$op/$workflow_file"
fi
live=false
if [[ "$mode" == live ]]; then
    : "${SPIKE_NATS_BIN:?Path to the pinned nats-server is required for live notices}"
    [[ "$op" != role_converge ]]
    live=true
    [[ $("$SPIKE_NATS_BIN" --version) == "nats-server: v2.15.2" ]]
    nested "umask 077; cat > '$repo/bundle/nats-server'; chmod 700 '$repo/bundle/nats-server'" < "$SPIKE_NATS_BIN"
    nested "set -eu
        src=\$(readlink -f /opt/orbit/websocket)
        dst='$repo/bundle/reverb'
        mkdir -p "\$dst/bootstrap/cache"
        for path in vendor artisan app config composer.lock routes; do
            cp -a --reflink=auto "\$src/\$path" "\$dst/"
        done
        cp "\$src/bootstrap/app.php" "\$dst/bootstrap/"
        echo '<?php return [];' > "\$dst/bootstrap/providers.php"
        cp "\$dst/vendor/laravel/reverb/config/reverb.php" "\$dst/config/reverb.php""
fi
candidate_commit=
if [[ "$mode" != baseline ]]; then
    spike=$(cd -- "$here/../../.." && pwd -P)
    [[ -z $(git -C "$spike" status --porcelain -- src/families/node_tool) ]]
    candidate_commit=$(git -C "$spike" rev-parse HEAD)
    nested "umask 077; mkdir '$repo/candidate-source'"
    git -C "$(git -C "$spike" rev-parse --show-toplevel)" archive "$candidate_commit" apps/gateway packages/php-sdk swamp |
        nested "umask 077; tar -xf - -C '$repo/candidate-source'"
    (cd -- "$spike" && cargo build --locked) >&2
    # The shared Cargo target may be used by other checkouts of this package.
    # Pin this inode before checking it and streaming it to the private repo.
    exec {candidate_fd}<"$CARGO_TARGET_DIR/debug/orbit-gateway"
    if [[ "$op" == role_add || "$op" == role_remove ]]; then
        rg -a -F -q 'from node_roles where node_id = nodes.id' "/proc/$$/fd/$candidate_fd" || {
            echo 'Candidate artifact lacks the NodeUpdated snapshot query' >&2
            exit 1
        }
    fi
    artifact=$(mktemp /home/agent/wave4-candidate.XXXXXXXX)
    objcopy --strip-debug "/proc/$$/fd/$candidate_fd" "$artifact"
    exec {candidate_fd}<&-
    candidate_sha=$(sha256sum "$artifact" | cut -d' ' -f1)
    nested "umask 077; cat > '$repo/bundle/candidate'; chmod 700 '$repo/bundle/candidate'; test \"\$(sha256sum '$repo/bundle/candidate' | cut -d' ' -f1)\" = '$candidate_sha'" <"$artifact"
fi
evidence=$(nested "set -eu
    installed=/home/orbit/orbit/apps/gateway
    for tree in source candidate-source; do
        staged='$repo'/"\$tree"/apps/gateway
        if test -d "\$staged"; then
            cmp -s "\$staged/composer.lock" "\$installed/composer.lock"
            cp -R --reflink=auto "\$installed/vendor" "\$staged/vendor"
            if test '$mode' != baseline; then
                mkdir -p "\$staged/resources/mcp"
                cp "\$installed/resources/mcp/tools.json" "\$staged/resources/mcp/tools.json"
            fi
        fi
    done
    cd '$repo'
    umask 077
    export HOME=/home/orbit SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
    export SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1
    export DENO_DIR="$repo/deno-cache" XDG_CACHE_HOME="$repo/cache"
    swamp repo init --tool none --no-vault --json > init.json 2>&1 || { echo 'Swamp init failed' >&2; exit 1; }
    name=node-${op//_/-}-$suffix
    swamp workflow create \"\$name\" --json > create.json 2>&1 || { echo 'Swamp workflow creation failed' >&2; exit 1; }
    workflow=\$(find . \\( -path ./source -o -path ./candidate-source \\) -prune -o -type f -path './*workflows/*.yaml' -print -quit)
    test -n \"\$workflow\" || { echo 'Generated workflow file not found' >&2; exit 1; }
    mv proof.yaml \"\$workflow\"
    swamp workflow validate \"\$name\" --json > validation.json 2>&1 || { echo 'Swamp validation failed' >&2; exit 1; }
    timeout --kill-after=5 220 swamp workflow run \"\$name\" --input runner='$repo/bundle/fixture.sh' --json > run.json 2> run.err || true
    python3 bundle/evidence.py '$op' '$pin' '$instance' '$live' ${candidate_commit:+$candidate_commit $candidate_sha}")
retire_repo
trap - EXIT
printf '%s\n' "$evidence"

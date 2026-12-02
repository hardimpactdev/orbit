#!/usr/bin/env bash
set -euo pipefail

pin=f9f06d2cb1917ed750371897a5805e0af5b797fe
here=$(cd -- "$(dirname -- "$0")" && pwd -P)
op=${1:-role_add}
mode=${2:-baseline}
case "$mode" in
    baseline) workflow_file=proof.yaml; suffix=php-baseline ;;
    pair) workflow_file=pair.yaml; suffix=pair ;;
    *) exit 2 ;;
esac
export PATH="/home/agent/.cargo/bin:$PATH"
case "$op" in
    role_add|role_converge|role_remove) ;;
    *) exit 2 ;;
esac
export CARGO_TARGET_DIR=/home/agent/cargo-target
[[ $(hostname -s) == mig-node-tool ]]
[[ $(df -P / | awk 'NR == 2 { sub(/%/, "", $5); print $5 }') -lt 80 ]]

nested() {
    sudo -n incus exec nested-gateway -- su - orbit -c "$1"
}

repo=$(nested 'umask 077; mktemp -d /home/orbit/node-php-proof.XXXXXXXX')
[[ "$repo" =~ ^/home/orbit/node-php-proof\.[a-zA-Z0-9]{8}$ ]]
retire_repo() {
    nested "rm -rf -- '$repo' && test ! -e '$repo'"
}
trap retire_repo EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

nested "umask 077; mkdir '$repo/source' '$repo/bundle'"
git archive "$pin" apps/gateway packages/php-sdk swamp |
    nested "umask 077; tar -xf - -C '$repo/source'"
tar -cf - -C "$here" fixture.sh fixture.php observe.py evidence.py compare.py |
    nested "umask 077; tar -xf - -C '$repo/bundle'"
nested "umask 077; cat > '$repo/proof.yaml'" < "$here/../$op/$workflow_file"
if [[ -n ${SPIKE_NATS_BIN:-} ]]; then
    [[ "$mode" == pair && "$op" != role_converge ]]
    [[ $("$SPIKE_NATS_BIN" --version) == "nats-server: v2.15.2" ]]
    nested "umask 077; cat > '$repo/bundle/nats-server'; chmod 700 '$repo/bundle/nats-server'" < "$SPIKE_NATS_BIN"
fi
candidate_commit=
if [[ "$mode" == pair ]]; then
    spike=$(cd -- "$here/../../.." && pwd -P)
    [[ -z $(git -C "$spike" status --porcelain -- src/families/node_tool) ]]
    candidate_commit=$(git -C "$spike" rev-parse HEAD)
    git -C "$(git -C "$spike" rev-parse --show-toplevel)" archive "$candidate_commit" \
        apps/gateway/app/Infrastructure/Engine/RustFirewallNotices.php \
        apps/gateway/database/migrations/2027_04_02_000000_create_rust_firewall_notices.php |
        nested "umask 077; tar -xf - -C '$repo/source'"
    (cd -- "$spike" && cargo build --locked) >&2
    # The shared Cargo target may be used by other checkouts of this package.
    # Pin this inode before checking it and streaming it to the private repo.
    exec {candidate_fd}<"$CARGO_TARGET_DIR/debug/orbit-gateway-laravel-rust-queue"
    if [[ "$op" != role_converge ]]; then
        rg -a -F -q 'from node_roles where node_id = nodes.id' "/proc/$$/fd/$candidate_fd" || {
            echo 'Candidate artifact lacks the NodeUpdated snapshot query' >&2
            exit 1
        }
    fi
    nested "umask 077; cat > '$repo/bundle/candidate'; chmod 700 '$repo/bundle/candidate'" <&"$candidate_fd"
    exec {candidate_fd}<&-
fi
evidence=$(nested "set -eu
    staged='$repo/source/apps/gateway'
    installed=/home/orbit/orbit/apps/gateway
    cmp -s \"\$staged/composer.lock\" \"\$installed/composer.lock\"
    cp -R --reflink=auto \"\$installed/vendor\" \"\$staged/vendor\"
    cd '$repo'
    umask 077
    export HOME=/home/orbit SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
    export SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1
    export DENO_DIR="$repo/deno-cache" XDG_CACHE_HOME="$repo/cache"
    swamp repo init --tool none --no-vault --json > init.json 2>&1 || { echo 'Swamp init failed' >&2; exit 1; }
    name=node-${op//_/-}-$suffix
    swamp workflow create \"\$name\" --json > create.json 2>&1 || { echo 'Swamp workflow creation failed' >&2; exit 1; }
    workflow=\$(find . -path ./source -prune -o -type f -path './*workflows/*.yaml' -print -quit)
    test -n \"\$workflow\" || { echo 'Generated workflow file not found' >&2; exit 1; }
    mv proof.yaml \"\$workflow\"
    swamp workflow validate \"\$name\" --json > validation.json 2>&1 || { echo 'Swamp validation failed' >&2; exit 1; }
    timeout --kill-after=5 220 swamp workflow run \"\$name\" --input runner='$repo/bundle/fixture.sh' --json > run.json 2> run.err || true
    python3 bundle/evidence.py '$op' '$pin' $candidate_commit")
retire_repo
trap - EXIT
printf '%s\n' "$evidence"

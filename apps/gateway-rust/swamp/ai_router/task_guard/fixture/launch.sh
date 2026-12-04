#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "task-guard launch line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1 owner=$2 bundle=$3
export SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config"
export SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
export SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1
mkdir "$base/repo" "$SWAMP_CONFIG_DIR" "$base/ssh"
ssh-keygen -q -t ed25519 -N '' -f "$base/host"
ssh-keygen -q -t ed25519 -N '' -f "$base/id"
read -r type key _ <"$base/host.pub"
printf '10.44.0.3 %s %s\n' "$type" "$key" >"$base/ssh/known_hosts"
budget=535
if [[ -f $bundle/forwarder-agent-node.sh ]]; then
    printf '10.44.0.4 %s %s\n' "$type" "$key" >>"$base/ssh/known_hosts"
    budget=1040
fi
if [[ $owner == stock-php || -f $bundle/forwarder-agent-node.sh ]]; then
    cd "$base/repo"
    swamp repo init . --tool none --no-vault --no-telemetry >"$base/init.log" 2>&1
    mkdir -p "$SWAMP_HOME" grants
    cp -a --reflink=auto /home/orbit/.swamp/{deno,deno-cache} "$SWAMP_HOME/"
    export DENO_DIR="$SWAMP_HOME/deno-cache"
    cp "$bundle/swamp/workflows/"workflow-*.yaml workflows/
    cp -a "$bundle/swamp/"{extensions,ansible,manifest.yaml,proof,scripts} .
    cp "$bundle/grants/"*.yaml grants/
    printf 'trustedCollectives: [swamp, nckrtl]\n' >>.swamp.yaml
    swamp extension pull @swamp/ssh@2026.10.23.1 --yes --json >"$base/ssh-pull.log" 2>&1
    swamp extension pull @swamp/cfgmgmt@2026.11.01.1 --yes --json >"$base/cfgmgmt-pull.log" 2>&1
    swamp vault create local_encryption orbit-control-inputs --config '{"auto_generate":true}' --json >"$base/vault.log" 2>&1
    for token in serve-driver user-run user-read worker-access; do
        case "$token" in
            serve-driver) principal=user:nckrtl ;;
            user-run) principal=user:orbit-gateway ;;
            user-read) principal=user:orbit-gateway-read ;;
            worker-access) principal=worker:task-guard-enable ;;
        esac
        swamp access token mint "$token" --principal "$principal" --duration 1d --json >>"$base/mint.log" 2>&1
        swamp access token reveal "$token" --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' >"$base/$token.token"
    done
    swamp worker token create task-guard-enable-worker --duration 1d --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' >"$base/enrollment.token"
fi

touch "$base/"{systemd,runtime,ssh-ready,swamp-ready,swamp-websocket,nats,rust,executor,executor-ready,router-executor,witness-executor,consumer}.log
if [[ -f $bundle/forwarder-agent-node.sh ]]; then
    touch "$base/"{forwarder-systemd,forwarder-runtime,forwarder-executor}.log
fi
sudo -n timeout --kill-after=5 "$budget" bash -s "$base" "$owner" "$bundle" <<'OUTER'
set -eu
base=$1 owner=$2 bundle=$3
parent=$(sed -n 's/^0:://p' /proc/self/cgroup)
fixture=${bundle%/bundle}
group="/sys/fs/cgroup${parent%/}/${fixture##*/}-$owner"
mkdir "$group"
cleanup() {
    if [[ -e "$group/cgroup.kill" ]]; then printf 1 >"$group/cgroup.kill" || true; fi
    find "$group" -depth -type d -exec rmdir {} + 2>/dev/null || true
    test ! -e "$group"
}
trap cleanup EXIT
bash -c '
    echo $$ >"$4/cgroup.procs"
    exec unshare --net --pid --mount --cgroup --fork --mount-proc --kill-child bash "$3/namespace.sh" "$@"
' _ "$base" "$owner" "$bundle" "$group" >"$base/systemd.log" 2>&1
test -s "$base/result.json"
cleanup
trap - EXIT
cat "$base/result.json"
OUTER

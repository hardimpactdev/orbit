#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "launch error at line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1
owner=$2
export SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config"
export SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
export SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1
mkdir "$base/repo" "$SWAMP_CONFIG_DIR" "$base/ssh" "$base/executor"
cd "$base/repo"
swamp repo init . --tool none --no-vault --no-telemetry >"$base/init.log" 2>&1
proof=$(<"$base/proof")
cp "$base/workflow.yaml" "workflows/workflow-operation-node-${proof//_/-}.yaml"
if [[ $proof == converge ]]; then
    mv workflows/workflow-operation-node-converge.yaml workflows/workflow-operation-node-converge-direct.yaml
fi
if [[ ( $proof == agent_rekey || $proof == converge ) && $owner == stock-php ]]; then
    swamp vault create local_encryption orbit-control-inputs --json >"$base/vault.log" 2>&1
fi
if [[ ( $proof == remove || $proof == update || $proof == agent_rekey || $proof == converge ) && $owner == stock-php ]]; then
    mkdir -p "$SWAMP_HOME"
    cp -a --reflink=auto /home/orbit/.swamp/{deno,deno-cache} "$SWAMP_HOME/"
    export DENO_DIR="$SWAMP_HOME/deno-cache"
    printf 'trustedCollectives: [swamp]\n' >>.swamp.yaml
    swamp extension pull @swamp/ssh@2026.10.23.1 --yes --json >"$base/ssh-pull.log" 2>&1
    swamp extension pull @swamp/cfgmgmt@2026.11.01.1 --yes --json >"$base/cfgmgmt-pull.log" 2>&1
fi
if [[ $proof == add || $proof == base_inventory || $proof == ssh_access_converge || $proof == converge ]]; then
    mkdir -p "$SWAMP_HOME" .swamp
    cp -a --reflink=auto /home/orbit/.swamp/{deno,deno-cache} "$SWAMP_HOME/"
    sed -i '/^trustedCollectives:/d' .swamp.yaml
    printf 'trustedCollectives: [swamp, nckrtl]\n' >>.swamp.yaml
    if [[ $owner == stock-php ]]; then
        swamp extension pull @swamp/ssh@2026.10.23.1 --yes --json >"$base/ssh-pull.log" 2>&1
        if [[ $proof == ssh_access_converge ]]; then
            swamp extension pull @swamp/cfgmgmt@2026.11.01.1 --yes --json >"$base/cfgmgmt-pull.log" 2>&1
        fi
    fi
    if [[ $proof == converge ]]; then
        bash "$base/stage-converge-bundle.sh" "$base/product" "$base/converge-bundle" \
            >"$base/deno-prime.log" 2>&1
        if [[ $owner == stock-php ]]; then
            cp -a "$base/product/"{extensions,ansible,scripts,proof,manifest.yaml} .
        fi
    fi
    if [[ $proof == add ]]; then
        cp -a "$base/product/"{extensions,ansible,scripts,proof,manifest.yaml,workflows} .
        timeout 45 deno bundle --platform deno --no-lock extensions/behaviors/operations/node-enrollment-plan/plan.ts             --output "$base/enrollment.bundle.js" >"$base/deno-prime.log" 2>&1
        rm "$base/enrollment.bundle.js"
    fi
    if [[ $proof == base_inventory && $owner == stock-php ]]; then
        cp -a "$base/product/"{extensions,ansible,scripts,proof,manifest.yaml} .
        swamp vault create local_encryption orbit-control-inputs --json >"$base/vault.log" 2>&1
        DENO_DIR="$SWAMP_HOME/deno-cache" timeout 45 deno bundle --platform deno --no-lock \
            extensions/behaviors/operations/ansible-input/write.ts --output "$base/ansible-input.bundle.js" >"$base/deno-prime.log" 2>&1
        rm "$base/ansible-input.bundle.js"
    fi
fi
if [[ $proof == remove && $owner == stock-php ]]; then
    cp -a "$base/product/"{extensions,workflows,manifest.yaml} .
fi
mkdir -p grants
cp "$base/grants/"*.yaml grants/
for name in serve-driver user-run user-read worker-access; do
    case "$name" in
      serve-driver) principal=user:nckrtl ;;
      user-run) principal=user:orbit-gateway ;;
      user-read) principal=user:orbit-gateway-read ;;
      worker-access) principal=worker:firstpin ;;
    esac
    swamp access token mint "$name" --principal "$principal" --duration 1d --json >"$base/mint.log" 2>&1
    swamp access token reveal "$name" --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' >"$base/$name.token"
done
swamp worker token create firstpin-worker --duration 1d --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' >"$base/enrollment.token"
export SWAMP_SERVER_TOKEN_FILE="$base/serve-driver.token"
seconds=185
launcher=(sudo -n unshare --net --mount --pid --fork --mount-proc --kill-child)
if [[ -f $base/target.sh ]]; then
    seconds=245
    launcher=(sudo -n bash "$base/target.sh" launch "$base")
fi
timeout --kill-after=5 "$seconds" "${launcher[@]}" bash -s "$base" "$owner" <<'INNER'
set -eu
base=$1
owner=$2
export PATH=/opt/orbit/ansible/venv/bin:$PATH
readlink /proc/self/ns/pid | runuser -u orbit -- tee "$base/namespace" >/dev/null
mount --make-rprivate /
mount -t tmpfs -o mode=1777 firstpin-tmp /tmp
mkdir -p "$base/overlay"
mount -t tmpfs -o mode=0700 firstpin-overlay "$base/overlay"
mkdir "$base/overlay/upper" "$base/overlay/work"
mount -t overlay firstpin-etc -o "lowerdir=/etc/orbit,upperdir=$base/overlay/upper,workdir=$base/overlay/work" /etc/orbit
mkdir /etc/orbit/executor
mount --bind "$base/executor" /etc/orbit/executor
mount -t tmpfs -o mode=0700 firstpin-state /var/lib/orbit
mkdir -p /var/lib/orbit/executor
mount -t tmpfs -o mode=0755 firstpin-run /run
mkdir -p /run/sshd
install -d -o orbit -g orbit -m 0755 /run/orbit
mount --bind "$base/ssh" /home/orbit/.ssh
sysctl -qw net.ipv4.ip_unprivileged_port_start=0
ssh-keygen -q -t ed25519 -N '' -f "$base/host"
chown orbit:orbit "$base/host.pub"
runuser -u orbit -- ssh-keygen -q -t ed25519 -N '' -f "$base/worker-host"
runuser -u orbit -- bash -c 'umask 077; read -r type key _ <"$1/worker-host.pub"; printf "127.0.0.1 %s %s\n" "$type" "$key" >"$1/ssh/known_hosts"' _ "$base"
runuser -u orbit -- ssh-keygen -q -t ed25519 -N '' -f "$base/id"
ssh_host=127.0.0.3
if [[ $(<"$base/proof") == update ]]; then
    ssh_host=127.0.0.1
    mount -t tmpfs -o mode=0755 node-update-fixture /mnt
    mkdir -m 0755 /mnt/fixture /mnt/previous-apps
    printf 'previous apps root\n' >/mnt/previous-apps/fixture.txt
    chmod 0644 /mnt/previous-apps/fixture.txt
    chmod o+x /etc/orbit
    mkdir -p /etc/orbit/swamp-role-worker
    mount -t tmpfs -o mode=0755 node-update-ssh /etc/orbit/swamp-role-worker
    runuser -u orbit -- bash -c 'read -r type key _ <"$1/host.pub"; printf "127.0.0.1 %s %s\n" "$type" "$key" >"$1/ssh/known_hosts"' _ "$base"
    install -o orbit -g orbit -m 0600 "$base/id" /etc/orbit/swamp-role-worker/ssh-identity
fi
authorized_keys=$base/id.pub
if [[ -f $base/setup.sh ]]; then
    source "$base/setup.sh"
fi
if [[ -f $base/target.sh ]]; then
    source "$base/target.sh" setup
    if [[ -f $base/hub.sh ]]; then source "$base/hub.sh"; fi
fi
cat >"$base/sshd.conf" <<SSHD
ListenAddress $ssh_host
Port 22
HostKey $base/host
PidFile $base/sshd.pid
AuthorizedKeysFile $authorized_keys
UsePAM yes
PasswordAuthentication no
KbdInteractiveAuthentication no
Subsystem sftp internal-sftp
LogLevel VERBOSE
PermitRootLogin no
AllowUsers orbit
SSHD
if [[ $(<"$base/proof") == add ]]; then
    printf 'ListenAddress %s:22517\nForceCommand %s/mac-read\nDisableForwarding yes\nPermitTTY no\n'         "$ssh_host" "$base" >>"$base/sshd.conf"
fi
ip link set lo up
if [[ -f $base/setup.sh ]]; then
    install -o root -g orbit -m 0640 /dev/null "$base/sshd.log"
fi
/usr/sbin/sshd -f "$base/sshd.conf" -E "$base/sshd.log"
if [[ $(<"$base/proof") == update ]]; then
    runuser -u orbit -- touch "$base/ssh-preflight.log"
    runuser -u orbit -- timeout 5 ssh -n -F /dev/null -o BatchMode=yes -o StrictHostKeyChecking=yes \
        -o ConnectTimeout=2 -i /etc/orbit/swamp-role-worker/ssh-identity orbit@127.0.0.1 \
        /usr/bin/sudo -n /usr/bin/true >"$base/ssh-preflight.log" 2>&1
fi
if [[ -f $base/target.sh ]]; then
    exec bash "$base/target.sh" systemd "$base" "$owner"
fi
exec runuser -u orbit -- env HOME=/home/orbit SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config" \
    SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1 \
    SWAMP_SERVER_TOKEN_FILE="$base/serve-driver.token" DENO_DIR="$base/swamp/deno-cache" PATH="$PATH" bash "$base/runtime.sh" "$base" "$owner"
INNER

if [[ -f $base/target.sh ]]; then
    cat "$base/result.json"
fi

#!/usr/bin/env bash
# The launch process owns the cgroup. The namespace owns all target files and services.
case $1 in
    launch)
        set -euo pipefail
        base=$2
        shift 2
        parent=$(sed -n 's/^0:://p' /proc/self/cgroup)
        # The final component comes from the isolated runner directory and owner.
        group="/sys/fs/cgroup${parent%/}/${base##*/}-$(basename "${base%/bundle/runs/*}")"
        mkdir "$group"
        cleanup() {
            if [[ -e $group/cgroup.kill ]]; then printf 1 >"$group/cgroup.kill"; fi
            find "$group" -depth -type d -exec rmdir {} +
            test ! -e "$group"
        }
        trap cleanup EXIT
        trap 'exit 143' TERM
        bash -c '
            echo $$ >"$1/cgroup.procs"
            export NODE_PROOF_CGROUP=$1
            shift
            exec unshare --net --pid --mount --cgroup --fork --mount-proc --kill-child "$@"
        ' _ "$group" "$@"
        ;;
    setup)
        ssh_host=127.0.0.1
        chmod o+x /etc/orbit
        install -d -m 0755 /etc/orbit/{agent,swamp-role-worker}
        mount -t tmpfs -o mode=0755 observer-fixture /etc/orbit/agent
        mount -t tmpfs -o mode=0755 observer-executor /etc/orbit/executor
        mount -t tmpfs -o mode=0755 observer-ssh /etc/orbit/swamp-role-worker
        mount -t tmpfs -o mode=0755 observer-units /etc/systemd/system
        mount --bind "$NODE_PROOF_CGROUP" /sys/fs/cgroup
        mkdir "$base/overlay/bin-upper" "$base/overlay/bin-work"
        chmod 0755 "$base/overlay/bin-upper"
        mount -t overlay observer-binaries -o "lowerdir=/usr/local/bin,upperdir=$base/overlay/bin-upper,workdir=$base/overlay/bin-work" /usr/local/bin
        install -o orbit -g orbit -m 0600 "$base/id" /etc/orbit/swamp-role-worker/ssh-identity
        install -m 0755 "$base/agent" /usr/local/bin/orbit-agent
        runuser -u orbit -- ssh-keygen -q -t ed25519 -N '' -f "$base/recovery"
        cat "$base/id.pub" "$base/recovery.pub" >"$base/authorized"
        chmod 0644 "$base/authorized"
        authorized_keys=$base/authorized
        runuser -u orbit -- bash -c '
            read -r type key _ <"$1/host.pub"
            printf "127.0.0.1 %s %s\n" "$type" "$key" >"$1/ssh/known_hosts"
        ' _ "$base"
        openssl rand -hex 32 | tr -d '\n' >"$base/old-secret"
        install -m 0600 "$base/old-secret" /etc/orbit/agent/secret
        chown orbit:orbit "$base/old-secret"
        php -r '
            $pair = sodium_crypto_box_keypair();
            $public = sodium_crypto_box_publickey($pair);
            $secret = sodium_crypto_box_secretkey($pair);
            $challenge = random_bytes(32);
            file_put_contents("/etc/orbit/executor/agent-rekey.key", $secret);
            $installed = file_get_contents("/etc/orbit/executor/agent-rekey.key");
            if (sodium_crypto_box_seal_open(sodium_crypto_box_seal($challenge, $public),
                sodium_crypto_box_keypair_from_secretkey_and_publickey($installed, $public)) !== $challenge) {
                exit(1);
            }
            file_put_contents($argv[1], json_encode([1 => base64_encode($public)]));
        ' "$base/recipient.json"
        chown orbit:orbit "$base/recipient.json"
        printf 'gateway_url = "https://gateway.orbit"\ngateway_address = "127.0.0.1"\n' >/etc/orbit/agent/config.toml
        ;;
    systemd)
        set -euo pipefail
        base=$2 owner=$3
        cat >/etc/systemd/system/orbit-agent.service <<UNIT
[Unit]
DefaultDependencies=no
[Service]
ExecStart=/usr/local/bin/orbit-agent
StandardOutput=append:$base/agent-observer.log
StandardError=inherit
UNIT
        cat >/etc/systemd/system/node-proof.target <<'UNIT'
[Unit]
DefaultDependencies=no
Wants=dbus.socket dbus.service node-proof.service
UNIT
        cat >/etc/systemd/system/node-proof.service <<UNIT
[Unit]
DefaultDependencies=no
[Service]
Type=oneshot
TimeoutStartSec=225
ExecStart=/bin/bash $base/target.sh run $base $owner
StandardOutput=append:$base/runtime.log
StandardError=inherit
UNIT
        # Keep the distribution's socket activation and D-Bus policy. The
        # disposable target supplies its own boot dependencies and /run.
        for unit in dbus.socket dbus.service; do
            sed -e '/^Wants=sysinit.target/d' -e '/^After=sysinit.target/d' \
                "/usr/lib/systemd/system/$unit" >"/etc/systemd/system/$unit"
        done
        sed -i '/^\[Unit\]/a After=dbus.service' /etc/systemd/system/node-proof.service
        export container=lxc
        exec /lib/systemd/systemd --system --unit=node-proof.target --log-target=console --log-level=warning
        ;;
    run)
        set -euo pipefail
        base=$2 owner=$3
        trap 'systemctl --no-block exit' EXIT
        runuser -u orbit -- env HOME=/home/orbit SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config" \
            SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1 \
            SWAMP_SERVER_TOKEN_FILE="$base/serve-driver.token" DENO_DIR="$base/swamp/deno-cache" \
            PATH="/opt/orbit/ansible/venv/bin:$PATH" bash "$base/runtime.sh" "$base" "$owner" >"$base/result.json"
        ;;
esac

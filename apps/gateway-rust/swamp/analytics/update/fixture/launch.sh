#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "analytics launch failed at line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1
owner=$2
export SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config"
export SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
export SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1
mkdir "$base/repo" "$SWAMP_CONFIG_DIR" "$base/ssh"
cd "$base/repo"
if [[ $owner == stock-php || -f $base/native-candidate ]]; then
    swamp repo init . --tool none --no-vault --no-telemetry >"$base/init.log" 2>&1
    cp "$base/stock-swamp/workflows/"workflow-*.yaml workflows/
    cp -a "$base/stock-swamp/extensions" .
    mkdir -p "$SWAMP_HOME" grants
    cp -a --reflink=auto /home/orbit/.swamp/{deno,deno-cache} "$SWAMP_HOME/"
    export DENO_DIR="$SWAMP_HOME/deno-cache"
    printf 'trustedCollectives: [swamp, nckrtl]\n' >>.swamp.yaml
    swamp extension pull @swamp/ssh@2026.10.23.1 --yes --json >"$base/ssh-pull.log" 2>&1
    swamp vault create local_encryption orbit-control-inputs --config '{"auto_generate":true}' --json >"$base/vault.log" 2>&1
    cp "$base/grants/"*.yaml grants/
    for name in serve-driver user-run user-read worker-access; do
        case "$name" in
          serve-driver) principal=user:nckrtl ;;
          user-run) principal=user:orbit-gateway ;;
          user-read) principal=user:orbit-gateway-read ;;
          worker-access) principal=worker:firstpin ;;
        esac
        swamp access token mint "$name" --principal "$principal" --duration 1d --json >>"$base/mint.log" 2>&1
        swamp access token reveal "$name" --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' >"$base/$name.token"
    done
    swamp worker token create firstpin-worker --duration 1d --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' >"$base/enrollment.token"
fi
timeout --kill-after=5 360 sudo -n unshare --net --mount --pid --fork --mount-proc --kill-child bash -s "$base" "$owner" <<'INNER'
set -Eeuo pipefail
trap 'printf "analytics launch failed at inner line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1
owner=$2
readlink /proc/self/ns/pid | runuser -u orbit -- tee "$base/namespace" >/dev/null
mount --make-rprivate /
mount -t tmpfs -o mode=1777 analytics-tmp /tmp
mount -t tmpfs -o mode=0755 analytics-run /run
mkdir "$base/overlay"
mount -t tmpfs -o mode=0700 analytics-overlay "$base/overlay"
mkdir "$base/overlay/upper" "$base/overlay/work"
mount -t overlay analytics-etc -o "lowerdir=/etc/orbit,upperdir=$base/overlay/upper,workdir=$base/overlay/work" /etc/orbit
chmod 0755 /etc/orbit
mkdir -p /etc/orbit/executor
mount -t tmpfs -o mode=0755 analytics-state /var/lib/orbit
mkdir /var/lib/orbit/executor
mount -t tmpfs -o mode=0700 analytics-journal /var/lib/orbit/executor
install -d -o orbit -g orbit -m 0700 "$base/executor"
mount --bind "$base/executor" /etc/orbit/executor
mkdir -p /etc/orbit/swamp-role-worker
mount -t tmpfs -o mode=0755 analytics-ssh /etc/orbit/swamp-role-worker
mkdir -p /run/sshd /run/lock
install -d -o orbit -g orbit -m 0755 /run/orbit
mount --bind "$base/ssh" /home/orbit/.ssh
ip link set lo up
sysctl -qw net.ipv4.ip_unprivileged_port_start=0
ssh-keygen -q -t ed25519 -N '' -f "$base/host"
chown orbit:orbit "$base/host.pub"
runuser -u orbit -- ssh-keygen -q -t ed25519 -N '' -f "$base/id"
install -o orbit -g orbit -m 0600 "$base/id" /etc/orbit/swamp-role-worker/ssh-identity
cat >"$base/sshd.conf" <<SSHD
ListenAddress 127.0.0.1
Port 22
HostKey $base/host
PidFile $base/sshd.pid
AuthorizedKeysFile $base/id.pub
UsePAM yes
PasswordAuthentication no
KbdInteractiveAuthentication no
Subsystem sftp internal-sftp
LogLevel ERROR
PermitRootLogin no
AllowUsers orbit
SSHD
/usr/sbin/sshd -f "$base/sshd.conf" -E "$base/sshd.log"
cd "$base"
export PATH="$base/docker:$PATH" DOCKER_CONFIG="$base/docker-config" DOCKER_HOST=unix:///run/docker.sock
# Stock uses the standard Docker pathname. Give it a private /usr view.
mkdir -p "$base/usr-overlay/"{upper,work}
chmod --reference=/usr "$base/usr-overlay/upper"
mount -t overlay analytics-usr -o "lowerdir=/usr,upperdir=$base/usr-overlay/upper,workdir=$base/usr-overlay/work" /usr
install -m 0755 "$base/docker/docker" /usr/bin/docker
source "$base/stack.sh"
chown orbit:orbit plausible.env
runuser -u orbit -- env HOME=/home/orbit SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config" \
    SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1 \
    SWAMP_SERVER_TOKEN_FILE="$base/serve-driver.token" DENO_DIR="$base/swamp/deno-cache" \
    PATH="$PATH" bash "$base/runtime.sh" "$base" "$owner"
read -r name <"$base/container-name"
docker rm -fv pg clickhouse "$name" >/dev/null
test -z "$(docker ps -aq)"
test -z "$(docker volume ls -q)"
kill -TERM "$daemon"
INNER

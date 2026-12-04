#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "metrics launch failed at line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1
owner=$2
export SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config"
export SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
export SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1
mkdir "$base/repo" "$SWAMP_CONFIG_DIR" "$base/ssh"
cd "$base/repo"
if [[ $owner == stock-php ]]; then
    swamp repo init . --tool none --no-vault --no-telemetry >"$base/init.log" 2>&1
    cp "$base/workflow.yaml" workflows/workflow-operation-metrics-credentials-reset.yaml
    mkdir -p "$SWAMP_HOME" grants
    cp -a --reflink=auto /home/orbit/.swamp/{deno,deno-cache} "$SWAMP_HOME/"
    export DENO_DIR="$SWAMP_HOME/deno-cache"
    printf 'trustedCollectives: [swamp]\n' >>.swamp.yaml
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
    if [[ -x $base/vault-probe ]]; then
        swamp access token mint rotated-run --principal user:orbit-gateway --duration 1d --json >>"$base/mint.log" 2>&1
        swamp access token reveal rotated-run --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' >"$base/rotated-run.token"
    fi
    swamp worker token create firstpin-worker --duration 1d --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' >"$base/enrollment.token"
fi
timeout --kill-after=5 200 sudo -n unshare --net --mount --pid --fork --mount-proc --kill-child bash -s "$base" "$owner" <<'INNER'
set -Eeuo pipefail
trap 'printf "metrics launch failed at inner line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1
owner=$2
readlink /proc/self/ns/pid | runuser -u orbit -- tee "$base/namespace" >/dev/null
mount --make-rprivate /
mount -t tmpfs -o mode=1777 metrics-tmp /tmp
mount -t tmpfs -o mode=0755 metrics-run /run
mkdir "$base/overlay"
mount -t tmpfs -o mode=0700 metrics-overlay "$base/overlay"
mkdir "$base/overlay/upper" "$base/overlay/work"
mount -t overlay metrics-etc -o "lowerdir=/etc/orbit,upperdir=$base/overlay/upper,workdir=$base/overlay/work" /etc/orbit
chmod o+x /etc/orbit
mkdir -p /etc/orbit/swamp-role-worker
mount -t tmpfs -o mode=0755 metrics-ssh /etc/orbit/swamp-role-worker
mkdir -p /run/sshd
install -d -o orbit -g orbit -m 0755 /run/orbit
mount --bind "$base/ssh" /home/orbit/.ssh
ip link set lo up
sysctl -qw net.ipv4.ip_unprivileged_port_start=0
ssh-keygen -q -t ed25519 -N '' -f "$base/host"
chown orbit:orbit "$base/host.pub"
runuser -u orbit -- ssh-keygen -q -t ed25519 -N '' -f "$base/id"
install -o orbit -g orbit -m 0600 "$base/id" /etc/orbit/swamp-role-worker/ssh-identity
cat >"$base/sshd.conf" <<SSHD
ListenAddress 127.0.0.3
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
runuser -u orbit -- sh -ec 'umask 077; openssl rand -hex 24 >"$1/grafana-password"' _ "$base"
install -o 472 -g 472 -m 0400 "$base/grafana-password" "$base/container-password"

export PATH="$base/docker:$PATH" DOCKER_CONFIG="$base/docker-config" DOCKER_HOST=unix:///run/docker.sock
python3 "$base/registry.py" "$base/images" >"$base/registry.log" 2>&1 &
dockerd --registry-mirror=http://127.0.0.1:5000 --host="$DOCKER_HOST" --data-root="$base/docker-data" \
    --exec-root=/run/docker-exec --pidfile=/run/docker.pid --storage-driver=vfs --exec-opt native.cgroupdriver=cgroupfs \
    --bridge=none --iptables=false --ip6tables=false --ip-masq=false >"$base/docker.log" 2>&1 &
for attempt in {1..30}; do
    if docker version --format '{{.Server.Version}}' >"$base/docker-version.log" 2>&1; then break; fi
    sleep .5
done
docker pull --quiet grafana/grafana:12.1.1 >"$base/pull.log" 2>&1
docker run --name fixture-grafana -d --network host --log-driver none \
    -e GF_SERVER_HTTP_ADDR=127.0.0.3 -e GF_ANALYTICS_REPORTING_ENABLED=false \
    -e GF_ANALYTICS_CHECK_FOR_UPDATES=false -e GF_ANALYTICS_CHECK_FOR_PLUGIN_UPDATES=false \
    -e GF_SECURITY_ADMIN_PASSWORD__FILE=/run/grafana-password \
    --volume "$base/container-password:/run/grafana-password:ro" grafana/grafana:12.1.1 >"$base/grafana.log" 2>&1
for attempt in {1..60}; do
    if curl --noproxy '*' -fs http://127.0.0.3:3000/api/health >/dev/null; then break; fi
    sleep .5
done
curl --noproxy '*' -fs http://127.0.0.3:3000/api/health >/dev/null
runuser -u orbit -- env HOME=/home/orbit SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config" \
    SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1 \
    SWAMP_SERVER_TOKEN_FILE="$base/serve-driver.token" DENO_DIR="$base/swamp/deno-cache" \
    bash "$base/runtime.sh" "$base" "$owner"
docker rm -fv fixture-grafana >/dev/null
test -z "$(docker ps -aq)"
test -z "$(docker volume ls -q)"
kill -TERM "$(cat /run/docker.pid)"
INNER

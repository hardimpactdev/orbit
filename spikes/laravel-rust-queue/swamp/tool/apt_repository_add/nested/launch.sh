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
if [[ $(cat "$base/case") == cluster.router_set ]]; then
    swamp vault create local_encryption orbit-control-inputs --json >"$base/vault.log" 2>&1
fi
for name in serve-driver user-run user-read worker-access; do
    case "$name" in
      serve-driver) principal=user:nckrtl ;;
      user-run) principal=user:orbit-gateway ;;
      user-read) principal=user:orbit-gateway-read ;;
      worker-access) principal=worker:router-tool ;;
    esac
    swamp access token mint "$name" --principal "$principal" --duration 1d --json >"$base/mint.log" 2>&1
    swamp access token reveal "$name" --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' >"$base/$name.token"
done
swamp worker token create router-tool-worker --duration 1d --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' >"$base/enrollment.token"
cp -a "$base/product/"{extensions,ansible,scripts,proof,manifest.yaml} .
python3 "$base/select-workflows.py" "$(cat "$base/case")" "$base/product/workflows" workflows
mkdir -p .swamp
mkdir -p "$SWAMP_HOME"
cp -a --reflink=auto /home/orbit/.swamp/deno-cache "$SWAMP_HOME/"
export DENO_DIR="$SWAMP_HOME/deno-cache"
timeout 45 deno bundle --platform deno --no-lock \
    "$base/repo/extensions/behaviors/operations/ansible-input/write.ts" \
    --output "$base/ansible-input.bundle.js" >"$base/deno-prime.log" 2>&1
rm "$base/ansible-input.bundle.js"
cp -a /home/orbit/orbit/swamp/.swamp/pulled-extensions .swamp/
case $(cat "$base/case") in
    tool.install|tool.remove|tool.update|tool.converge)
        # Stock Swamp registers all pulled models before it reports ready. Warm the missing
        # model dependencies through the instance egress proxy before entering the private network.
        timeout 45 deno cache --no-lock \
            .swamp/pulled-extensions/@swamp/cfgmgmt/models/{copy_file,template}.ts \
            >>"$base/deno-prime.log" 2>&1
        ;;
esac
sed -i '/^trustedCollectives:/d' .swamp.yaml
printf 'trustedCollectives: [swamp, nckrtl]\n' >>.swamp.yaml
mkdir -p grants
cp "$base/grants/"*.yaml grants/
export SWAMP_SERVER_TOKEN_FILE="$base/serve-driver.token"
timeout --kill-after=5 540 sudo -n unshare --net --mount --pid --fork --mount-proc --kill-child bash -s "$base" "$owner" <<'INNER'
set -eu
base=$1
owner=$2
readlink /proc/self/ns/pid | runuser -u orbit -- tee "$base/namespace" >/dev/null
mount --make-rprivate /
case $(cat "$base/case") in
    tool.install|tool.remove|tool.update|tool.converge)
        mount -t tmpfs -o mode=1777 router-tool-var-tmp /var/tmp
        ;;
esac
for path in /etc/apt /var/lib/apt /var/lib/dpkg /var/cache/apt /var/log /etc/ssl/certs /etc/ufw /etc/default /usr/local/share/ca-certificates /opt; do
    upper="$base/mounts$path/upper"
    work="$base/mounts$path/work"
    mkdir -p "$upper" "$work"
    chown --reference="$path" "$upper"
    chmod --reference="$path" "$upper"
    mount -t overlay router-tool-overlay -o "lowerdir=$path,upperdir=$upper,workdir=$work" "$path"
done
if [[ $(cat "$base/case") == cluster.router_set ]]; then
    mount -t tmpfs -o mode=0755 router-tool-dpkg /var/lib/dpkg
    touch /var/lib/dpkg/status
    dpkg --install "$base/public/router-prior/"*.deb >"$base/dpkg-seed.log" 2>&1
fi
mkdir -p /opt/orbit-clients
mount -t tmpfs -o mode=0755 router-tool-clients /opt/orbit-clients
install -d -m 0755 /opt/orbit-clients/{bin,proof-client}
rm -f /etc/apt/sources.list /etc/apt/sources.list.d/* /etc/apt/apt.conf.d/*
rm -rf /var/lib/apt/lists/*
cat >/etc/apt/apt.conf.d/99-proof <<'APT'
APT::Get::List-Cleanup "false";
Acquire::Languages "none";
Acquire::http::Proxy "DIRECT";
Acquire::https::Proxy "DIRECT";
Acquire::https::Timeout "8";
Acquire::Retries "0";
APT
chmod 0644 /etc/apt/apt.conf.d/99-proof

mount -t tmpfs -o mode=1777 router-tool-tmp /tmp
mount -t tmpfs -o mode=0700 router-tool-root /root
mount -t tmpfs -o mode=0700,uid="$(id -u orbit)",gid="$(id -g orbit)" router-tool-ansible /home/orbit/.ansible
mkdir -p "$base/overlay"
mount -t tmpfs -o mode=0700 router-tool-overlay "$base/overlay"
mkdir "$base/overlay/upper" "$base/overlay/work"
chown --reference=/etc/orbit "$base/overlay/upper"
chmod --reference=/etc/orbit "$base/overlay/upper"
mount -t overlay router-tool-etc -o "lowerdir=/etc/orbit,upperdir=$base/overlay/upper,workdir=$base/overlay/work" /etc/orbit
mkdir /etc/orbit/executor
mount --bind "$base/executor" /etc/orbit/executor
mount -t tmpfs -o mode=0700 router-tool-state /var/lib/orbit
mkdir -p /var/lib/orbit/executor
mount -t tmpfs -o mode=0755 router-tool-run /run
mkdir -p /run/sshd
install -d -o orbit -g orbit -m 0700 /run/router-tool
install -d -o orbit -g orbit -m 0755 /run/orbit
if [[ $owner == php && -f $base/release-scenario ]]; then
    printf '%s\n' "$base" >/run/router-tool/release-fixture
    install -m 0755 /usr/bin/mv /run/router-tool/stock-mv
    install -m 0755 "$base/stock-mv" /run/router-tool/publication-mv
    mount --bind /run/router-tool/publication-mv /usr/bin/mv
fi
mount --bind "$base/ssh" /home/orbit/.ssh
sysctl -qw net.ipv4.ip_unprivileged_port_start=0
ssh-keygen -q -t ed25519 -N '' -f "$base/host"
chown orbit:orbit "$base/host.pub"
runuser -u orbit -- bash -c 'umask 077; read -r type key _ <"$1/host.pub"; printf "127.0.0.1 %s %s\n" "$type" "$key" >"$1/ssh/known_hosts"' _ "$base"
runuser -u orbit -- ssh-keygen -q -t ed25519 -N '' -f "$base/id"
install -d -m 0755 /etc/orbit/swamp-role-worker
mount -t tmpfs -o mode=0755 router-tool-ssh /etc/orbit/swamp-role-worker
install -o orbit -g orbit -m 0600 "$base/id" /etc/orbit/swamp-role-worker/ssh-identity
cat >"$base/sshd.conf" <<SSHD
ListenAddress 127.0.0.1
Port 22
HostKey $base/host
PidFile $base/sshd.pid
AuthorizedKeysFile $base/id.pub
UsePAM yes
PasswordAuthentication no
PermitRootLogin no
AllowUsers orbit
SetEnv NO_PROXY=fixture.test,swamp.orbit,gateway.orbit,127.0.0.1,127.0.0.2 no_proxy=fixture.test,swamp.orbit,gateway.orbit,127.0.0.1,127.0.0.2
SSHD
ip link set lo up
if [[ $(cat "$base/case") == cluster.router_set ]]; then
    LC_ALL=C /usr/sbin/ufw --force enable >"$base/ufw-setup.log" 2>&1
    LC_ALL=C /usr/sbin/ufw status | grep -Fxq "Status: active"
fi
test -z "$(ip route show default)"
test -z "$(ip -6 route show default)"
# Names resolve locally inside this mount namespace.
cp /etc/hosts "$base/hosts"
printf '\n127.0.0.1 swamp.orbit fixture.test\n127.0.0.2 gateway.orbit\n' >>"$base/hosts"
chmod 0644 "$base/hosts"
mount --bind "$base/hosts" /etc/hosts
printf 'NO_PROXY=fixture.test,swamp.orbit,gateway.orbit,127.0.0.1,127.0.0.2\nno_proxy=fixture.test,swamp.orbit,gateway.orbit,127.0.0.1,127.0.0.2\n' >"$base/environment"
chmod 0644 "$base/environment"
mount --bind "$base/environment" /etc/environment
/usr/sbin/sshd -f "$base/sshd.conf" -E "$base/sshd.log"
exec runuser -u orbit -- env -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u http_proxy -u https_proxy -u all_proxy \
    HOME=/home/orbit DENO_DIR="$base/swamp/deno-cache" SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config" \
    SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1 \
    SWAMP_SERVER_TOKEN_FILE="$base/serve-driver.token" bash "$base/runtime.sh" "$base" "$owner"
INNER

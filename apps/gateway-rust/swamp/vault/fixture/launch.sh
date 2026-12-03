#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "vault launch failed at line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1
owner=$2
export SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config"
export SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
export SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1 DENO_DIR="$base/swamp/deno-cache"
mkdir "$base/repo" "$SWAMP_CONFIG_DIR"
cd "$base/repo"
swamp repo init . --tool none --no-vault --no-telemetry >"$base/init.log" 2>&1
cp -a "$base/stock-swamp/"{workflows,extensions} .
mkdir -p "$SWAMP_HOME" grants
cp -a --reflink=auto /home/orbit/.swamp/{deno,deno-cache} "$SWAMP_HOME/"
"$SWAMP_HOME/deno/deno" cache extensions/behaviors/operations/vault-sync/mod.ts >"$base/deno.log" 2>&1
swamp vault create local_encryption orbit-control-inputs --config '{"auto_generate":true}' --json >"$base/vault.log" 2>&1
cp "$base/grants/"*.yaml grants/
for pair in serve-driver:user:nckrtl user-run:user:orbit-gateway user-read:user:orbit-gateway-read worker-access:worker:vaultproof; do
    name=${pair%%:*}
    principal=${pair#*:}
    swamp access token mint "$name" --principal "$principal" --duration 1d --json >>"$base/mint.log" 2>&1
    swamp access token reveal "$name" --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' >"$base/$name.token"
done
swamp worker token create vault-proof-worker --duration 1d --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' >"$base/enrollment.token"

timeout --kill-after=5 900 sudo -n unshare --net --mount --pid --fork --mount-proc --kill-child bash -s "$base" "$owner" <<'INNER'
set -Eeuo pipefail
trap 'printf "vault launch failed at line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1
owner=$2
readlink /proc/self/ns/pid | runuser -u orbit -- tee "$base/namespace" >/dev/null
mount --make-rprivate /
mount -t tmpfs -o mode=1777 vault-tmp /tmp
mount -t tmpfs -o mode=0755 vault-run /run
install -d -o orbit -g orbit -m 0755 /run/orbit
mount -t tmpfs -o mode=0755 vault-ca /usr/local/share/ca-certificates
ip link set lo up
sysctl -qw net.ipv4.ip_unprivileged_port_start=0
printf '127.0.0.1 localhost swamp.orbit vault-proof.orbit reverb.orbit\n::1 localhost\n' >"$base/hosts"
chmod 644 "$base/hosts"
mount --bind "$base/hosts" /etc/hosts
runuser -u orbit -- bash -ec '
    cd "$1"
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 \
        -subj /CN=Orbit-Vault-Proof-CA -addext "basicConstraints=critical,CA:TRUE" \
        -keyout ca.key -out root.pem
    openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
        -subj /CN=vault-proof.orbit \
        -addext "subjectAltName=DNS:vault-proof.orbit,DNS:swamp.orbit,DNS:reverb.orbit,IP:127.0.0.2" \
        -addext "basicConstraints=critical,CA:FALSE" -addext "extendedKeyUsage=serverAuth" \
        -out tls.csr -keyout tls.key
    openssl x509 -req -in tls.csr -CA root.pem -CAkey ca.key -CAcreateserial \
        -days 1 -copy_extensions copy -out tls.pem
    rm -f ca.key tls.csr root.srl
' _ "$base" >"$base/tls.log" 2>&1
install -m 0644 "$base/root.pem" /usr/local/share/ca-certificates/orbit-root.crt
exec runuser -u orbit -- env -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u http_proxy -u https_proxy -u all_proxy \
    HOME=/home/orbit SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config" SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key \
    SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1 SWAMP_SERVER_TOKEN_FILE="$base/serve-driver.token" DENO_DIR="$base/swamp/deno-cache" \
    bash "$base/runtime.sh" "$base" "$owner"
INNER

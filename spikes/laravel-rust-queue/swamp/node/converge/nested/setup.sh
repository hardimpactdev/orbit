#!/usr/bin/env bash
# Sourced after the database and machine bus are ready, before any admission.
export APP_VERSION
APP_VERSION=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["commit"])' "$base/agent-manifest.json")
export ORBIT_CLI_RELEASE_STATIC_MANIFEST="$base/cli-manifest.json"
export ORBIT_NODE_CONVERGE_BUNDLE
ORBIT_NODE_CONVERGE_BUNDLE="$base/converge-bundle"
mkdir "$ORBIT_HOME/ca"
openssl req -x509 -newkey rsa:4096 -nodes -days 1 -subj /CN=ConvergeProofCA \
    -addext 'basicConstraints=critical,CA:TRUE' -out "$ORBIT_HOME/ca/root.pem" -keyout "$base/converge-ca.key" >"$base/converge-ca.log" 2>&1
digest_dir="/tmp/orbit-ansible-$(cat /proc/sys/kernel/random/uuid)"
mkdir -m 0700 "$digest_dir"
script="$base/source/spikes/laravel-rust-queue/swamp/node/converge/phase-digests.ts"
php "$base/digests.php" intent "$base" | deno run --cached-only --quiet \
    --allow-read="$ORBIT_NODE_CONVERGE_BUNDLE,$digest_dir" --allow-write="$digest_dir" \
    "$script" "$ORBIT_NODE_CONVERGE_BUNDLE" "$digest_dir" >"$base/digests.log" 2>&1
php "$base/digests.php" record <"$digest_dir/digests.json"
cp "$digest_dir/digests.json" "$base/held-digests.json"
rm -r "$digest_dir"
cli_path=$(<"$base/cli-path")
[[ $cli_path == /usr/local/bin/orbit-0.11115.0 ]]
sudo -n install -m 0755 "$base/cli" "$cli_path"
sudo -n ln -s "${cli_path##*/}" /usr/local/bin/orbit

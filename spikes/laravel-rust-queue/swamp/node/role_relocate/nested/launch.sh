#!/usr/bin/env bash
set -euo pipefail
umask 077
bundle=$1 base=$2 owner=$3
export SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config"
export SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
export SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1 DENO_DIR="$base/swamp/deno-cache"
printf 'swamp-repo\n' >"$base/checkpoint"
mkdir "$base/repo" "$SWAMP_CONFIG_DIR" "$SWAMP_HOME"
cd "$base/repo"
swamp repo init . --tool none --no-vault --no-telemetry >"$base/init.log" 2>&1
cp -a "$bundle/product/"{extensions,scripts,ansible,proof,manifest.yaml} .
python3 - "$bundle/product/workflows" <<'PYTHON'
import re
import sys
from pathlib import Path
from shutil import copyfile

source = Path(sys.argv[1])
destination = Path("workflows")
pending = ["operation-node-role-relocate"]
seen = set()
while pending:
    name = pending.pop()
    if name in seen:
        continue
    seen.add(name)
    workflow = source / f"workflow-{name}.yaml"
    copyfile(workflow, destination / workflow.name)
    pending.extend(re.findall(r"workflowIdOrName:\s+([a-z0-9][a-z0-9-]+)", workflow.read_text()))
PYTHON
mkdir -p grants
cp "$bundle/grants/"*.yaml grants/
if [[ $owner == stock-php ]]; then
    printf 'swamp-stock-extensions\n' >"$base/checkpoint"
    cp -a --reflink=auto /home/orbit/.swamp/{deno,deno-cache} "$SWAMP_HOME/"
    sed -i '/^trustedCollectives:/d' .swamp.yaml
    printf 'trustedCollectives: [swamp, nckrtl]\n' >>.swamp.yaml
    swamp extension pull @swamp/ssh@2026.10.23.1 --yes --json >/dev/null
    swamp extension pull @swamp/cfgmgmt@2026.11.01.1 --yes --json >/dev/null
    swamp vault create local_encryption orbit-control-inputs --json >/dev/null
fi
printf 'swamp-enrollment\n' >"$base/checkpoint"
mint() {
    swamp access token mint "$1" --principal "$2" --duration 1d --json >/dev/null
    swamp access token reveal "$1" --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' >"$base/$1.token"
}
mint serve-driver user:nckrtl
mint user-run user:orbit-gateway
mint user-read user:orbit-gateway-read
mint worker-access worker:firstpin
swamp worker token create firstpin-worker --duration 1d --json |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])' >"$base/enrollment.token"
sudo -n bash "$bundle/isolate.sh" "$bundle" "$base" "$owner"

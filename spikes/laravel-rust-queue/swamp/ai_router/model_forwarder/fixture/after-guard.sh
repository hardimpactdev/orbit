#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "model-forwarder fixture: after-guard-line-%s\n" "$LINENO" >&2' ERR
umask 077
base=$1 owner=$2 bundle=$3
[[ $base =~ ^/home/orbit/task-guard-[A-Za-z0-9]{8}/legs/(stock-php|rust)$ ]]
[[ $(readlink /proc/self/ns/pid) == "$(<"$base/namespace")" && $bundle == "${base%/legs/*}/bundle" ]]
declare -F as_witness >/dev/null
as_witness php "$bundle/forwarder-observe.php" apply "$base" "$owner" >"$base/forwarder-apply.json"
bash "$bundle/forwarder-agent-node.sh" verify "$base" "$owner" "$bundle" >"$base/forwarder-host.json"
bash "$bundle/host-check.sh" apply >"$base/guard-after-forwarder.json"
python3 - "$base" >"$base/result.json" <<'PYTHON'
import json
import sys
from pathlib import Path

base = Path(sys.argv[1])
load = lambda name: json.loads((base / f"{name}.json").read_text())
guard = load("guard-after-forwarder")
print(json.dumps(load("forwarder-apply") | load("forwarder-host") | {"outside_timeout": guard["outside_timeout"]}))
PYTHON

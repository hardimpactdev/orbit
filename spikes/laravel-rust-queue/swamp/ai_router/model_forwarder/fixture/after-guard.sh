#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "model-forwarder fixture: after-guard-line-%s\n" "$LINENO" >&2' ERR
umask 077
base=$1 owner=$2 bundle=$3
[[ $base =~ ^/home/orbit/task-guard-[A-Za-z0-9]{8}/legs/(stock-php|rust)$ ]]
[[ $(readlink /proc/self/ns/pid) == "$(<"$base/namespace")" && $bundle == "${base%/legs/*}/bundle" ]]
declare -F as_witness >/dev/null
if ! as_witness php "$bundle/forwarder-observe.php" apply "$base" "$owner" >"$base/forwarder-apply.json"; then
    bash "$bundle/forwarder-agent-node.sh" verify "$base" "$owner" "$bundle" diagnostic || true
    exit 1
fi
bash "$bundle/forwarder-agent-node.sh" verify "$base" "$owner" "$bundle" >"$base/forwarder-host.json"
bash "$bundle/host-check.sh" apply >"$base/guard-after-forwarder.json"
# Both legs use the ordinary stock workflow to remove a guard that still has
# an active forwarder. The forwarder withdrawal then has a guard-off intent.
as_witness php "$bundle/observe.php" remove "$base" stock-php >"$base/forwarder-guard-removal.json"
bash "$bundle/host-check.sh" remove >"$base/forwarder-guard-removed-host.json"
bash "$bundle/forwarder-agent-node.sh" verify "$base" "$owner" "$bundle" guard-off >"$base/forwarder-guard-off.json"
as_witness php "$bundle/forwarder-observe.php" withdraw "$base" "$owner" >"$base/forwarder-withdrawal.json"
bash "$bundle/forwarder-agent-node.sh" verify "$base" "$owner" "$bundle" withdrawn >"$base/forwarder-withdrawn-host.json"
bash "$bundle/host-check.sh" remove >"$base/forwarder-guard-still-off.json"
python3 - "$base" >"$base/result.json" <<'PYTHON'
import json
import sys
from pathlib import Path

base = Path(sys.argv[1])
load = lambda name: json.loads((base / f"{name}.json").read_text())
guard = load("guard-after-forwarder")
print(json.dumps(load("forwarder-apply") | load("forwarder-host") | {
    "outside_timeout": guard["outside_timeout"],
    "guard_removal": load("forwarder-guard-removal") | load("forwarder-guard-removed-host"),
    "guard_off": load("forwarder-guard-off"),
    "withdrawal": load("forwarder-withdrawal") | load("forwarder-withdrawn-host") |
                  {"guard_still_absent": load("forwarder-guard-still-off")["guard_absent"]},
}))
PYTHON

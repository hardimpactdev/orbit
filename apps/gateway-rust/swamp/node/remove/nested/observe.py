import http.client
import json
import re
import sqlite3
import ssl
import subprocess
import sys
import time
from contextlib import closing
from pathlib import Path
from uuid import UUID

base = Path(sys.argv[1])
owner = sys.argv[2]
tls = ssl.create_default_context(cafile=str(base / "cert.pem"))


def command(*args):
    return subprocess.check_output(args, text=True, timeout=15, stderr=subprocess.DEVNULL)


def request(method, path, expected=200):
    body = json.dumps({"offline": True, "force": True}) if method == "DELETE" else None
    with closing(http.client.HTTPSConnection("127.0.0.2", 18443, context=tls, timeout=10)) as conn:
        conn.request(method, "/api/v1/" + path, body=body, headers={
            "Accept": "application/json",
            "Content-Type": "application/json",
            "Idempotency-Key": "paired-offline-removal",
        })
        response = conn.getresponse()
        obj = json.load(response)
        assert response.status == expected, f"wave14_http_status={response.status} code={obj.get('error', {}).get('code')}"
        return obj.get("data")


def native_history(run_id):
    return json.loads(command("swamp", "workflow", "history", "get", run_id,
                              "--server", "ws://127.0.0.1:9418",
                              "--token-file", str(base / "user-read.token"), "--json"))


def record_native_failure(op_id):
    with closing(sqlite3.connect(base / "gateway.sqlite")) as db:
        state, = db.execute("select state from operations where id=?", (op_id,)).fetchone()
    identifiers = [json.loads(state)["swamp_run_id"]]
    report = []
    observed = set()
    while identifiers and len(observed) < 6:
        run_id = identifiers.pop(0)
        if run_id in observed:
            continue
        observed.add(run_id)
        try:
            history = native_history(run_id)
        except (ValueError, subprocess.SubprocessError):
            continue
        for job in history.get("jobs", []):
            for step in job.get("steps", []):
                if step["status"] != "failed":
                    continue
                serialized = json.dumps(step)
                signals = re.findall(
                    r"(?i)permission denied|no such file or directory|no matching worker|no ready worker|"
                    r"command not found|unknown host|host key verification failed|connection refused|"
                    r"failed to (?:compile|download)|denied|timed out|unsupported|invalid|"
                    r"not found|not allowed|cannot open|unrecognized|exit code [0-9]+|"
                    r"workflow|validation|child|execution|missing|required|could not|failed|"
                    r"invalid argument|authentication|nonzero|extension|version|resolve|worker|"
                    r"no module named [a-z_]+|[a-z_]+(?:[.][a-z_]+){1,2}_failed", serialized,
                )
                report.append({"step": step["name"], "fields": sorted(step), "signals": sorted(set(signals))})
                identifiers.extend(re.findall(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", serialized))
    (base / "native-diagnostics.json").write_text(json.dumps(report))


def peers():
    return dict(line.split() for line in command("sudo", "-n", "wg", "show", "orbit", "allowed-ips").splitlines())


def digest(path):
    return command("sudo", "-n", "sha256sum", path).split()[0]


def check_dns():
    for name, status in (("gateway.orbit", "NOERROR"), ("departing.orbit", "NXDOMAIN")):
        reply = command("dig", "+time=2", "+tries=1", "+norecurse", "@127.0.0.1", name, "A")
        assert f"status: {status}," in reply and "aa" in reply.split(";; flags: ")[1].split(";")[0].split()
        if status == "NOERROR":
            assert "\t127.0.0.1" in reply


peer_dir = "/etc/wireguard/orbit-peers.d"
departing = (base / "departing.pub").read_text().strip()
neighbor = (base / "neighbor.pub").read_text().strip()
assert peers() == {departing: "127.0.0.3/32", neighbor: "127.0.0.4/32"}
departing_path = f"{peer_dir}/2.conf"
digest(departing_path)
neighbor_digest = digest(f"{peer_dir}/3.conf")
check_dns()
command("sudo", "-n", "nft", "add", "table", "inet", "remove_proof")
command("sudo", "-n", "nft", "add", "chain", "inet", "remove_proof", "egress",
        "{ type filter hook output priority -150; policy accept; }")
command("sudo", "-n", "nft", "add", "rule", "inet", "remove_proof", "egress",
        "ip", "daddr", "127.0.0.3", "counter")

started = time.monotonic()
op_id = request("DELETE", "nodes/2", 202)["id"]
assert request("DELETE", "nodes/2", 202)["id"] == op_id
while time.monotonic() - started < 150:
    command("php", str(base / "seed.php"), "reconcile")
    operation = request("GET", f"operations/{op_id}")
    if operation["status"] in {"succeeded", "failed", "cancelled"}:
        break
    time.sleep(1)
if owner == "stock-php" and operation["status"] != "succeeded":
    record_native_failure(op_id)
assert operation["status"] == "succeeded", (operation["status"], operation.get("error_code"))
terminal_ms = round((time.monotonic() - started) * 1000)
assert request("DELETE", "nodes/2", 202)["id"] == op_id
result = operation["result"]
assert result == {
    "schema_version": 1, "node_id": 2, "name": "target", "removed": True, "offline": True,
    "roles_shed": [],
    "retained_on_node": [
        "User account, installed packages, application data, role release data and volumes, and host-side WireGuard configuration",
        "Metrics node exporter package, its Orbit systemd drop-in and its firewall rule for port 9100",
        "Node agent, its systemd unit, binary, and /etc/orbit/agent configuration",
        "Swamp worker unit, credentials and cache",
        "Orbit management SSH keys",
    ],
    "follow_up": "Discard the Node or clear the reported retained artifacts when it is reachable.",
}
assert peers() == {neighbor: "127.0.0.4/32"}
assert subprocess.run(["sudo", "-n", "test", "!", "-e", departing_path], check=False).returncode == 0
assert digest(f"{peer_dir}/3.conf") == neighbor_digest
check_dns()
catalog = json.loads(command("sudo", "-n", "cat", "/var/lib/orbit/private-dns/catalog.json"))
assert catalog["requesters"] == {"127.0.0.1": 1, "127.0.0.4": 3}
assert "counter packets 0 bytes 0" in command("sudo", "-n", "nft", "list", "chain",
                                               "inet", "remove_proof", "egress")
with closing(sqlite3.connect(base / "gateway.sqlite")) as db:
    row, = db.execute("select state,lock_key from operations where kind='node.remove'").fetchall()
    state = json.loads(row[0])
    assert row[1] is None
    assert db.execute("select id from nodes order by id").fetchall() == [(1,), (3,)]
    assert not db.execute("select 1 from route_publication_holds where operation_id=?", (op_id,)).fetchall()
    steps = db.execute("select name,node_id,status from operation_engine_steps where operation_id=? order by id",
                       (op_id,)).fetchall()

events = [json.loads(line) for line in (base / "wire.log").read_text().splitlines() if line.startswith("{")]
orders = [event for event in events if event["sid"] == 3]
receipts = [event for event in events if event["sid"] == 2]
reads = [event for event in events if event["sid"] == 4]
run_id = state["swamp_run_id"]
verdict = {
    "owner": owner, "status": "succeeded", "terminal_ms": terminal_ms,
    "normalized_result": result, "independent_effects": True, "replay_same_operation": True,
    "no_departing_node_access": True, "hold_released": True, "replay_after_deletion": True,
    "signed_orders": len(orders), "signed_receipts": len(receipts), "signed_reads": len(reads),
}
if owner == "rust":
    assert run_id == f"engine-{op_id}" and state["engine"]["owner"] == "rust"
    assert len(steps) == 24 and steps[-1][0] == "verify-departing-dns"
    assert all(node == 1 and status == "done" for _, node, status in steps)
    assert len(orders) == len(receipts) == 5 and len(reads) == 22
    assert all(event["signature_verified"] for event in orders + reads)
    for order, receipt in zip(orders, receipts, strict=True):
        sent, received = order["body"], receipt["body"]["line"]
        assert sent["operation"] == received["operation"]
        assert sent["action"] == received["action"] and sent["target"] == received["target"] == "1"
        assert sent["nonce"] in receipt["headers"] and received["status"] == "applied"
    verdict["receipt_bindings_verified"] = True
else:
    UUID(run_id)
    assert not steps and orders == receipts == reads == []
    history = native_history(run_id)
    job, = [job for job in history["jobs"] if job["name"] == "remove"]
    step, = [step for step in job["steps"] if step["name"] == "Confirm Node removal"]
    assert step["status"] == "succeeded"
    verdict.update(native_run_id=run_id, native_job="remove", native_step="Confirm Node removal")
print(json.dumps(verdict))

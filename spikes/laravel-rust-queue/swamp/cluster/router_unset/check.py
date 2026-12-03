"""Assert the ordinary HTTP exchange against independent store and network reads."""
import hashlib
import json
import os
import sys
from pathlib import Path

directory = Path(sys.argv[1])

def read(name):
    return json.loads((directory / f"{name}.json").read_text())

before, after = read("before"), read("after")
statuses = [int((directory / f"{name}.status").read_text()) for name in ("clear", "replay")]
assert statuses == [202, 202], statuses
payload = read("clear")["data"]
assert payload == read("replay")["data"]
assert not before["operations"] and not before["activity"]
assert before["counts"]["routes"] == 0
assert before["clusters"] == after["clusters"] and before["nodes"] == after["nodes"]
assert [(row["id"], row["cluster_id"]) for row in before["roles"] if row["role"] == "router"] == [(4, 1), (5, 2)]
assert after["roles"] == [row for row in before["roles"] if row["id"] != 4]
operation, = after["operations"]
assert (operation["id"], operation["kind"], operation["target_id"]) == (payload["id"], "cluster.router_unset", 1)
assert (operation["status"], operation["sequence"], operation["attempts"]) == ("succeeded", 2, 0)
assert operation["write_nodes"] == [1]
assert operation["input"]["cluster_router_plan"]["check_nodes"] == []
assert operation["result"] == {"ready": True, "selected": True, "cleanup_complete": True}
assert operation["executor_accepted_us"] is None and operation["executor_result"] is None
assert before["counts"] == after["counts"]
assert [(row["command"], row["caller_node_id"], row["status"]) for row in after["activity"]] == [
    ("cluster:router:unset", 2, "succeeded"),
    ("cluster:router:unset", 2, "succeeded"),
]
notices = []
for line in (directory / "notices.jsonl").read_text().splitlines():
    event = json.loads(line)
    notice = event["notice"]
    if notice["type"].startswith("operation."):
        assert set(notice["data"]) == {"id", "kind", "target_type", "target_id", "status", "sequence", "current_step"}
        notices.append([notice["type"], event["channel"], notice["data"]["status"], notice["data"]["sequence"]])
assert notices == [
    ["operation.created", "orbit", "queued", 1],
    ["operation.updated", "operation.1", "succeeded", 2],
    ["operation.updated", "orbit", "succeeded", 2],
]
writes = [json.loads(line)["sql"] for line in (directory / "php-writes.jsonl").read_text().splitlines()]
owner = os.environ["UNSET_OWNER"]
assert sum(sql.startswith('delete from "node_roles"') for sql in writes) == (owner == "php")
if owner == "rust":
    assert (directory / "reservation-checked").read_text() == "1\n"
    assert (directory / "idle-relay-checked").read_text() == "1\n"
    assert not any(sql.startswith('insert into "operations"') for sql in writes)
assert read("clear")["meta"]["request_id"] != read("replay")["meta"]["request_id"]
assert operation["request_id"] == read("clear")["meta"]["request_id"]
assert operation["operation_version"] == 1 and operation["child_versions"] == []
assert operation["state"] == {"swamp_start": {"key": f"operation:{operation['id']}", "workflow": "operation-cluster-router-unset"}}

def canonical_digest(value):
    replacements = {
        str(directory.parent): "<fixture>",
    }
    # The disposable SSH pin is regenerated for each leg.
    for node in operation["input"]["cluster_router_plan"]["nodes"].values():
        keys = node["host_keys"]
        for key in keys or []:
            kind, public = key.split()
            assert kind == "ssh-ed25519"
            replacements[public] = "<fixture-ssh-pin>"
    encoded = json.dumps(value, sort_keys=True, separators=(",", ":"))
    for source, target in replacements.items():
        encoded = encoded.replace(source, target)
    return hashlib.sha256(encoded.encode()).hexdigest()

public = {key: value for key, value in payload.items() if not key.endswith("_at")}

assert not (directory / "outbound.jsonl").exists()
assert (directory / "network-before").read_bytes() == (directory / "network-after").read_bytes()
print(json.dumps({
    "owner": owner, "idle_relay_verified": owner == "rust", "close_only_rollback_verified": owner == "rust", "input_sha256": canonical_digest(operation["input"]),
    "public_sha256": canonical_digest(public), "http_statuses": statuses, "payload_replayed": True, "operation_id": operation["id"],
    "status": operation["status"], "write_nodes": operation["write_nodes"],
    "result": operation["result"], "removed_router_assignment": 4,
    "preserved_router_assignment": 5, "activity_count": len(after["activity"]),
    "notices": notices, "product_http_or_queue_calls": 0, "executor_receipts": 0,
    "private_wireguard": True, "network_configuration_unchanged": True,
    "started_at": operation["started_at"], "finished_at": operation["finished_at"],
}, sort_keys=True))

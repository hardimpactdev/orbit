"""Check the ordinary native leg and compare its full stock payload to the other leg."""
import json
from pathlib import Path
import sys

JOB = Path(sys.argv[1])
FIRST = "f36336a8-2e96-41da-be23-7ad0114b59f6"
REPLAY = "15fd2b73-2ef2-4880-94c7-8fd99ea98443"
ROLES = ("gateway", "router", "neighbor")

def load(path):
    return json.loads(path.read_text())

def qualify(directory):
    status = (directory / "up.headers").read_text().splitlines()[0]
    assert status.startswith("HTTP/1.1 200 "), status
    assert (directory / "up.html").stat().st_size > 0
    before = load(directory / "before.json")
    assert before["journal"] == "wal"
    assert before["operations"] == before["activity"] == []
    assert not any(before["counts"].values())
    assert [(row["id"], row["state"], row["tld"]) for row in before["clusters"]] == [
        (1, "inactive", None), (2, "inactive", None),
    ]
    assert [(row["id"], row["node_id"], row["cluster_id"], row["role"], row["status"]) for row in before["roles"]] == [
        (1, 1, None, "gateway", "active"), (2, 1, None, "vpn", "active"), (3, 1, None, "swamp", "active"),
        (4, 2, 1, "router", "active"), (5, 3, 2, "router", "active"),
    ]
    assert [(row["id"], row["cluster_id"], row["status"]) for row in before["nodes"]] == [
        (1, None, "active"), (2, 1, "active"), (3, 2, "active"),
    ]
    assert all(row["failed_step"] is None and row["error_code"] is None for row in before["roles"])
    for role in ROLES:
        host = (directory / f"host-before-{role}").read_text()
        assert host.endswith("nftables:\n"), role
        assert "orbit:router-lan" not in host, role
        if role != "neighbor":
            assert not any(marker in host for marker in (
                "/etc/caddy/Caddyfile", "/etc/caddy/orbit-certificates", "orbit-records.conf",
                "/var/lib/orbit/private-dns/catalog.json", "orbit-scopes.conf",
            )), role
        else:
            assert "/etc/caddy/Caddyfile" in host and "/etc/dnsmasq.d/orbit-records.conf" in host
    return before

def act(leg):
    directory = JOB / leg
    before = qualify(directory)
    after = load(directory / "after.json")
    replayed = load(directory / "replayed.json")
    response, replay = (load(directory / f"{step}.json") for step in ("clear", "replay"))
    for step in ("clear", "replay"):
        status = (directory / f"{step}.headers").read_text().splitlines()[0]
        assert status.startswith("HTTP/1.1 202 "), status
    assert response["data"] == replay["data"]
    assert response["meta"] == {"request_id": FIRST} and replay["meta"] == {"request_id": REPLAY}
    assert after["journal"] == replayed["journal"] == "wal"
    for snapshot in (after, replayed):
        assert snapshot["nodes"] == before["nodes"] and snapshot["clusters"] == before["clusters"]
        assert snapshot["roles"] == [row for row in before["roles"] if row["id"] != 4]
        assert not any(snapshot["counts"].values())
    assert after["operations"] == replayed["operations"] and len(after["operations"]) == 1
    operation = after["operations"][0]
    assert (operation["id"], operation["kind"], operation["target_type"], operation["target_id"], operation["node_id"]) == (
        response["data"]["id"], "cluster.router_unset", "cluster_router", 1, 2,
    )
    assert (operation["status"], operation["sequence"], operation["operation_version"], operation["attempts"]) == ("succeeded", 2, 1, 0)
    assert operation["write_nodes"] == [1] and operation["child_versions"] == []
    assert operation["request_id"] == FIRST and operation["triggered_by"] == "operator"
    assert operation["input"]["assignment_ids"] == [4]
    assert operation["input"]["cluster_router_plan"]["check_nodes"] == []
    assert operation["result"] == {"ready": True, "selected": True, "cleanup_complete": True}
    assert operation["state"] == {"swamp_start": {"key": f"operation:{operation['id']}", "workflow": "operation-cluster-router-unset"}}
    for name in ("dispatched_at", "executor_accepted_us", "executor_result_received_us", "executor_result", "lock_key"):
        assert operation[name] is None
    expected_activity = [dict(request_id=request, command="cluster:router:unset", caller_node_id=2,
                              caller_ip="10.247.45.2", status="succeeded", error_code=None) for request in (FIRST, REPLAY)]
    assert after["activity"] == expected_activity[:1] and replayed["activity"] == expected_activity
    observed = [json.loads(line) for line in (directory / "notices.jsonl").read_text().splitlines()]
    notices = []
    for item in observed:
        notice = item["notice"]
        if notice["type"].startswith("operation."):
            assert set(notice["data"]) == {"id", "kind", "target_type", "target_id", "status", "sequence", "current_step"}
            assert item["request_id"] == FIRST
            assert (notice["data"]["id"], notice["data"]["kind"], notice["data"]["target_type"], notice["data"]["target_id"]) == (
                operation["id"], operation["kind"], operation["target_type"], operation["target_id"],
            )
            notices.append([notice["type"], item["channel"], notice["data"]["status"], notice["data"]["sequence"]])
    assert notices == [
        ["operation.created", "orbit", "queued", 1],
        ["operation.updated", f"operation.{operation['id']}", "succeeded", 2],
        ["operation.updated", "orbit", "succeeded", 2],
    ]
    assert not (directory / "outbound.jsonl").exists()
    for role in ROLES:
        baseline = (directory / f"host-before-{role}").read_bytes()
        assert all((directory / f"host-{phase}-{role}").read_bytes() == baseline for phase in ("after", "replayed")), role
    writes = [json.loads(line)["sql"] for line in (directory / "php-writes.jsonl").read_text().splitlines()]
    if leg == "rust":
        assert all('"operations"' not in sql and '"node_roles"' not in sql for sql in writes)
        assert any('delete from "rust_cluster_router_unset_notices"' in sql for sql in writes)
    else:
        assert any('insert into "operations"' in sql for sql in writes)
        assert any('delete from "node_roles"' in sql for sql in writes)
    print(json.dumps({"owner": leg, "operation_count": 1, "write_nodes": [1], "replay": True, "notices": notices,
                      "activity_count": 2, "exact_delete": True, "unchanged_host": True,
                      "product_http_or_queue_calls": 0, "executor_receipts": 0}))

def normalize(value):
    if isinstance(value, dict):
        return {key: ("fixture public SSH pin" if key == "host_keys" else normalize(item))
                for key, item in value.items()
                if key not in {"created_at", "updated_at", "started_at", "finished_at", "ready_at", "current_step_observed_at", "current_step_started_at"}}
    if isinstance(value, list):
        return [normalize(item) for item in value]
    return value

def compare():
    stock, rust = [load(JOB / leg / "after.json") for leg in ("php", "rust")]
    assert normalize(stock) == normalize(rust)
    assert normalize(load(JOB / "php/clear.json")) == normalize(load(JOB / "rust/clear.json"))
    print(json.dumps({"status": "matched", "normalized": ["fixture SSH public pins", "timestamps"],
                      "stock": load(JOB / "php/round-trip.json"), "rust": load(JOB / "rust/round-trip.json")}, indent=2))

if sys.argv[2] == "compare":
    compare()
elif sys.argv[3] == "qualify":
    qualify(JOB / sys.argv[2])
    print(json.dumps({"ready": True, "private_wireguard": True, "wire_capture_status": 200,
                      "managed_resources_clean": True, "assignment_id": 4}))
else:
    act(sys.argv[2])

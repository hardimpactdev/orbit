"""Independently verify the committed receipt and the PHP public replay."""
import json
from pathlib import Path
import sqlite3
import sys

evidence = Path(sys.argv[1])

def read(name):
    return json.loads((evidence / f"{name}.json").read_text())

def lines(name):
    return [json.loads(line) for line in (evidence / f"{name}.jsonl").read_text().splitlines()]

clear, replay, conflict = (read(name) for name in ("clear", "replay", "conflict"))
assert clear["status"] == replay["status"] == 202, (clear["status"], replay["status"])
assert clear["body"]["data"] == replay["body"]["data"]
assert clear["body"]["meta"]["request_id"] != replay["body"]["meta"]["request_id"]
assert conflict["status"] == 409 and conflict["body"]["error"]["code"] == "operation.idempotency_conflict"
payload = clear["body"]["data"]
assert payload["status"] == "succeeded" and payload["sequence"] == 2

writes = [entry["sql"] for entry in lines("php-writes")]
assert all('"operations"' not in sql and '"node_roles"' not in sql for sql in writes), "PHP wrote the candidate result"
assert any('delete from "rust_cluster_router_unset_notices"' in sql for sql in writes), "PHP did not claim a Rust batch"
notices = [
    [notice["notice"]["type"], notice["channel"], notice["notice"]["data"]["status"], notice["notice"]["data"]["sequence"]]
    for notice in lines("notices") if notice["notice"]["type"].startswith("operation.")
]
assert notices == [
    ["operation.created", "orbit", "queued", 1],
    ["operation.updated", f"operation.{payload['id']}", "succeeded", 2],
    ["operation.updated", "orbit", "succeeded", 2],
]
assert not (evidence / "outbound.jsonl").exists()
db = sqlite3.connect(f"file:{sys.argv[2]}?mode=ro", uri=True)
row = db.execute(
    "select id,node_id,status,sequence,operation_version,input,result,state,request_id,write_nodes "
    "from operations where kind='cluster.router_unset'"
).fetchall()
assert len(row) == 1
op, node, status, sequence, version, raw_input, result, state, request, write_nodes = row[0]
assert (op, node, status, sequence, version) == (payload["id"], 2, "succeeded", 2, 1)
assert request == clear["body"]["meta"]["request_id"]
assert json.loads(raw_input)["assignment_ids"] == [4]
assert json.loads(result) == {"ready": True, "selected": True, "cleanup_complete": True}
assert json.loads(state) == {"swamp_start": {"key": f"operation:{op}", "workflow": "operation-cluster-router-unset"}}
assert db.execute("select id from node_roles order by id").fetchall() == [(1,), (2,), (3,), (5,)]
assert db.execute("select id from clusters order by id").fetchall() == [(1,), (2,)]
assert db.execute("select count(*) from rust_cluster_router_unset_notices").fetchone() == (0,)
assert db.execute("select count(*) from rust_firewall_notices").fetchone() == (0,)
activity = db.execute(
    "select request_id,command,caller_node_id,caller_ip,status,error_code from activity_log order by id"
).fetchall()
assert [(row[1], *row[2:]) for row in activity] == [
    ("cluster:router:unset", 2, "10.247.45.2", "succeeded", None),
    ("cluster:router:unset", 2, "10.247.45.2", "succeeded", None),
    ("cluster:router:unset", 2, "10.247.45.2", "failed", "operation.idempotency_conflict"),
], activity
projection = json.loads(write_nodes) if write_nodes is not None else None
print(json.dumps({
    "candidate_commit": True, "public_payload_replay": True, "key_conflict": True,
    "stock_notices": notices, "activity_rows": len(activity), "exact_delete": True,
    "php_product_http_or_queue_calls": 0, "observed_write_nodes": projection,
    "expected_write_nodes": [1], "complete_projection": projection == [1],
}, indent=2))
assert projection == [1], "stock RouteWriteNodes records the active VPN Node even for equal renders"

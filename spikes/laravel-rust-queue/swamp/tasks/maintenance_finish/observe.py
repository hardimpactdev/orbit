"""Exercise the ordinary Project observe admission and check the nested finish."""
import hashlib
import http.client
import json
from pathlib import Path
import sqlite3
import ssl
import subprocess
import sys
import time
from uuid import UUID

base = Path(sys.argv[1])
owner = sys.argv[2]
bundle = base.parent
context = ssl.create_default_context(cafile=str(bundle / "ca.pem"))


def submit():
    return int(subprocess.check_output(
        ["php", str(bundle / "scenario.php"), "observe", str(base)],
        cwd=bundle / "apps/gateway", timeout=15, text=True,
    ))


def operation(operation_id):
    connection = http.client.HTTPSConnection("gateway.orbit", context=context, timeout=10)
    try:
        connection.request("GET", f"/api/v1/operations/{operation_id}", headers={"Accept": "application/json"})
        reply = connection.getresponse()
        assert reply.status == 200, "operation HTTP status"
        return json.load(reply)["data"]
    finally:
        connection.close()


parent = submit()
for _ in range(120):
    result = operation(parent)
    if result["status"] in ("failed", "cancelled", "interrupted", "succeeded"):
        break
    time.sleep(.5)
assert result["status"] == "succeeded", "observe terminal status"
assert submit() == parent, "scheduled observation replay"
with sqlite3.connect(f"file:{base / 'gateway.sqlite'}?mode=ro", uri=True) as db:
    state = json.loads(db.execute("select state from operations where id=?", (parent,)).fetchone()[0])
    if owner == "rust":
        assert state["engine"]["owner"] == "rust", "observe owner"
        run_id = state["project_native_run_id"]
    else:
        assert "engine" not in state, "stock observe owner"
        run_id = state["swamp_run_id"]
    UUID(run_id)
    group, status, instance, watched, completion, number, links = db.execute(
        """select id,status,taskable_id,watched_pr_state,watched_pr_completion,watched_pr_number,maintenance
           from tasks where project_id=32 and parent_id is null"""
    ).fetchone()
    assert (status, instance, watched, completion, number) == ("completed", None, "closed", "closed", 43), "completed watched group"
    links = json.loads(links)
    check, publish = [links[key] for key in ("check_operation_id", "publish_operation_id")]
    for op_id, kind in ((check, "tasks.check"), (publish, "tasks.publish")):
        assert db.execute("select kind,target_id,status from operations where id=?", (op_id,)).fetchone() == (
            kind, group, "succeeded"
        ), "linked work remains bound"
    finish, = db.execute(
        """select status,target_id,result,idempotency_key,idempotency_fingerprint,lock_key,
           json_extract(state,'$.swamp_run_id') from operations where kind='tasks.maintenance_finish'"""
    ).fetchall()
    key = f"maintenance-finish:{group}:{publish}"
    assert finish[:2] == ("succeeded", group), "finish target and status"
    assert json.loads(finish[2]) == {"group_id": group, "instance_id": None, "released": True}, "finish result"
    assert finish[3:] == (key, hashlib.sha256(key.encode()).hexdigest(), None, None), "finish fences"
    assert db.execute("select count(*) from operation_engine_steps").fetchone() == (0,), "zero Node orders"

events = [json.loads(line)["event"] for line in (base / "forge.log").read_text().splitlines()]
assert events.count("watched_pr_read") == 1, "one watched PR read"
assert "expected_head_put" not in events, "zero forge writes"
observed = {
    "parent_status": result["status"], "finish_status": finish[0],
    "group_status": status, "watch_completion": completion, "watch_number": number,
    "released": True, "bound_check_and_publish": True, "idempotent_replay": True,
    "finish_workflow_runs": 0, "node_orders": 0, "forge_writes": 0,
}
(base / "verdict.json").write_text(json.dumps({"observe_run_id": run_id, "observed": observed}) + "\n")
print("maintenance_finish=settled replay=stable node_orders=0")

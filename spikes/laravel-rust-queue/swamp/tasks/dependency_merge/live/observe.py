"""Call two ordinary Gateway endpoints and inspect the resulting provider state."""
import http.client
import json
from pathlib import Path
import sqlite3
import ssl
import sys
import time
from uuid import UUID

base = Path(sys.argv[1])
context = ssl.create_default_context(cafile=str(base.parent / "ca.pem"))
head = "b" * 40
merge = "c" * 40


def request(path, status, data=None, key=None):
    connection = http.client.HTTPSConnection("gateway.orbit", context=context, timeout=10)
    headers = {"Accept": "application/json", "Content-Type": "application/json"}
    if key:
        headers["Idempotency-Key"] = key
    try:
        connection.request("GET" if data is None else "POST", "/api/v1/" + path,
                           None if data is None else json.dumps(data), headers)
        response = connection.getresponse()
        obj = json.load(response)
        assert response.status == status, (path, response.status, obj.get("error", {}).get("code"))
        return obj["data"]
    finally:
        connection.close()


def independent_read():
    connection = http.client.HTTPConnection("127.0.0.1", int((base / "forge.port").read_text()), timeout=5)
    try:
        connection.request("GET", "/proof-state")
        response = connection.getresponse()
        assert response.status == 200
        row = json.load(response)
        return {
            "number": row["number"], "head": row["head"]["sha"], "base": row["base"]["ref"], "base_tip": row["base"]["sha"],
            "draft": row["draft"], "merged": row["merged"], "merge_sha": row["merge_commit_sha"],
            "reviewers": row["requested_reviewers"],
        }
    finally:
        connection.close()


def run(fields, before):
    started = time.monotonic()
    key = "task-dependency-proof"
    route = "tasks/1/dependency-merge"
    operation = request(route, 202, fields, key)["id"]
    for attempt in range(120):
        row = request(f"operations/{operation}", 200)
        if row["status"] in {"succeeded", "failed", "cancelled", "interrupted"}:
            break
        time.sleep(.5)
    assert row["status"] == "succeeded", (row["status"], row.get("error", {}).get("code"))
    elapsed_ms = round((time.monotonic() - started) * 1000)
    with sqlite3.connect(base / "gateway.sqlite") as db:
        raw, lock = db.execute("SELECT state, lock_key FROM operations WHERE id = ?", (operation,)).fetchone()
        state = json.loads(raw)
        assert db.execute("SELECT count(*) FROM operation_engine_steps WHERE operation_id = ?", (operation,)).fetchone()[0] == 0
    assert lock is None
    if base.name == "rust":
        assert state["engine"]["owner"] == "rust"
        assert state["engine"]["local_plan"] == "tasks.dependency_merge.r1"
        UUID(state["dependency_policy_run_id"])
        assert state["engine"]["base_commit"] == before["base_tip"]
        if before["merged"]:
            assert state["engine"]["observed_merge_sha"] == merge
            assert "forge_write_claimed" not in state["engine"]
        else:
            assert state["engine"]["forge_write_claimed"]
        assert "forge_grant" not in state["engine"]
        assert state["swamp_run_id"] == f"engine-{operation}"
    else:
        assert "engine" not in state
        UUID(state["swamp_run_id"])
    assert request(route, 202, fields, key)["id"] == operation
    return row["result"], {"id": operation, "native_run": state["swamp_run_id"],
                           "policy_run": state.get("dependency_policy_run_id", state["swamp_run_id"]),
                           "elapsed_ms": elapsed_ms, "polls": attempt + 1}


before = independent_read()
assert not before["draft"]
merged, run = run({"head_sha": head, "publish_operation_id": 1}, before)
after = independent_read()
assert merged == {"head_sha": head, "merged": True, "merge_sha": merge}
assert after == {**before, "merged": True, "merge_sha": merge, "base_tip": merge}
(base / "result.json").write_text(json.dumps({
    "operations": {"dependency_merge": merged},
    "already_merged": before["merged"],
    "independent_forge": {"dependency_merge": after},
    "calls": {"dependency_merge": run},
}))
print("task_pr_live=passed")

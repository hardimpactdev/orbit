"""Submit an ordinary publish, then compare Gateway, forge and signed receipts."""
import http.client
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import time
import yaml

base = Path(sys.argv[1])
port = int((base / "gateway-port").read_text())
fixture = json.loads((base / "fixture.json").read_text())
check = int((base / "check").read_text())
scenario = (base / "scenario").read_text().strip()


def request(path, status, body=None):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
    headers = {"Accept": "application/json", "Content-Type": "application/json", "Idempotency-Key": "task-publish-live"}
    try:
        connection.request("GET" if body is None else "POST", "/api/v1/" + path,
                           None if body is None else json.dumps(body), headers)
        response = connection.getresponse()
        value = json.load(response)
        assert response.status == status, (path, response.status, value.get("error", {}).get("code"))
        return value["data"]
    finally:
        connection.close()


started = time.monotonic()
payload = {"check": check, "pull_request": {"title": "Checked publication", "body": "Fixture contents.", "draft": True}}
operation = request("tasks/1/publish", 202, payload)["id"]
for attempt in range(440):
    row = request(f"operations/{operation}", 200)
    if row["status"] in {"succeeded", "failed", "cancelled", "interrupted"}:
        break
    time.sleep(.5)
if scenario == "workflow-refusal":
    expected = {"error_code": "tasks.publish_workflow_change", "refused": [".github/workflows/check.yml"], "refused_more": 0}
    assert row["status"] == "failed" and row["result"] == expected, row["result"]
    with sqlite3.connect(base / "gateway.sqlite") as db:
        raw_state, fence = db.execute("SELECT state, lock_key FROM operations WHERE id = ?", (operation,)).fetchone()
        assert db.execute("SELECT count(*) FROM operation_engine_steps WHERE operation_id=?", (operation,)).fetchone() == (0,)
    assert fence is None
    state = json.loads(raw_state)
    assert ("publish_read_provider" in state) == (base.name == "rust")
    run = state["swamp_run_id"]
    history = yaml.safe_load(next((base / "repo").rglob(f"workflow-run-{run}.yaml")).read_text())
    assert history["status"] == "failed"
    by_name = {step["stepName"]: step for job in history["jobs"] for step in job["steps"]}
    cleanup = ("Discard the copy scratch", "Remove local scratch")
    assert by_name["Check the base"]["status"] == "failed"
    assert all(by_name[name]["status"] == "succeeded" for name in cleanup)
    events = [json.loads(line) for line in (base / "forge-audit.jsonl").read_text().splitlines()]
    assert all(event["event"] not in {"receive_pack", "same_draft_patch"} for event in events)
    assert sum(event["event"] == "mint" for event in events) == sum(event["event"] == "revoke" for event in events)
    remote = base / "git/example/proof.git"
    assert subprocess.check_output(["git", "--git-dir", str(remote), "rev-parse", "refs/heads/task-1"], text=True).strip() == fixture["start"]
    (base / "result.json").write_text(json.dumps({
        "operation": operation, "owner": base.name,
        "observed": {"result": row["result"], "head_updated": False, "grants_retired": True},
        "provider_run": run, "signed_steps": [],
        "native_workflow": history["workflowName"], "native_jobs": {
            job["jobName"]: job["status"] for job in history["jobs"]
        }, "native_assert": "Check the base", "native_cleanup": list(cleanup),
        "seconds": round(time.monotonic() - started, 2),
    }))
    print("publish_live=passed")
    sys.exit(0)
assert row["status"] == "succeeded", (row["status"], row.get("error", {}).get("code"))
expected = {
    "branch": "task-1", "commit": fixture["head"], "base_commit": fixture["start"], "default_commit": fixture["start"],
    "behind_by": 0, "overlapping_paths": [], "overlapping_more": 0, "merged_default": None,
    "pull_request_number": 7, "pull_request_url": "https://github.com/example/proof/pull/7",
}
assert row["result"] == expected, row["result"]
remote = base / "git/example/proof.git"
git = ["git", "--git-dir", str(remote), "rev-parse"]
assert subprocess.check_output(git + ["refs/heads/main"], text=True).strip() == fixture["start"]
assert subprocess.check_output(git + ["refs/heads/task-1"], text=True).strip() == fixture["head"]
with sqlite3.connect(base / "gateway.sqlite") as db:
    raw_state, fence = db.execute("SELECT state, lock_key FROM operations WHERE id = ?", (operation,)).fetchone()
    pr = db.execute("SELECT watched_pr_number, watched_pr_state FROM tasks WHERE id=1").fetchone()
    steps = db.execute("SELECT name,status,sends FROM operation_engine_steps WHERE operation_id=? ORDER BY id", (operation,)).fetchall()
    captured = dict(db.execute("SELECT name,output FROM operation_engine_steps WHERE operation_id=? AND action IN ('git.bundle.ensure','git.ref.push')", (operation,)))
assert fence is None and pr == (7, "open")
state = json.loads(raw_state)
signed = [name for name, status, sends in steps if status == "done" and sends > 0]
events = [json.loads(line) for line in (base / "forge-audit.jsonl").read_text().splitlines()]
push = [event for event in events if event["event"] == "receive_pack"]
assert push == [{"event": "receive_pack", "before": fixture["start"], "after": fixture["head"]}]
assert sum(event["event"] == "mint" for event in events) == sum(event["event"] == "revoke" for event in events)
forged_patches = sum(event["event"] == "same_draft_patch" for event in events)
if scenario == "docs-waiver":
    assert not signed and forged_patches == 0
    assert sum(event["event"] == "waiver_draft_patch" for event in events) == 1
    assert (base / "draft-body").read_text().splitlines().count("Docs-unaffected: docs/reference/tasks.md: fixture waiver") == 1
    assert sum(event["event"] == "mint" and event["permissions"]["contents"] == "write" for event in events if "contents" in event.get("permissions", {})) == 1
    run = state["swamp_run_id"]
    provider_run = state.get("publish_waiver_handoff")
    start_key = f"operation:{operation}"
    if base.name == "rust":
        assert provider_run and provider_run != run
        assert "publish_read_provider" not in state and "publish_grant" not in state
        start_key += ":publish-waivers"
    else:
        assert provider_run is None
    assert state["swamp_start"] == {"key": start_key, "workflow": "operation-task-publish"}
    histories = [(path.stem, yaml.safe_load(path.read_text())) for path in (base / "repo").rglob("workflow-run-*.yaml")]

    def history_for(run_id, workflow):
        matches = [(name, item) for name, item in histories if item["workflowName"] == workflow]
        assert len(matches) == 1
        name, history = matches[0]
        assert name == f"workflow-run-{run_id}" and history["status"] == "succeeded"
        steps = {step["stepName"]: step for job in history["jobs"] for step in job["steps"]}
        assert all(steps[name]["status"] == "succeeded" for name in ("Discard the copy scratch", "Remove local scratch"))
        return history

    history_for(run, "operation-task-publish")
    if provider_run:
        history_for(provider_run, "operation-task-publish-read")
    assert request("tasks/1/publish", 202, payload)["id"] == operation
    (base / "result.json").write_text(json.dumps({
        "operation": operation, "owner": base.name,
        "observed": {"result": row["result"], "head_updated": True, "waiver_published_once": True, "grants_retired": True},
        "provider_run": provider_run, "stock_run": run, "stock_start_key": start_key, "signed_steps": signed,
        "native_assert": "Confirm publication", "native_cleanup": ["Discard the copy scratch", "Remove local scratch"],
        "keyed_replay": True, "seconds": round(time.monotonic() - started, 2),
    }))
    print("publish_live=passed")
    sys.exit(0)
if base.name == "rust":
    assert state["engine"]["owner"] == "rust" and "publish_grant" not in state
    assert signed == ["prepare-publication", "export-candidate", "stage-candidate", "import-candidate",
                      "write-push-grant", "push-candidate", "remove-publication"], steps
    assert forged_patches == 0
    run = state["publish_provider_run_id"]
else:
    assert not signed and forged_patches == 1
    run = state["swamp_run_id"]
history = yaml.safe_load(next((base / "repo").rglob(f"workflow-run-{run}.yaml")).read_text())
assert history["status"] == "succeeded"
by_name = {step["stepName"]: step for job in history["jobs"] for step in job["steps"]}
cleanup_steps = ("Discard the copy scratch", "Remove local scratch")
assert all(by_name[name]["status"] == "succeeded" for name in cleanup_steps)
guard = "Confirm the checked publication identity" if base.name == "rust" else "Confirm publication"
assert by_name[guard]["status"] == "succeeded"
receipts = {}
if base.name == "rust":
    bundle = json.loads(captured["export-candidate"])
    pushed = json.loads(captured["push-candidate"])
    assert bundle["heads"] == [{"ref": "refs/heads/task-1", "commit": fixture["head"]}]
    assert pushed["head"] == fixture["head"] and pushed["base_commit"] == fixture["start"]
    assert pushed["submitted"] is True
    receipts = {"bundle_sha256": bundle["sha256"], "objects_sha256": pushed["objects_sha256"]}
assert request("tasks/1/publish", 202, payload)["id"] == operation
(base / "result.json").write_text(json.dumps({
    "operation": operation, "owner": base.name,
    "observed": {"result": row["result"], "head_updated": True, "draft_reused": True, "grants_retired": True},
    "provider_run": run, "signed_steps": signed, "same_value_patch_count": forged_patches,
    "native_workflow": history["workflowName"], "native_jobs": {
        job["jobName"]: job["status"] for job in history["jobs"]
    }, "native_assert": guard, "native_cleanup": list(cleanup_steps),
    "receipts": receipts,
    "seconds": round(time.monotonic() - started, 2),
}))
print("publish_live=passed")

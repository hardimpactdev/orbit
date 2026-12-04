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


def index():
    name = "dependencies-v1-project-32-" + hashlib.sha256(b"refs/heads/main").hexdigest()
    result = subprocess.run(
        ["swamp", "data", "query", f'modelName == "orbit-gateway" && name == "{name}"',
         "--repo-dir", str(base / "repo"), "--select", "attributes", "--json"],
        check=True, capture_output=True, text=True, timeout=10,
    )
    def publications(value):
        if isinstance(value, dict):
            if {"publication_id", "batch_pr"} <= value.keys():
                yield value
            else:
                for child in value.values():
                    yield from publications(child)
        elif isinstance(value, list):
            for child in value:
                yield from publications(child)
    rows = list(publications(json.loads(result.stdout)))
    assert len(rows) == 1
    return rows[0]


def settle(operation, kind):
    for _ in range(120):
        result = request(f"operations/{operation}", 200)
        if result["status"] in ("failed", "cancelled", "succeeded"):
            break
        time.sleep(.5)
    assert result["status"] == "succeeded", (kind, result["status"], result.get("error"))
    with sqlite3.connect(base / "gateway.sqlite") as db:
        raw = db.execute("select state from operations where id=?", (operation,)).fetchone()[0]
        state = json.loads(raw)
    if owner == "rust":
        assert state["engine"]["owner"] == "rust"
        native = state["project_native_run_id"]
    else:
        assert "engine" not in state
        native = state["swamp_run_id"]
    UUID(native)
    return native, result["result"]


prior = index()
detect_started = time.monotonic()
detect = request("projects/32/maintenance/inspect", 202, {}, "proof-detect")["id"]
detect_run, detect_result = settle(detect, "project.detect")
detect_duration_ms = round((time.monotonic() - detect_started) * 1000)
observe_started = time.monotonic()
observe = int(subprocess.check_output(
    ["php", str(bundle / "scenario.php"), "observe", str(base)], timeout=15, text=True,
))
observe_run, observe_result = settle(observe, "project.observe")
observe_duration_ms = round((time.monotonic() - observe_started) * 1000)
current = index()
assert current["publication_id"] != prior["publication_id"]
assert current["batch_pr"]["checked_at"] > prior["batch_pr"]["checked_at"]
merge_started = time.monotonic()
merge = request("projects/32/pr-merge", 202, {"pull_request": 42, "head_sha": "b" * 40}, "proof-merge")["id"]
merge_run, merge_result = settle(merge, "project.pr_merge")
merge_duration_ms = round((time.monotonic() - merge_started) * 1000)
assert merge_result == {"pull_request_number": 42, "head_sha": "b" * 40, "merged": True, "merge_sha": "c" * 40}
with sqlite3.connect(base / "gateway.sqlite") as db:
    assert db.execute("select source_commit from project_inspections where project_id=32").fetchone()[0] == "b" * 40
    assert db.execute("select watched_pr_state, watched_pr_number from tasks where project_id=32").fetchall() == [("closed", 43)]
events = [json.loads(line)["event"] for line in (base / "forge.log").read_text().splitlines()]
for event, total in {"head_read": 1, "tree_read": 1, "watched_pr_read": 1, "write_issue": 1,
                     "expected_head_put": 1, "write_revoke": 1}.items():
    assert events.count(event) == total, (event, events.count(event))
print(json.dumps({
    "owner": owner,
    "duration_ms": {"detect": detect_duration_ms, "observe": observe_duration_ms, "pr_merge": merge_duration_ms},
    "native_runs": {"detect": detect_run, "observe": observe_run, "pr_merge": merge_run},
    "findings_refreshed": True,
    "public": {"detect": detect_result, "observe": observe_result, "pr_merge": merge_result},
}))

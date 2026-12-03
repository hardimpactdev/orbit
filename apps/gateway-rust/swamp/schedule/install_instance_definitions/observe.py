"""Independently check the settled public Operation and isolated host state."""
import hashlib
import json
from pathlib import Path
import re
import sqlite3
import subprocess
import sys

base, name, owner = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
run = base / "runs" / name
admitted = json.loads((run / "admitted.json").read_text())
response = json.loads((run / "result.json").read_text())["data"]
schedule = admitted["schedule"]
assert re.fullmatch(r"[a-f0-9-]{36}", schedule)
assert admitted["rust"] == (owner == "rust")
assert response["id"] == admitted["operation"]
assert response["kind"] == "schedule.install_instance_definitions"
assert response["status"] == "succeeded"
assert response["result"] == {"ready": True}
db = sqlite3.connect(run / "gateway.sqlite")
observed = db.execute(
    "SELECT status,desired_timer_state,source_definition_id,last_run_at,swamp_workflow_id "
    "FROM schedules WHERE id=?", [schedule]
).fetchone()
assert observed == ("active", "disabled", admitted["source_definition"], None, None)
assert db.execute("SELECT COUNT(*) FROM operations WHERE kind LIKE 'schedule.%'").fetchone()[0] == 1
state = json.loads(db.execute("SELECT state FROM operations WHERE id=?", [response["id"]]).fetchone()[0])
assert bool(state.get("swamp_run_id"))
assert (state.get("engine", {}).get("owner") == "rust") == (owner == "rust")

def target(*args):
    return subprocess.check_output([base / "fixture/fx", "target", name, "--", *args], text=True)

unit = "orbit-schedule-" + schedule
files = {}
for suffix in (".service", ".timer"):
    path = "/etc/systemd/system/" + unit + suffix
    content = target("cat", path)
    assert "printf fixture-run" not in content
    metadata = target("stat", "-c", "%u:%g:%a", path).strip()
    assert metadata == "0:0:644"
    files[suffix] = {
        "metadata": metadata,
        "normalized_sha256": hashlib.sha256(content.replace(schedule, "<schedule>").encode()).hexdigest(),
    }
timer = dict(line.split("=", 1) for line in target(
    "systemctl", "show", "-p", "LoadState", "-p", "ActiveState", "-p", "UnitFileState", unit + ".timer"
).splitlines())
assert timer == {"LoadState": "loaded", "ActiveState": "inactive", "UnitFileState": "disabled"}
for suffix in (".sh", ".complete"):
    path = "/etc/orbit/schedules/" + schedule + suffix
    target("test", "!", "-e", path)
    target("test", "!", "-L", path)
steps = db.execute(
    "SELECT action,status FROM operation_engine_steps WHERE operation_id=? ORDER BY id", [response["id"]]
).fetchall()
expected = ["file.ensure"] * 2 + ["systemd.manager.ensure", "systemd.unit.ensure"] + ["file.read"] * 4 + ["systemd.unit.read"]
assert steps == ([(action, "done") for action in expected] if owner == "rust" else [])
verdict = {
    "owner": owner,
    "parity": {"result": response["result"], "files": files, "timer": timer, "source_linked": True, "ran": False},
    "run_id": state["swamp_run_id"],
    "receipt_steps": len(steps),
}
(base / (owner + ".json")).write_text(json.dumps(verdict))

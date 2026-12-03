"""Verify the retained timer invoked the public path and ran exactly once."""
from datetime import datetime
import json
from pathlib import Path
import sqlite3
import subprocess
import sys

base, name, owner = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
run = base / "runs" / name
schedule = json.loads((run / "scenario.json").read_text())["schedule"]
operation = json.loads((run / "result.json").read_text())["data"]
replay = json.loads((run / "replay.json").read_text())["data"]
assert (run / "replay-status").read_text() == "202"
assert operation["id"] == replay["id"]
assert operation["kind"] == "schedule.run"
assert operation["status"] == "succeeded"
assert operation["result"] == {"ready": True}
db = sqlite3.connect(run / "gateway.sqlite")
row = db.execute(
    "SELECT state,idempotency_key,input,started_at,finished_at FROM operations WHERE id=?",
    [operation["id"]],
).fetchone()
state, replay_key, captured, started, finished = json.loads(row[0]), *row[1:]
assert bool(state.get("swamp_run_id"))
assert (state.get("engine", {}).get("owner") == "rust") == (owner == "rust")
assert db.execute("SELECT COUNT(*) FROM operations WHERE kind='schedule.run'").fetchone()[0] == 1
assert db.execute(
    "SELECT desired_timer_state,last_run_status FROM schedules WHERE id=?", [schedule]
).fetchone() == ("enabled", "success")

requests = [json.loads(line) for line in (run / "gateway-access.log").read_text().splitlines()]
fires = [entry for entry in requests if entry.get("request", {}).get("uri") == f"/api/v1/schedules/{schedule}/run"]
assert len(fires) == 1, len(fires)
assert fires[0]["status"] == 202
assert fires[0]["request"]["headers"]["Idempotency-Key"] == [replay_key]

def target(*args):
    return subprocess.check_output([base / "fixture/fx", "target", name, "--", *args], text=True)

marker = "/home/orbit/current/.schedule-run-proof"
assert target("cat", marker).splitlines() == ["private-fixture-sentinel"]
assert target("stat", "-c", "%U", marker).strip() == "orbit"
journal = target("journalctl", "--quiet", "--output=cat", "--no-pager", f"SYSLOG_IDENTIFIER=orbit-schedule-{schedule}")
assert journal.splitlines().count("schedule-run-journal") == 1, "expected one attributed journal marker"
assert "private-fixture-sentinel" not in captured + json.dumps(state) + (run / "delivery.log").read_text()
steps = db.execute(
    "SELECT action,status FROM operation_engine_steps WHERE operation_id=? ORDER BY id", [operation["id"]]
).fetchall()
expected = ["systemd.transient.exec.start", "systemd.transient.exec.read", "systemd.transient.exec.stop"]
assert steps == ([(action, "done") for action in expected] if owner == "rust" else []), steps
assert target("systemctl", "show", "-p", "Result", "--value", f"orbit-schedule-{schedule}.service").strip() == "success"
elapsed = round((datetime.fromisoformat(finished) - datetime.fromisoformat(started)).total_seconds() * 1000)
verdict = {
    "owner": owner,
    "parity": {"result": operation["result"], "http_status": 202, "same_replay": True,
               "retained_host_timer": True, "executions": 1, "account_verified": True,
               "desired": "enabled", "latest_run": "success", "private_input_absent": True},
    "run_id": state["swamp_run_id"], "receipt_steps": len(steps), "elapsed_ms": elapsed,
}
(base / (owner + ".json")).write_text(json.dumps(verdict))

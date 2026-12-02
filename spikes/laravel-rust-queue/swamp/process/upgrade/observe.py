"""Verify the upgraded executable, unchanged replay and verified rollback through ordinary ingress."""
import hashlib
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import time

base, name, owner = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
directory = base / "runs" / name
fx = str(base / "fixture/fx")
folder = "/opt/process-upgrade"
unit = "orbit-process-1-upgrade-worker.service"
rollback_folder = "/opt/process-upgrade-rollback"
rollback_unit = "orbit-process-2-rollback-worker.service"
interval = 0.25


def target(*args):
    return subprocess.check_output([fx, "target", name, "--", *args], text=True)


def live(version, folder=folder, unit=unit):
    shown = target("systemctl", "show", "-p", "ActiveState,SubState,Result,ExecMainStatus,NRestarts,InvocationID,MainPID", "--", unit)
    state = dict(line.split("=", 1) for line in shown.splitlines())
    assert state["ActiveState"] == "active" and int(state["MainPID"]) > 0, {
        key: state[key] for key in ("ActiveState", "SubState", "Result", "ExecMainStatus", "NRestarts")
    }
    executable = target("readlink", f'/proc/{state["MainPID"]}/exe').strip()
    assert executable == f"{folder}/releases/{version}/sleeper", ("live executable", executable)
    reported = target(f"{folder}/releases/{version}/sleeper", "--version").strip()
    assert reported == version, ("version", reported, version)
    link = target("readlink", f"{folder}/current").strip()
    assert link == f"releases/{version}", ("current", link)
    return state


def request(path, version=None, case=None):
    cmd = [fx, "in", name, "--", "curl", "--max-time", "10", "-sS", "--interface", "10.231.0.1",
           "-H", "Accept: application/json", "-w", "\n%{http_code}"]
    if version is not None:
        cmd += ["-H", "Content-Type: application/json", "-H", f"Idempotency-Key: {name}-{case}",
                "-d", json.dumps({"version": version})]
    raw, status = subprocess.check_output([*cmd, "http://10.231.0.1:18431/api/v1" + path], text=True).rsplit("\n", 1)
    return int(status), json.loads(raw)


def operation(case, version, expected, result, process_id=1):
    start = time.monotonic()
    status, envelope = request(f"/processes/{process_id}/upgrade", version, case)
    accepted = time.monotonic()
    assert status == 202, (case, status, envelope.get("error", {}).get("code"))
    op_id = envelope["data"]["id"]
    while time.monotonic() - accepted < 100:
        status, response = request(f"/operations/{op_id}")
        assert status == 200
        data = response["data"]
        if data["status"] in ("succeeded", "failed", "cancelled", "interrupted"):
            break
        time.sleep(interval)
    assert (data["kind"], data["status"], data["result"]) == ("process.upgrade", expected, result), (
        case, data["status"], data.get("error_code"))
    return {"operation": op_id, "admission_ms": round((accepted - start) * 1000),
            "terminal_ms": round((time.monotonic() - accepted) * 1000),
            "poll_interval_ms": int(interval * 1000), "parity": {"case": case, "result": data["result"]}}


def origin_paths():
    path = directory / "origin/requests"
    return path.read_text().splitlines() if path.exists() else []


def asset(version):
    requests = origin_paths()
    tag = f"v{version}"
    assert requests.count(f"/repos/example/sleeper/releases/tags/{tag}") == 1
    assert requests.count(f"/example/sleeper/releases/download/{tag}/sleeper-{version}.tar.gz") == 1
    path = directory / "origin" / f"sleeper-{version}.tar.gz"
    return hashlib.sha256(path.read_bytes()).hexdigest()


def artifact(process_id=1):
    with sqlite3.connect(directory / "gateway.sqlite") as db:
        return db.execute("select version,previous_version,sha256 from process_artifacts where process_id=?", (process_id,)).fetchone()


def owner_evidence(op_id, unchanged=False):
    with sqlite3.connect(directory / "gateway.sqlite") as db:
        state, fence = db.execute("select state,lock_key from operations where id=?", (op_id,)).fetchone()
        steps = db.execute("select name,action,status from operation_engine_steps where operation_id=? order by id",
                           (op_id,)).fetchall()
    assert fence is None
    state = json.loads(state or "{}")
    run = state.get("swamp_run_id")
    if unchanged:
        assert not run and not steps
        return {"local": True}
    assert (state.get("engine", {}).get("owner") == "rust") == (owner == "rust"), (owner, run)
    if owner == "php":
        assert run and not steps and not run.startswith("engine-")
        history = json.loads(subprocess.check_output(
            ["swamp", "workflow", "history", "get", run, "--repo-dir", str(directory / "swamp"), "--json"],
            text=True,
        ))
        return {"stock_run": run, "stock_steps": [step["name"] for job in history["jobs"] for step in job["steps"]
                                                  if step["status"] == "succeeded"]}
    wire = [json.loads(line) for line in (directory / "delivery.log").read_text().splitlines() if line.startswith("{")]
    signed = [item for item in wire if item["sid"] in (3, 4)
              and item["body"]["operation"].startswith(f"{op_id}:")]
    assert signed and all(item["signature_verified"] for item in signed)
    receipts = [item["body"]["line"] for item in wire if item["sid"] == 2 and
                item["body"]["line"].get("operation", "").startswith(f"{op_id}:")]
    assert receipts
    for receipt in receipts:
        assert any(order["body"]["operation"] == receipt["operation"] and
                   order["body"]["action"] == receipt["action"] and
                   order["body"]["target"] == receipt["target"] for order in signed)
    return {"engine_run": run, "signed_orders": len(signed), "receipts": len(receipts),
            "ordered_actions": [row[1] for row in steps]}


rows = []


def record(row, facts, unchanged=False):
    row["owner"] = owner
    row["worker"] = owner_evidence(row["operation"], unchanged)
    row["parity"].update(facts)
    rows.append(row)
    (base / f"{owner}.json").write_text(json.dumps(rows, separators=(",", ":")))


old = live("1.0")
upgrade_result = {"before": "1.0", "after": "1.1", "outcome": "upgraded", "pruned": ["0.8"]}
upgrade = operation("upgrade", "1.1", "succeeded", upgrade_result)
new = live("1.1")
assert old["InvocationID"] != new["InvocationID"]
digest = asset("1.1")
assert target("cat", f"{folder}/releases/1.1/.orbit-sha256").strip() == digest
assert target("stat", "-c", "%U:%G %a", f"{folder}/releases/1.1/sleeper").strip() == "orbit:orbit 755"
assert artifact() == ("1.1", "1.0", digest)
target("sh", "-ec", 'test -d "$1/1.0" && test ! -e "$1/0.8" && test ! -e "$1/.staging-1.1"', "_", f"{folder}/releases")
record(upgrade, {"version": "1.1", "sha256": digest, "retained": "1.0", "invocation_replaced": True})

before_shortcut = origin_paths()
unchanged_result = {"before": "1.1", "after": "1.1", "outcome": "unchanged", "pruned": []}
unchanged = operation("unchanged", "1.1", "succeeded", unchanged_result)
assert origin_paths() == before_shortcut
assert live("1.1")["InvocationID"] == new["InvocationID"]
record(unchanged, {"archive_fetches": 0, "invocation_preserved": True}, unchanged=True)

prior = live("1.0", rollback_folder, rollback_unit)
prior_artifact = artifact(2)
rollback_result = {"before": "1.0", "after": "1.0", "outcome": "rolled_back", "pruned": [],
                   "error_code": "process.upgrade_rolled_back"}
rollback = operation("rollback", "1.2", "failed", rollback_result, process_id=2)
restored = live("1.0", rollback_folder, rollback_unit)
assert restored["InvocationID"] != prior["InvocationID"]
assert artifact(2) == prior_artifact
asset("1.2")
target("sh", "-ec", 'test -d "$1/0.8" && test ! -e "$1/.staging-1.2"', "_", f"{rollback_folder}/releases")
record(rollback, {"version": "1.0", "invocation_replaced": True, "artifact_version": "1.0"})

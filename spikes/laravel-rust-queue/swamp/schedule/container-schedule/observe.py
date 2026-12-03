"""Drive Schedule routes and independently observe the real guest."""
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import time
import traceback
import uuid

base = Path(sys.argv[1])
instance = int(sys.argv[2])
db = sqlite3.connect(base / "gateway.sqlite")
origin = "https://power-gateway.test:18443/api/v1"


def guest(*args, input_text=None):
    return subprocess.run(
        ["incus", "--project", "orbit-instances", "exec", f"instance-{instance}", "--", *args],
        input=input_text, text=True, capture_output=True, timeout=15, check=True,
    ).stdout


def request(method, path, status, payload=None, error_code=None):
    command = [
        "curl", "--noproxy", "*", "--silent", "--show-error", "--max-time", "10",
        "--resolve", "power-gateway.test:18443:127.0.0.1",
        "--cacert", str(base / "ca/root.pem"), "--request", method,
        "--header", "Accept: application/json", "--header", "Idempotency-Key: " + uuid.uuid4().hex,
        "--write-out", "\n%{http_code}", origin + path,
    ]
    if payload is not None:
        command += ["--header", "Content-Type: application/json", "--data", json.dumps(payload)]
    response, code = subprocess.check_output(command, text=True, timeout=12).rsplit("\n", 1)
    body = json.loads(response)
    if int(code) != status:
        error = body.get("error", {})
        raise RuntimeError(f"{method} returned HTTP {code} ({error.get('code', 'unknown')})")
    if error_code is not None:
        assert body.get("error", {}).get("code") == error_code
    return body.get("data")


def apply(method, path, verb, payload=None):
    accepted = request(method, path, 202, payload)
    assert accepted["kind"] == f"schedule.{verb}"
    stop = time.monotonic() + 40
    while time.monotonic() < stop:
        operation = request("GET", f"/operations/{accepted['id']}", 200)
        if operation["status"] in ("failed", "cancelled", "interrupted"):
            raise RuntimeError(f"{verb} ended {operation['status']} ({operation.get('error_code')})")
        if operation["status"] == "succeeded":
            assert operation["result"] == {"ready": True}
            state = json.loads(db.execute("SELECT state FROM operations WHERE id=?", [operation["id"]]).fetchone()[0])
            assert state["engine"]["owner"] == "rust"
            steps = db.execute("SELECT action,status FROM operation_engine_steps WHERE operation_id=? ORDER BY id", [operation["id"]]).fetchall()
            assert steps[0] == ("incus.instance.read", "done") and all(row[1] == "done" for row in steps)
            return [row[0] for row in steps]
        time.sleep(.25)
    raise RuntimeError(f"{verb} did not settle")


def power(verb):
    accepted = request("POST", f"/instances/{instance}/{verb}", 202)
    assert accepted["kind"] == f"instance.{verb}"
    stop = time.monotonic() + 85
    while time.monotonic() < stop:
        operation = request("GET", f"/operations/{accepted['id']}", 200)
        if operation["status"] in ("failed", "cancelled", "interrupted"):
            failure = db.execute("SELECT name,error_code FROM operation_engine_steps WHERE operation_id=? AND status='failed'", [accepted["id"]]).fetchall()
            raise RuntimeError(f"{verb} ended {operation['status']} ({operation.get('error_code')}, {failure})")
        if operation["status"] == "succeeded":
            intent = json.loads(db.execute("SELECT input FROM operations WHERE id=?", [accepted["id"]]).fetchone()[0])
            assert intent["signed_power"] is True and intent["container_schedule_power"] is True
            rows = db.execute("SELECT name,status FROM operation_engine_steps WHERE operation_id=? AND status <> 'pending' ORDER BY id", [accepted["id"]]).fetchall()
            assert all(row[1] == "done" for row in rows)
            return [row[0] for row in rows]
        time.sleep(.25)
    raise RuntimeError(f"{verb} did not settle")


def power_state():
    return json.loads(subprocess.check_output(
        ["incus", "query", f"/1.0/instances/instance-{instance}/state?project=orbit-instances"],
        text=True, timeout=10,
    ))["status"]


def journal_count(prefix):
    return guest("journalctl", "--quiet", "--output=cat", f"SYSLOG_IDENTIFIER={prefix}").splitlines().count("schedule-proof")


def main():
    guest("install", "-d", "-m", "0770", "-o", "www-data", "-g", "www-data", "/srv/workspace")
    guest("install", "-d", "/etc/orbit")
    guest("/bin/sh", "-ec", "cat > /srv/workspace/.env", input_text="SCHEDULE_PROOF=workspace-env\n")
    guest("/bin/sh", "-ec", "cat > /srv/workspace/work; chmod 755 /srv/workspace/work",
          input_text='#!/bin/sh\ntest "$(id -un)" = www-data && test "$SCHEDULE_PROOF" = workspace-env && echo schedule-proof\n')
    observed = {"create": apply("POST", "/schedules", "create", {
        "target_type": "instance", "target_id": instance, "name": "container-schedule-proof",
        "calendar": "*-*-* *:*:00", "command": "/srv/workspace/work", "timeout_seconds": 300, "start": False,
    })}
    row = db.execute("SELECT id,trigger,swamp_workflow_id FROM schedules WHERE target_id=?", [instance]).fetchone()
    schedule, trigger, workflow = row
    assert (trigger, workflow) == ("container", None)
    prefix = f"orbit-schedule-{schedule}"
    path = f"/schedules/{schedule}"
    timer = guest("cat", f"/etc/systemd/system/{prefix}.timer")
    service = guest("cat", f"/etc/systemd/system/{prefix}.service")
    for line in ("Persistent=false", "DeferReactivation=true"):
        assert line in timer.splitlines()
    for line in ("User=www-data", "Group=www-data", "EnvironmentFile=-/srv/workspace/.env", "TimeoutStartSec=300"):
        assert line in service.splitlines()
    observed["enable"] = apply("POST", path + "/activate", "enable")
    assert guest("systemctl", "is-active", prefix + ".timer").strip() == "active"
    handover = subprocess.run(
        ["php", "-r", """
        require 'vendor/autoload.php';
        $app = require 'bootstrap/app.php';
        $app->make(Illuminate\\Contracts\\Console\\Kernel::class)->bootstrap();
        $instance = App\\Models\\Instance::query()->findOrFail((int) $argv[1]);
        $plan = app(App\\Domain\\Instances\\Deployment\\ProductionContainerUnits::class)->forInstance($instance);
        exit(in_array($argv[2], $plan['timers'], true) ? 0 : 1);
        """, str(instance), prefix + ".timer"],
        cwd=base / "stock/apps/gateway", env={**os.environ, "APP_ENV": "testing", "DB_CONNECTION": "sqlite",
            "DB_DATABASE": str(base / "gateway.sqlite"), "ORBIT_HOME": str(base / "home")},
        capture_output=True, timeout=10,
    )
    if handover.returncode:
        raise RuntimeError("release handover did not discover the enabled timer")
    observed["disable"] = apply("POST", path + "/disable", "disable")
    assert guest("systemctl", "show", prefix + ".timer", "--property=ActiveState", "--value").strip() == "inactive"
    observed["run"] = apply("POST", path + "/run", "run")
    for _ in range(25):
        if "schedule-proof" in guest("journalctl", "--quiet", "--output=cat", f"SYSLOG_IDENTIFIER={prefix}").splitlines():
            break
        time.sleep(.25)
    else:
        raise RuntimeError("expected attributed service output")
    apply("POST", "/schedules", "create", {
        "target_type": "instance", "target_id": instance, "name": "disabled-fixture",
        "calendar": "*-*-* *:*:00", "command": "/srv/workspace/work", "timeout_seconds": 300, "start": False,
    })
    disabled_uuid = db.execute("SELECT id FROM schedules WHERE name='disabled-fixture'").fetchone()[0]
    # Enter the freeze with ample time before the next per-minute slot.
    if time.time() % 60 > 35:
        time.sleep(61 - time.time() % 60)
    apply("POST", path + "/activate", "enable")
    assert guest("systemctl", "is-active", prefix + ".timer").strip() == "active"
    before = journal_count(prefix)
    sleep_steps = power("sleep")
    assert sleep_steps[-1] == "power-transition"
    if power_state() != "Frozen":
        raise RuntimeError(f"expected a frozen guest, observed {power_state()}")
    request("POST", path + "/run", 409, error_code="schedule.target_inactive")
    assert power_state() == "Frozen"
    time.sleep(63 - time.time() % 60)
    wake_steps = power("wake")
    assert wake_steps[0] == "power-transition" and len(wake_steps) == 2
    assert power_state() == "Running"
    assert guest("systemctl", "is-active", prefix + ".timer").strip() == "active"
    assert guest("systemctl", "show", f"orbit-schedule-{disabled_uuid}.timer", "--property=ActiveState", "--value").strip() == "inactive"
    time.sleep(3)
    assert journal_count(prefix) == before
    # Remove the enabled unit on a second disposable freeze to force a real Node rejection.
    power("sleep")
    assert power_state() == "Frozen"
    subprocess.run(["incus", "--project", "orbit-instances", "file", "delete",
                    f"instance-{instance}/etc/systemd/system/{prefix}.timer"],
                   capture_output=True, timeout=15, check=True)
    failed = request("POST", f"/instances/{instance}/wake", 202)
    deadline = time.monotonic() + 85
    while time.monotonic() < deadline:
        outcome = request("GET", f"/operations/{failed['id']}", 200)
        if outcome["status"] in ("failed", "cancelled", "interrupted", "succeeded"):
            break
        time.sleep(.25)
    assert outcome["status"] == "failed" and outcome["error_code"] == "schedule.activation_failed"
    assert db.execute("SELECT lock_key FROM operations WHERE id=?", [failed["id"]]).fetchone() == (None,)
    assert db.execute("""
        SELECT name, status FROM operation_engine_steps WHERE operation_id=? ORDER BY id
    """, [failed["id"]]).fetchall() == [("power-transition", "done"), ("timer-1" if disabled_uuid < schedule else "timer-0", "failed")]
    assert power_state() == "Running"
    apply("DELETE", f"/schedules/{disabled_uuid}", "destroy")
    observed["destroy"] = apply("DELETE", path, "destroy")
    assert db.execute("SELECT COUNT(*) FROM schedules WHERE id=?", [schedule]).fetchone() == (0,)
    guest("/bin/sh", "-ec", 'test -z "$(find /etc/systemd/system -name "$1*")"; test ! -f "/etc/orbit/schedules/$2.sh"', "_", prefix, schedule)
    (base / "container-schedule-evidence.json").write_text(json.dumps({
        "signed_controls": observed, "sleep_steps": sleep_steps, "wake_steps": wake_steps,
        "activation_failure": {"error_code": outcome["error_code"], "lock_released": True},
        "no_catchup": True, "frozen_run_refused": True, "disabled_stayed_inactive": True, "workspace_environment": True, "service_account": "www-data",
        "persistent": False, "defer_reactivation": True, "handover_timer_discovered": True, "units_removed": True,
    }))
    print("container_controls_verified")


try:
    main()
except (AssertionError, subprocess.SubprocessError, RuntimeError) as error:
    line = traceback.extract_tb(error.__traceback__)[-1].lineno
    print("Observer", type(error).__name__, "at line", line, str(error) if isinstance(error, RuntimeError) else "", file=sys.stderr)
    raise SystemExit(1)

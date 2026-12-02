"""Drive Schedule routes and independently observe the real guest."""
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import time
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


def request(method, path, status, payload=None):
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
    observed["destroy"] = apply("DELETE", path, "destroy")
    assert db.execute("SELECT COUNT(*) FROM schedules WHERE id=?", [schedule]).fetchone() == (0,)
    guest("/bin/sh", "-ec", 'test -z "$(find /etc/systemd/system -name "$1*")"; test ! -f "/etc/orbit/schedules/$2.sh"', "_", prefix, schedule)
    (base / "container-schedule-evidence.json").write_text(json.dumps({
        "signed_controls": observed, "workspace_environment": True, "service_account": "www-data",
        "persistent": False, "defer_reactivation": True, "handover_timer_discovered": True, "units_removed": True,
    }))
    print("container_controls_verified")


try:
    main()
except (AssertionError, subprocess.SubprocessError, RuntimeError) as error:
    print("Observer", type(error).__name__, str(error) if isinstance(error, RuntimeError) else "", file=sys.stderr)
    raise SystemExit(1)

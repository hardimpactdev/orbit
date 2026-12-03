"""Read the actual Valkey payload or Horizon completion. Never emit queue credentials."""
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import time

directory, phase = Path(sys.argv[1]), sys.argv[2]
connection = sqlite3.connect(directory / "gateway.sqlite")
state = json.loads((directory / "observations.json").read_text())
client = ["valkey-cli", "--no-auth-warning", "--raw", "-h", "127.0.0.1", "-p", "16379", "--user", "gateway-queue", "-n", "1"]
environment = dict(os.environ, VALKEYCLI_AUTH=(directory / "keys/queue").read_text().strip())


def redis(*args):
    return subprocess.check_output(client + list(args), env=environment, text=True).rstrip("\n")


def job(payload):
    item = json.loads(payload)
    name = "App\\Jobs\\Operations\\StartAdmittedSwampRun"
    assert item["displayName"] == item["data"]["commandName"] == name
    operation = int(re.search(r's:11:"operationId";i:(\d+);', item["data"]["command"])[1])
    return {"job_id": item["id"], "name": name, "operation": operation}


# Only the proof observer uses the private admin password for telemetry. Admission,
# Horizon, and payload reads use the documented restricted gateway-queue account.
def admin(*args):
    cmd = ["valkey-cli", "--no-auth-warning", "--raw", "-p", "16379", "-n", "1", *args]
    env = dict(os.environ, VALKEYCLI_AUTH=(directory / "keys/queue-admin").read_text().strip())
    return subprocess.check_output(cmd, env=env, text=True).rstrip("\n")


assert redis("ping") == "PONG"
assert "NOPERM" in redis("get", "unrelated:proof")
assert "NOPERM" in redis("config", "get", "appendonly")
assert admin("config", "get", "appendonly").splitlines()[-1] == "yes"
assert admin("config", "get", "maxmemory-policy").splitlines()[-1] == "noeviction"
version = re.search(r"^valkey_version:(\S+)", admin("info", "server"), re.M)[1]
driver, host, port = connection.execute(
    "select driver,host,port from database_connections where slug='supervisor-local'"
).fetchone()
assert (driver, host, port) == ("redis", "127.0.0.1", 16379)
assert connection.execute("select count(*) from jobs").fetchone()[0] == 0
print(f"valkey={version} user=gateway-queue db=1 appendonly=yes maxmemory-policy=noeviction sqlite_jobs=0")
queue = "orbit-gateway:queues:operation-starts"
pending = directory / "pending.json"
if phase in ("before", "after"):
    assert redis("llen", queue) == "1"
    item = job(redis("lindex", queue, "0"))
    assert item["operation"] == state["process"]
    assert connection.execute("select status from operations where id=?", (item["operation"],)).fetchone()[0] == "queued"
    if phase == "before":
        pending.write_text(json.dumps(item))
    else:
        assert json.loads(pending.read_text()) == item
    print(json.dumps({"valkey_restart": phase, "pending_job": item, "queue": "operation-starts"}))
elif phase in ("process", "remove"):
    expected = [state["process"]] if phase == "process" else [state["process"], state["remove"]]
    deadline = time.monotonic() + 10
    while True:
        ids = redis("zrange", "orbit-gateway-horizon:completed_jobs", "0", "-1").splitlines()
        if len(ids) == len(expected):
            break
        if time.monotonic() >= deadline:
            raise TimeoutError(ids)
        time.sleep(.15)
    jobs = []
    for identifier in ids:
        key = "orbit-gateway-horizon:" + identifier
        assert redis("hmget", key, "status", "connection", "queue").splitlines() == ["completed", "gateway", "operation-starts"]
        jobs.append(job(redis("hget", key, "payload")))
    assert sorted(j["operation"] for j in jobs) == sorted(expected)
    assert json.loads(pending.read_text()) in jobs
    assert redis("llen", queue) == "0"
    print(json.dumps({"completed_jobs": jobs, "queue": "operation-starts", "pending": 0}))
else:
    raise ValueError(phase)

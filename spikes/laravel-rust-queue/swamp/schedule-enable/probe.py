"""Read the public Schedule and make the case's one ordinary activation request."""
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import time
import urllib.request

d, action = Path(sys.argv[1]), sys.argv[2]
peer = "10.231.0.1"
public = f"https://{peer}:18443/api/v1"
open_status = {"queued", "running", "waiting"}


def save(name, value):
    (d / f"{name}.json").write_text(json.dumps(value, indent=2) + "\n")


def request(path, *, post=False, timeout=5):
    cmd = ["curl", "-sS", "--noproxy", "*", "--interface", peer, "--max-time", str(timeout),
           "--cacert", str(d / "routing/cert"), "-H", "Accept: application/json", "-w", "\n%{http_code}"]
    if post:
        cmd += ["-H", "Content-Type: application/json", "-H", f"Idempotency-Key: {d.name}", "--data", "{}"]
    raw, status = subprocess.check_output([*cmd, public + path], text=True).rsplit("\n", 1)
    return int(status), json.loads(raw)


if action == "topology":
    with urllib.request.urlopen("http://127.0.0.1:18222/connz?subs=detail", timeout=5) as response:
        connections = json.load(response)["connections"]
    subjects = {"orbit.gw.engine", "orbit.gw.receipts", "$SYS.REQ.USER.AUTH"}
    eligible = [c for c in connections if subjects <= {s["subject"] for s in c.get("subscriptions_list_detail", [])}]
    node = [c for c in connections if c["ip"] == "10.231.0.2"]
    assert len(eligible) == 1 and len(node) == 1, (len(eligible), len(node))
    topology = {"php_consumer_count": len(eligible), "executor_connection_count": len(node), "executor_ip": node[0]["ip"]}
    save("topology", topology)
    print(json.dumps(topology))
    sys.exit()

fixture = json.loads((d / "fixture.json").read_text())
schedule_path = f'/schedules/{fixture["schedule"]}'


def schedule(expected):
    http, envelope = request(schedule_path)
    row = envelope.get("data") or {}
    assert http == 200 and row["id"] == fixture["schedule"] and row["target_type"] == "instance", envelope
    assert row["status"] == "active" and row["desired_timer_state"] == expected and row["last_run_at"] is None, row
    assert row["calendar"] == fixture["calendar"], row
    save("public-" + expected, {"http": http, "data": row})
    print(json.dumps({"public_desired": expected, "schedule": row["id"]}), flush=True)


if action == "before":
    schedule("disabled")
    with sqlite3.connect(d / "gateway.sqlite") as db:
        assert db.execute("select count(*) from operations").fetchone()[0] == 0
    assert fixture["first_fire_epoch"] - time.time() > 86400
elif action == "act":
    began = time.monotonic_ns()
    status, envelope = request(schedule_path + "/activate", post=True, timeout=20)
    accepted_ns = time.monotonic_ns()
    accepted = {"http": status, "at_ms": time.time_ns() // 1_000_000,
                "admission_ms": (accepted_ns - began) // 1_000_000, "envelope": envelope}
    save("accepted", accepted)
    print(json.dumps({"http": status, "accepted": envelope}), flush=True)
    data = envelope.get("data") or {}
    assert status == 202 and data["kind"] == "schedule.enable" and type(data["id"]) is int, envelope
    assert data["target_type"] == "instance_schedules" and data["target_id"] == 1 and data["input"]["node_id"] == 2, data
    assert data["input"]["id"] == fixture["schedule"], data
    polls = []
    for offset_s in range(2, 181, 2):
        time.sleep(max(0, accepted_ns + offset_s * 1_000_000_000 - time.monotonic_ns()) / 1e9)
        code, result = request(f'/operations/{data["id"]}')
        row = {"http": code, "elapsed_ms": (time.monotonic_ns() - accepted_ns) // 1_000_000, "envelope": result}
        polls.append(row)
        save("polls", polls)
        assert code == 200 and result["data"]["id"] == data["id"], row
        if result["data"]["status"] not in open_status:
            print(json.dumps({"first_terminal": row, "poll_interval_ms": 2000}), flush=True)
            assert result["data"]["status"] == "succeeded" and result["data"]["result"] == {"ready": True}, row
            break
    else:
        sys.exit("case: public Schedule Enable polling expired")
    schedule("enabled")
else:
    raise ValueError(action)

"""Public HTTP observations for the native Restart case."""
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


def monitor(route):
    with urllib.request.urlopen(f"http://127.0.0.1:18222/{route}", timeout=3) as response:
        return json.load(response)


if action == "topology":
    connections = monitor("connz?subs=detail")["connections"]
    subjects = {"orbit.gw.engine", "orbit.gw.receipts", "$SYS.REQ.USER.AUTH"}
    eligible = [c for c in connections if subjects <= {s["subject"] for s in c.get("subscriptions_list_detail", [])}]
    assert len(eligible) == 1, "expected sole PHP durable subscriber and auth callout"
    node = [c for c in connections if c["ip"] == "10.231.0.2"]
    assert len(node) == 1, "expected one authenticated executor connection"
    topology = {"php_consumer_count": len(eligible), "executor_connection_count": len(node),
                "executor_ip": node[0]["ip"], "executor_name": node[0].get("name")}
    save("topology", topology)
    print(json.dumps(topology))
elif action == "before":
    with sqlite3.connect(d / "gateway.sqlite") as db:
        setup = db.execute("""SELECT p.name,p.runtime,p.desired_state,p.status,n.name,n.platform,n.status,r.status
                              FROM processes p JOIN nodes n ON p.owner_id=n.id JOIN node_roles r ON r.node_id=n.id
                              WHERE p.id=1 AND p.owner_type='App\\Models\\Node' AND p.owner_id=2 AND r.role='app-dev'""").fetchone()
        operations = db.execute("SELECT COUNT(*) FROM operations WHERE target_type='process' AND target_id=1").fetchone()[0]
        endpoints = db.execute("SELECT COUNT(*) FROM instance_node_service_targets WHERE process_id=1").fetchone()[0]
        routes = db.execute("SELECT COUNT(*) FROM route_custom_proxies WHERE process_id=1").fetchone()[0]
    assert setup == ("chart-worker", "systemd", "running", "active", "app-dev", "linux", "active", "active"), setup
    assert (operations, endpoints, routes) == (0, 0, 0), (operations, endpoints, routes)
    facts = {"process_id": 1, "node_id": 2, "process": setup, "competing_operations": operations, "attached_endpoints": endpoints, "attached_routes": routes}
    save("setup", facts)
    print(json.dumps(facts))
elif action == "act":
    status, envelope = request("/processes/1/restart", post=True, timeout=20)
    accepted_ns = time.monotonic_ns()
    accepted_epoch_ms = time.time_ns() // 1_000_000
    save("accepted", {"http": status, "at_ms": accepted_epoch_ms, "envelope": envelope})
    print(json.dumps({"http": status, "accepted": envelope}), flush=True)
    data = envelope.get("data") or {}
    if status != 202 or data.get("kind") != "process.restart" or not isinstance(data.get("id"), int):
        sys.exit("case: public Restart admission differs")
    rows = []
    deadline_ns = accepted_ns + 180_000_000_000
    due_ns = accepted_ns + 2_000_000_000
    terminal = False
    while due_ns <= deadline_ns:
        time.sleep(max(0, due_ns - time.monotonic_ns()) / 1e9)
        remaining = (deadline_ns - time.monotonic_ns()) / 1e9
        if remaining <= 0:
            break
        code, result = request(f"/operations/{data['id']}", timeout=min(remaining, 5))
        now_ns = time.monotonic_ns()
        op = result.get("data") or {}
        row = {"http": code, "elapsed_ms": (now_ns - accepted_ns) // 1_000_000,
               "at_ms": time.time_ns() // 1_000_000, "envelope": result}
        rows.append(row)
        save("polls", rows)
        if code != 200 or op.get("id") != data["id"] or op.get("status") not in open_status:
            print(json.dumps({"poll_interval_ms": 2000, "limit_ms": 180000, "first_terminal": row}), flush=True)
            terminal = True
            break
        due_ns += 2_000_000_000
    if not terminal:
        sys.exit("case: public Restart polling expired")

    code, processes = request("/processes?target_type=node&target_id=2")
    selected = [p for p in (processes.get("data") or []) if p.get("id") == 1]
    save("process-list", {"http": code, "selected": selected})
    print(json.dumps({"list_http": code, "process": selected}), flush=True)

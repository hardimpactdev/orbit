"""Public polling and independent Node observations for the native Sleep proof."""
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import time

directory, owner, text_id, step = sys.argv[1:]
run = Path(directory)
instance = int(text_id)
marker = Path(f"/data/caddy/orbit/hibernation/app-instance-{instance}.asleep")
phase = f"/api/v1/runtime-activations/app-instance/{instance}"
poll_interval = 2
poll_limit = 90

def read(*cmd):
    return subprocess.check_output(cmd, text=True, timeout=8)

def save(name, value):
    (run / (name + ".json")).write_text(json.dumps(value, indent=2) + "\n")

def load(name):
    return json.loads((run / (name + ".json")).read_text())

def lines(name):
    return [json.loads(line) for line in (run / name).read_text().splitlines() if line.strip()]

def public(method, target, request_id):
    response = read("curl", "--noproxy", "*", "--silent", "--show-error", "--max-time", "5",
        "--connect-timeout", "2", "--interface", "127.0.0.2",
        "--resolve", "sleep-gateway.test:18443:127.0.0.2", "--cacert", str(run / "ca/root.pem"),
        "--request", method, "--header", "Accept: application/json", "--header", "X-Request-Id: " + request_id,
        "--write-out", "\n%{http_code}", "https://sleep-gateway.test:18443" + target)
    body, status = response.rsplit("\n", 1)
    return int(status), json.loads(body)

def caddy_matcher():
    config = json.loads(read("curl", "--noproxy", "*", "--fail", "--silent", "http://127.0.0.1:2019/config/"))
    def objects(value):
        if isinstance(value, dict):
            yield value
            for child in value.values():
                yield from objects(child)
        elif isinstance(value, list):
            for child in value:
                yield from objects(child)
    return any(
        any(item.get("file", {}).get("root") == str(marker.parent)
            and item.get("file", {}).get("try_files") == ["/" + marker.name] for item in route.get("match", []))
        and any(handler.get("handler") == "reverse_proxy" and handler.get("rewrite") == {"method": "GET", "uri": phase}
            for handler in route.get("handle", []))
        for route in objects(config)
    )

def observe():
    state = json.loads(read("incus", "query", f"/1.0/instances/instance-{instance}/state?project=orbit-instances"))
    pid = state["pid"]
    assert pid > 0, state
    pid_dir = Path("/proc") / str(pid)
    start = (pid_dir / "stat").read_text().split(") ", 1)[1].split()[19]
    cgroup = Path("/sys/fs/cgroup") / (pid_dir / "cgroup").read_text().strip().split("::", 1)[1].lstrip("/")
    # The Incus payload can be nested below the container's cgroup root.
    if not cgroup.name.startswith("lxc.payload."):
        cgroup = next(parent for parent in cgroup.parents if parent.name.startswith("lxc.payload."))
    memory = dict(line.split() for line in (cgroup / "memory.stat").read_text().splitlines())
    return {
        "incus": state["status"].lower(), "init_pid": pid, "init_started": start,
        "marker": marker.is_file(), "loaded_matcher": caddy_matcher(),
        "frozen": (cgroup / "cgroup.freeze").read_text().strip() == "1",
        "residual_anon_bytes": int(memory["anon"]), "residual_file_bytes": int(memory["file"]),
        "swap_bytes": int((cgroup / "memory.swap.current").read_text()),
    }

if step in {"before", "after"}:
    measured = observe()
    save(step, measured)
    print(json.dumps(measured))
elif step == "act":
    admission_request = "2eb242f3-cd14-4a56-bd0e-8dbffdc65246"
    poll_request = "2512d655-233a-4909-a666-ec6fca80b6e4"
    started = time.monotonic_ns()
    status, accepted = public("POST", f"/api/v1/instances/{instance}/sleep", admission_request)
    save("accepted", {"http": status, "accepted": accepted})
    print(json.dumps({"http": status, "accepted": accepted}), flush=True)
    assert status == 202, accepted
    assert accepted["data"]["kind"] == "instance.sleep", accepted
    operation = accepted["data"]["id"]
    polls = []
    deadline = started / 1e9 + poll_limit
    while time.monotonic() < deadline:
        time.sleep(min(poll_interval, max(0, deadline - time.monotonic())))
        status, response = public("GET", f"/api/v1/operations/{operation}", poll_request)
        elapsed = (time.monotonic_ns() - started) // 1_000_000
        polls.append({"http": status, "ms": elapsed, "response": response})
        save("polls", polls)
        if status == 200 and response["data"]["status"] in {"succeeded", "failed", "cancelled", "interrupted"}:
            print(json.dumps({"poll_interval_ms": poll_interval * 1000, "limit_ms": poll_limit * 1000, "first_terminal": polls[-1]}))
            break
    else:
        raise RuntimeError("The public Operation did not end within the poll budget.")
elif step == "correlate":
    accepted = load("accepted")["accepted"]["data"]
    terminal = load("polls")[-1]["response"]["data"]
    before, after = load("before"), load("after")
    db = sqlite3.connect(run / "gateway.sqlite")
    operation, version, node, parent, state, result, lock = db.execute(
        "select id, operation_version, node_id, parent_operation_id, state, result, lock_key from operations where kind='instance.sleep'"
    ).fetchone()
    state, result = json.loads(state), json.loads(result)
    assert terminal["id"] == accepted["id"] == operation and version == 1 and node == 2 and parent is None and lock is None
    assert terminal["status"] == "succeeded" and terminal["result"] == result
    assert result["power_state"] == "stopped" and result["sleep"] == "frozen" and result["t3_turn"] == "not_checked", result
    assert db.execute("select power_state from instance_runtimes where instance_id=?", (instance,)).fetchone() == ("stopped",)
    assert before["incus"] == "running" and not before["marker"] and not before["frozen"] and before["loaded_matcher"]
    assert after["incus"] == "frozen" and after["marker"] and after["frozen"] and after["loaded_matcher"]
    assert (after["init_pid"], after["init_started"]) == (before["init_pid"], before["init_started"])
    assert after["residual_anon_bytes"] <= 32 * 1024 * 1024
    if owner == "rust":
        events = lines("wiretap.log")
        orders = [event for event in events if "order" in event]
        receipts = [event["receipt"] for event in events if "receipt" in event]
        assert len(orders) == len(receipts) == 1, events
        assert orders[0]["signature_verified"] and orders[0]["message_id"] == receipts[0]["message_id"]
        assert sum("start" in event for event in events) == 1
        order, line = orders[0]["order"], receipts[0]["line"]
        assert state["engine"]["owner"] == "rust" and state["engine"]["sleep_nonce"] == order["nonce"]
        assert db.execute("select name, sends, status from operation_engine_steps where operation_id=?", (operation,)).fetchone() == ("sleep", 1, "done")
        identity = f"{operation}:sleep"
    else:
        orders = lines("stock-orders.jsonl")
        receipts = [line for line in lines("stock-results.jsonl") if line["status"] != "accepted"]
        assert len(orders) == len(receipts) == 1
        order, line = orders[0], receipts[0]
        assert state["wake_executor"] is True and "engine" not in state
        identity = str(operation)
    assert order["action"] == line["action"] == "sleep" and order["target"] == line["target"] == str(instance)
    assert order["operation"] == line["operation"] == identity and order["node"] == str(node) and order["power_check"] == "route"
    records = lines("orbit-data/executor/journal")
    journal = [record for record in records if record["operation"] == identity and record["record"] == "done"]
    assert len(journal) == 1 and journal[0]["nonce"] == order["nonce"]
    assert line["status"] == "done" and line["receipt"] == result["executor"]["receipt"] == journal[0]["outcome"]["receipt"]
    assert line["receipt"]["plan"] == result["prepared_restore"]["status"]
    assert line["receipt"]["residual_anon_bytes"] <= 32 * 1024 * 1024
    visits = run / "guest-visits.jsonl"
    assert not visits.exists() or not visits.read_text().strip()
    summary = {"owner": owner, "operation": operation, "node": node, "version": version, "no_parent": parent is None,
               "order": order, "receipt": line, "signed_orders": 1, "terminal_receipts": 1,
               "terminal_ms": load("polls")[-1]["ms"], "before": before, "after": after,
               "same_init": True, "residual_within_bound": True, "fence_released": True}
    save("correlation", summary)
    print(json.dumps(summary))

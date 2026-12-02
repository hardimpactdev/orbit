"""Check the ordinary public projection against the private database and Node."""
import json
import re
import sqlite3
import subprocess
import sys
import time
import uuid
from pathlib import Path

directory, instance_arg, case, step = sys.argv[1:]
base = Path(directory)
instance = int(instance_arg)
owner = (base / "owner").read_text().strip()
marker = Path(f"/data/caddy/orbit/hibernation/app-instance-{instance}.asleep")
terminal = {"succeeded", "failed", "cancelled", "interrupted"}


def report_error(kind, error, trace):
    while trace.tb_next is not None and trace.tb_next.tb_frame.f_code.co_filename == __file__:
        trace = trace.tb_next
    reason = f": {error}" if kind is RuntimeError else ""
    print(f"Observer {kind.__name__} at line {trace.tb_lineno}{reason}", file=sys.stderr)


sys.excepthook = report_error


def read(*cmd):
    return subprocess.check_output(cmd, text=True, timeout=12)


def require(condition, label):
    if not condition:
        raise RuntimeError(label)


def error_code(value):
    return value if isinstance(value, str) and re.fullmatch(r"[a-z_]+\.[a-z_]+", value) else "unavailable"


def save(name, value):
    (base / (name + ".json")).write_text(json.dumps(value) + "\n")


def load(name):
    return json.loads((base / (name + ".json")).read_text())


def curl(host, port, *args):
    return read("curl", "--noproxy", "*", "--silent", "--show-error", "--max-time", "10",
                "--resolve", f"{host}:{port}:127.0.0.1", "--cacert", str(base / "ca/root.pem"), *args)


def public(method, path, key):
    raw = curl("power-gateway.test", 18443, "--request", method,
               "--header", "Accept: application/json", "--header", "Idempotency-Key: " + key,
               "--header", "X-Request-Id: " + key, "--write-out", "\n%{http_code}",
               "https://power-gateway.test:18443" + path)
    body, status = raw.rsplit("\n", 1)
    return int(status), json.loads(body)


def descendants(value):
    if isinstance(value, dict):
        yield value
        for child in value.values():
            yield from descendants(child)
    elif isinstance(value, list):
        for child in value:
            yield from descendants(child)


def node_state():
    state = json.loads(read("incus", "query",
                            f"/1.0/instances/instance-{instance}/state?project=orbit-instances"))
    pid = state["pid"]
    require(pid > 0, "guest init missing")
    started = (Path("/proc") / str(pid) / "stat").read_text().split(") ", 1)[1].split()[19]
    config = json.loads(read("curl", "--noproxy", "*", "-fsS", "http://127.0.0.1:2019/config/"))
    matcher = any(
        any(item.get("file", {}).get("root") == str(marker.parent)
            and item.get("file", {}).get("try_files") == ["/" + marker.name] for item in route.get("match", []))
        and any(handler.get("handler") == "reverse_proxy" and handler.get("rewrite") ==
                {"method": "GET", "uri": f"/api/v1/runtime-activations/app-instance/{instance}"}
                for handler in route.get("handle", []))
        for route in descendants(config)
    )
    return {"incus": state["status"].lower(), "init": [pid, started],
            "marker": marker.is_file(), "matcher": matcher}


def request(action):
    start = time.monotonic()
    key = str(uuid.uuid4())
    status, body = public("POST", f"/api/v1/instances/{instance}/{action}", key)
    save(action + "-admission", {"status": status, "body": body})
    require(status == 202, f"public admission HTTP {status} {error_code(body.get('error', {}).get('code'))}")
    accepted = body["data"]
    require(accepted["kind"] == "instance." + action and accepted["target_id"] == instance, "admitted scope")
    op = accepted["id"]
    while time.monotonic() - start < 100:
        status, body = public("GET", f"/api/v1/operations/{op}", str(uuid.uuid4()))
        save(action + "-poll", {"status": status, "body": body})
        require(status == 200, f"public poll HTTP {status} {error_code(body.get('error', {}).get('code'))}")
        current = body["data"]
        require((current["id"], current["kind"], current["target_id"]) ==
                (op, accepted["kind"], instance), "polled scope")
        if current["status"] in terminal:
            require(current["status"] == "succeeded", f"public terminal {current['status']} {error_code(current.get('error_code'))}")
            save(action + "-terminal", {"operation": current, "elapsed_ms": round(1000 * (time.monotonic() - start))})
            return
        time.sleep(2)
    raise RuntimeError("public poll timeout")


def json_lines(path):
    return [json.loads(line) for line in path.read_text().splitlines() if line.strip()]


def projection(action):
    snapshot = load(action + "-terminal")
    op = snapshot["operation"]
    with sqlite3.connect(f"file:{base}/gateway.sqlite?mode=ro", uri=True) as db:
        node, parent, state, result, lock, receipt = db.execute(
            "select node_id,parent_operation_id,state,result,lock_key,executor_result from operations where id=?",
            (op["id"],)).fetchone()
        power, = db.execute("select power_state from instance_runtimes where instance_id=?", (instance,)).fetchone()
    state, result, receipt = map(json.loads, (state, result, receipt))
    require(node == 2 and parent is None and lock is None and result == op["result"], "public result and fence")
    expected = "stopped" if action == "sleep" else "running"
    require(power == result["power_state"] == expected, "runtime projection")
    identity = str(op["id"])
    if owner == "rust":
        require(state.get("engine", {}).get("owner") == "rust" and state.get("swamp_run_id") == "engine-" + identity,
                "Rust ownership committed through public admission")
        wire_identity = identity + ":sleep" if action == "sleep" else identity
        tap = [json.loads(line) for line in (base / "bus-tap.log").read_text().splitlines() if line.startswith("{")]
        tap = [event for event in tap if "subject" in event and "body" in event]
        orders = [event["body"]["payload"] for event in tap if event["subject"] == "orbit.node.2.orders"
                  and event["body"].get("payload", {}).get("operation") == wire_identity]
        receipt_events = [event for event in tap if event["subject"] == "orbit.receipts.2"
                          and event["body"].get("line", {}).get("operation") == wire_identity]
        require(len(orders) == len(receipt_events) == 1, "one durable order and receipt")
        require(receipt_events[0]["msg_id"] == orders[0]["nonce"], "real NATS receipt header bound the issued attempt")
        lines = [receipt_events[0]["body"]["line"]]
        delivery = "nats"
    else:
        require(state.get("wake_executor") is True and "engine" not in state, "PHP ownership")
        wire_identity = identity
        orders = [line for line in json_lines(base / "stock-orders.jsonl") if line["operation"] == identity]
        lines = [line for line in json_lines(base / "stock-results.jsonl")
                 if line["status"] != "accepted" and line.get("operation") == identity]
        delivery = "websocket"
    journal = [line for line in json_lines(base / "orbit-data/executor/journal")
               if line["operation"] == wire_identity and line["record"] == "done"]
    require(len(orders) == len(lines) == len(journal) == 1, "one order and receipt")
    order, line, record = orders[0], lines[0], journal[0]
    require(order["action"] == line["action"] == action and order["target"] == line["target"] == str(instance)
            and order["node"] == str(node) and order["nonce"] == record["nonce"], "signed receipt binding")
    require(receipt == result["executor"] == {**line, "operation": identity, "delivery": delivery}, "durable executor result")
    outcome = record["outcome"]
    if action == "sleep":
        require(order["power_check"] == "route" and line["status"] == "done"
                and outcome["status"] == "slept" and outcome["receipt"] == line["receipt"]
                and line["receipt"]["sleep"] == result["sleep"] == "frozen", "routed frozen sleep")
    else:
        require(order.get("power_check") is None, "wake probes the app")
        require(line["status"] in {"done", "partial"}
                and line["status"] == outcome["status"]
                and line.get("code") == outcome.get("code"), "wake journal outcome")
    return {"operation_id": op["id"], "elapsed_ms": snapshot["elapsed_ms"], "status": op["status"],
            "runtime_power": power, "worker_owner": owner, "receipt_delivery": delivery, "receipt_bound": True, "fence_released": True,
            "signed_orders": len(orders), "terminal_receipts": len(lines), "executor_status": line["status"],
            "follow_up_delivered":
            state.get("wake_executor_projected") is True and state.get("wake_executor_follow_up") == "delivered"}


if step == "setup":
    before = node_state()
    require(before["incus"] == "running" and not before["marker"] and before["matcher"], "running routed fixture")
    save("before", before)
    if case == "wake":
        request("sleep")
        sleep = projection("sleep")
        frozen = node_state()
        require(frozen["incus"] == "frozen" and frozen["marker"] and frozen["init"] == before["init"],
                "own Sleep froze guest")
        save("sleep-precondition", sleep)
        print("incus_frozen same_fixture_sleep marker_present")
    else:
        print("incus_running marker_absent matcher_loaded")
elif step == "request-and-poll":
    request(case)
    projection(case)
    print(f"http_202 kind_sleep succeeded {owner}_owner frozen_outcome runtime_stopped" if case == "sleep" else
          f"http_202 kind_wake succeeded {owner}_owner original_operation")
elif step == "observe":
    before, after = load("before"), node_state()
    actual = projection(case)
    require(before["init"] == after["init"] and after["matcher"], "same init and loaded matcher")
    if case == "sleep":
        require(after["incus"] == "frozen" and after["marker"] and (not (base / "guest-visits.jsonl").exists() or not (base / "guest-visits.jsonl").stat().st_size),
                "frozen with marker and no site visits")
        verdict = "incus_frozen same_init marker_present receipt_bound fence_released"
    else:
        require(after["incus"] == "running" and not after["marker"], "resumed and marker removed")
        require(curl("power-fixture.test", 18081, "-fsS", "https://power-fixture.test:18081/") ==
                "power fixture\n", "trusted Route serves resumed guest")
        until = time.monotonic() + 90
        while not actual["follow_up_delivered"] and time.monotonic() < until:
            time.sleep(.5)
            actual = projection(case)
        require(actual["follow_up_delivered"], "wake follow-up receipt")
        actual.update(route_healthy=True, sleep_operation_id=load("sleep-precondition")["operation_id"])
        verdict = "incus_running same_init marker_absent route_healthy receipt_bound fence_released follow_up_delivered"
    actual.update(incus=after["incus"], marker_present=after["marker"], same_init=True, matcher_loaded=True)
    save(case + "-evidence", actual)
    print(verdict)

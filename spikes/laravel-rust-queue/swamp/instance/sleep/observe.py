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
        any(isinstance(item, dict) and (item.get("file") or {}).get("root") == str(marker.parent)
            and item.get("file", {}).get("try_files") == ["/" + marker.name] for item in route.get("match", []))
        and any(isinstance(handler, dict) and handler.get("handler") == "reverse_proxy" and handler.get("rewrite") ==
                {"method": "GET", "uri": f"/api/v1/runtime-activations/app-instance/{instance}"}
                for handler in route.get("handle", []))
        for route in descendants(config)
    )
    return {"incus": state["status"].lower(), "init": [pid, started],
            "marker": marker.is_file(), "matcher": matcher}


def stopped_handoff(op):
    with sqlite3.connect(f"file:{base}/gateway.sqlite?mode=ro", uri=True) as db:
        row = db.execute("select lock_key,state,executor_result from operations where id=?", (op,)).fetchone()
    lock, state, receipt = row
    state = json.loads(state)
    if state.get("executor_swamp_recovery") is not True:
        return
    require(receipt is not None, "handoff retained receipt")
    receipt = json.loads(receipt)
    require(receipt["code"] == "instance.container_stopped", "authoritative stopped receipt")
    if lock is not None:
        require(lock == f"instance:{instance}", "handoff retained original hold")
        require(state.get("swamp_start") == state.get("executor_native_swamp_start"), "native start restored")
        save("handoff", {"lock_retained": True, "receipt": receipt})

def report_product_failure(op):
    with sqlite3.connect(f"file:{base}/gateway.sqlite?mode=ro", uri=True) as db:
        run_id, = db.execute("select json_extract(state,'$.swamp_run_id') from operations where id=?", (op,)).fetchone()
    if not isinstance(run_id, str) or not re.fullmatch(r"[a-f0-9-]{36}", run_id):
        return
    history = json.loads(read(str(base / "product"), str(base), "history", run_id))
    for job in history.get("jobs", []):
        for step in job.get("steps", []):
            if step.get("name") != "result":
                continue
            for artifact in step.get("dataArtifacts", []):
                stdout = artifact.get("attributes", {}).get("stdout")
                if not stdout:
                    continue
                try:
                    result = json.loads(stdout)
                except ValueError:
                    continue
                for key in ("error_code", "failed_phase", "error", "failure", "failed_task", "reason", "detail"):
                    value = result.get(key)
                    if key == "error_code" and isinstance(value, str) and re.fullmatch(r"[a-z_]+[.][a-z_]+", value):
                        print("Product failure error_code: " + value, file=sys.stderr)
                    elif isinstance(value, str):
                        safe = re.findall(r"instance[.][a-z_]+|Permission denied|Connection refused|"
                                          r"Host key verification failed|UNREACHABLE|command not found|"
                                          r"No such file or directory|app account|effective NIC|known_hosts|Run the phases|Address the Node|Pin the host keys|sudo|Could not match|could not be found|valid YAML|interpreter", value)
                        print("Product failure " + key + ": " + " ".join(safe), file=sys.stderr)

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
        if case == "wake-stopped" and action == "wake":
            stopped_handoff(op)
        if current["status"] in terminal:
            if case == "wake-stopped" and action == "wake" and current["status"] != "succeeded":
                report_product_failure(op)
            require(current["status"] == "succeeded", f"public terminal {current['status']} {error_code(current.get('error_code'))}")
            save(action + "-terminal", {"operation": current, "elapsed_ms": round(1000 * (time.monotonic() - start))})
            return
        time.sleep(.25 if case == "wake-stopped" else 2)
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
    recovery = case == "wake-stopped" and action == "wake"
    if owner == "rust":
        require(state.get("engine", {}).get("owner") == "rust" and
                (recovery or state.get("swamp_run_id") == "engine-" + identity),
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
    require(len(orders) == len(lines) == 1, "one initial order and receipt")
    require(len(journal) == 1, "one executed Wake journal outcome")
    if recovery:
        require(state.get("executor_order_issued") is True and result.get("wake") == "started",
                "stock recovery signed its repeat and cold-booted")
    order, line, record = orders[0], lines[0], journal[0]
    require(order["action"] == line["action"] == action and order["target"] == line["target"] == str(instance)
            and order["node"] == str(node) and order["nonce"] == record["nonce"], "signed receipt binding")
    require(receipt == result["executor"] == {**line, "operation": identity, "delivery": delivery}, "durable executor result")
    product_run = None
    if recovery:
        require(load("handoff")["receipt"] == receipt and receipt["code"] == "instance.container_stopped",
                "original stopped receipt retained through boot")
        product_run = state.get("swamp_run_id")
        require(state.get("executor_swamp_recovery") is True and isinstance(product_run, str) and
                re.fullmatch(r"[a-f0-9-]{36}", product_run), "real Swamp binding")
    outcome = record["outcome"]
    if action == "sleep":
        require(order["power_check"] == "route" and line["status"] == "done"
                and outcome["status"] == "slept" and outcome["receipt"] == line["receipt"]
                and line["receipt"]["sleep"] == result["sleep"] == "frozen", "routed frozen sleep")
    else:
        require(order.get("power_check") is None, "wake probes the app")
        require(line["status"] in ({"failed"} if recovery else {"done", "partial"})
                and line["status"] == outcome["status"]
                and line.get("code") == outcome.get("code"), "wake journal outcome")
    return {"operation_id": op["id"], "elapsed_ms": snapshot["elapsed_ms"], "status": op["status"],
            "runtime_power": power, "worker_owner": owner, "receipt_delivery": delivery, "receipt_bound": True, "fence_released": True,
            "signed_orders": len(orders), "terminal_receipts": len(lines), "executor_status": line["status"],
            "product_run": product_run, "follow_up_delivered":
            state.get("wake_executor_projected") is True and state.get("wake_executor_follow_up") == "delivered"}


if step == "setup":
    before = node_state()
    require(before["incus"] == "running" and not before["marker"] and before["matcher"], "running routed fixture")
    save("before", before)
    if case.startswith("wake"):
        if case == "wake-stopped":
            invocation = read("incus", "--project", "orbit-instances", "exec", f"instance-{instance}", "--",
                              "systemctl", "show", "orbit-frankenphp.service", "-p", "InvocationID", "--value").strip()
            require(bool(invocation), "initial web service invocation")
            save("invocation", invocation)
        request("sleep")
        sleep = projection("sleep")
        frozen = node_state()
        require(frozen["incus"] == "frozen" and frozen["marker"] and frozen["init"] == before["init"],
                "own Sleep froze guest")
        save("sleep-precondition", sleep)
        if case == "wake-stopped":
            read("incus", "--project", "orbit-instances", "stop", f"instance-{instance}", "--force")
            stopped = json.loads(read("incus", "query", f"/1.0/instances/instance-{instance}/state?project=orbit-instances"))
            require(stopped["status"] == "Stopped" and marker.is_file(), "true stop retained sleep marker")
            print("incus_stopped same_fixture_sleep marker_present")
        else:
            print("incus_frozen same_fixture_sleep marker_present")
    else:
        print("incus_running marker_absent matcher_loaded")
elif step == "request-and-poll":
    action = "wake" if case == "wake-stopped" else case
    request(action)
    projection(action)
    print(f"http_202 kind_sleep succeeded {owner}_owner frozen_outcome runtime_stopped" if case == "sleep" else
          f"http_202 kind_wake succeeded {owner}_owner original_operation")
elif step == "observe":
    before, after = load("before"), node_state()
    actual = projection("wake" if case == "wake-stopped" else case)
    require(after["matcher"], "loaded matcher")
    require((before["init"] == after["init"]) == (case != "wake-stopped"), "guest init identity")
    if case == "sleep":
        require(after["incus"] == "frozen" and after["marker"] and (not (base / "guest-visits.jsonl").exists() or not (base / "guest-visits.jsonl").stat().st_size),
                "frozen with marker and no site visits")
        verdict = "incus_frozen same_init marker_present receipt_bound fence_released"
    elif case == "wake-stopped":
        require(after["incus"] == "running" and not after["marker"], "booted and marker removed")
        require(curl("power-fixture.test", 18081, "-fsS", "https://power-fixture.test:18081/") ==
                "wake fixture ready\n", "trusted Route serves cold boot")
        invocation = read("incus", "--project", "orbit-instances", "exec", f"instance-{instance}", "--",
                          "systemctl", "show", "orbit-frankenphp.service", "-p", "InvocationID", "--value").strip()
        require(bool(invocation) and invocation != load("invocation"), "new web service invocation")
        history = json.loads(read(str(base / "product"), str(base), "history", actual["product_run"]))
        require(history["status"] == "succeeded", "genuine product Swamp history")
        results = [json.loads(a["attributes"]["stdout"]) for j in history["jobs"] for step in j["steps"]
                   if step["name"] == "result" for a in step.get("dataArtifacts", [])
                   if a.get("attributes", {}).get("stdout")]
        require(any(result.get("wake") == "started" and result.get("executor", {}).get("delivery") == "swamp"
                    and result["executor"].get("code") == "instance.container_stopped" for result in results),
                "stock Swamp boot result and recovery relay")
        expected_hook = {"operation_id": actual["operation_id"], "status": "succeeded",
                         "lock_released": True, "committed": True}
        require(json_lines(base / "wake-follow-up.jsonl") == [expected_hook], "post-commit Wake callback")
        actual.update(route_healthy=True, new_invocation=True, product_boot=True, follow_up_delivered=True,
                      sleep_operation_id=load("sleep-precondition")["operation_id"])
        verdict = "incus_running new_init new_invocation marker_absent route_healthy receipt_bound fence_released product_boot"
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
    actual.update(incus=after["incus"], marker_present=after["marker"], same_init=(case != "wake-stopped"), matcher_loaded=True)
    save(case + "-evidence", actual)
    print(verdict)

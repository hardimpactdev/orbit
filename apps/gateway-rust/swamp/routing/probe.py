"""One routing matrix row per invocation, inside the disposable firewall namespace."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import signal
import socket
import sqlite3
import subprocess
import time
from threading import Event
import uuid

parser = argparse.ArgumentParser()
parser.add_argument("fixture", type=Path)
parser.add_argument("cli", type=Path)
parser.add_argument("surface", choices=["http", "mcp", "search", "cli", "controls", "rollback"])
args = parser.parse_args()
r = args.fixture / "routing"
db = sqlite3.connect(args.fixture / "gateway.sqlite")
base = "https://127.0.0.1:18443"
surface = args.surface
caller = os.environ.get("FW_ROUTING_PEER", "127.0.0.1")


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def trace():
    return [json.loads(line.removeprefix("family-ingress ")) for line in (r / "rust.log").read_text().splitlines()
            if line.startswith("family-ingress ")]


def backend_request(verb, peer=caller, status=202):
    return ["POST", "/api/v1/nodes/2/firewall-rules/" + verb, peer, status]


def audit_count(verb):
    return db.execute("select count(*) from activity_log where log_name='commands' and command=?",
                      ("firewall:" + verb,)).fetchone()[0]


def bus_messages(subject, key):
    # The tap also sees JetStream storage; count each delivery once on its core subject.
    tap = args.fixture / ("tap.log" if (args.fixture / "tap.log").exists() else "tap.jsonl")
    events = (json.loads(line) for line in tap.read_text().splitlines() if line.startswith("{"))
    return [event["body"][key] for event in events if event["via"] == "core" and event["subject"] == subject]


def bus_orders():
    return bus_messages("orbit.node.2.orders", "payload")


def executor_result(operation, port):
    step = f"{operation}:ensure-0"
    orders = [order for order in bus_orders() if order["operation"] == step]
    receipts = [line for line in bus_messages("orbit.receipts.2", "line") if line["operation"] == step]
    require(len(orders) == 1 and orders[0]["input"]["port"] == str(port), f"unexpected orders for {step}: {orders}")
    require(len(receipts) == 1 and receipts[0]["status"] == "applied", f"unexpected receipt for {step}: {receipts}")
    return {"step": step, "orders": len(orders), "action": orders[0]["action"], "receipts": len(receipts),
            "receipt_status": receipts[0]["status"], "changes": receipts[0]["changes"]}


def toggle(owner):
    bundle = Path(__file__).resolve().parent
    return subprocess.check_output([bundle / "start", args.fixture, bundle, owner], text=True).strip()


def request(path, data=None, headers=(), peer=caller, media_type="application/json", endpoint=base):
    cmd = ["curl", "--silent", "--show-error", "--max-time", "25", "--noproxy", "*",
           "--interface", peer, "--cacert", str(r / "cert"), "-H", "Accept: application/json",
           "-w", "\n%{http_code}", endpoint + path]
    if endpoint.startswith("http:"):
        cmd.remove("--cacert")
        cmd.remove(str(r / "cert"))
    for h in headers:
        cmd.extend(["-H", h])
    if data is not None:
        content = data if isinstance(data, str) else json.dumps(data)
        cmd.extend(["-H", "Content-Type: " + media_type, "--data-binary", content])
    output = subprocess.check_output(cmd, text=True)
    raw, status = output.rsplit("\n", 1)
    if path == "/mcp/search" and raw.startswith("data:"):
        frames = [json.loads(line[5:]) for line in raw.splitlines() if line.startswith("data:")]
        reply = next(frame for frame in frames if frame.get("id") == data["id"] and "result" in frame)
        return int(status), reply
    return int(status), json.loads(raw)


def rpc(server, name, arguments):
    status, reply = request(server, {"jsonrpc": "2.0", "id": 5, "method": "tools/call",
                                     "params": {"name": name, "arguments": arguments}})
    require(status == 200 and "result" in reply, f"{server} {name}: {status} {str(reply)[:500]}")
    return reply["result"]


def wait(id_, kind):
    for _ in range(100):
        status, response = request(f"/api/v1/operations/{id_}")
        require(status == 200, f"PHP operation read: {status} {str(response)[:500]}")
        op = response["data"]
        if op["status"] in ("failed", "cancelled", "interrupted", "succeeded"):
            require(op["status"] == "succeeded" and op["kind"] == kind, f"operation {id_}: {op['status']}")
            return op
        time.sleep(.25)
    raise RuntimeError(f"operation {id_} did not finish")


def call(verb, port, key):
    body = {"port": str(port), "source": "any", "protocol": "tcp"}
    if surface == "http":
        if verb == "list":
            status, response = request("/api/v1/firewall-rules?node=2&managed=1&live=1")
        else:
            node = "%32" if verb == "allow" else "2"
            status, response = request(f"/api/v1/nodes/{node}/firewall-rules/" + verb, body,
                                       ["Idempotency-Key: " + key])
        require(status == (200 if verb == "list" else 202), f"{verb}: {status} {response}")
        return response["data"]
    if surface in ("mcp", "search"):
        arguments = {"node": 2, **({"managed": True, "live": True} if verb == "list" else
                                   {**body, "Idempotency-Key": key})}
        name = "firewall-" + verb
        if surface == "mcp":
            result = rpc("/mcp", name, arguments)
        else:
            wrapper = rpc("/mcp/search", "execute_tools", {"calls": [{"name": name, "arguments": arguments}]})
            payload = json.loads(wrapper["content"][0]["text"])
            result = payload["results"][0]
        require(not result.get("isError"), f"{surface} {verb}: {str(result)[:600]}")
        payload = json.loads(result["content"][0]["text"])
        if verb == "list":
            return payload["data"]
        require(payload["poll"]["tool"] == "operation-show", "missing public MCP polling hint")
        return payload["operation"]
    cmd = ["php", str(args.cli), "firewall:" + verb, "--node=2", "--json"]
    if verb == "list":
        cmd.extend(["--managed", "--live"])
    else:
        cmd.extend([str(port), "--from=any", "--protocol=tcp", "--idempotency-key=" + key])
        if verb == "remove":
            cmd.append("--yes")
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=100, stdin=subprocess.DEVNULL,
                       env={**os.environ, "ORBIT_HOME": str(r / "cli-home")})
    require(p.returncode == 0, f"CLI {verb}: {p.returncode} {p.stdout[:350]} {p.stderr[:350]}")
    obj = json.loads(p.stdout)
    return obj["nodes"] if verb == "list" else obj


def count():
    return db.execute("select count(*) from operations").fetchone()[0]


def rows(port):
    return db.execute("select action from firewall_rules where node_id=2 and port=? and protocol='tcp' and source='any'",
                      (str(port),)).fetchall()


if surface in ("http", "mcp", "search", "cli"):
    port = {"http": 31010, "mcp": 31020, "search": 31030, "cli": 31040}[surface]
    evidence = []
    for verb, dest in [("allow", port), ("deny", port + 1), ("list", port), ("remove", port)]:
        before = len(trace())
        prior = count()
        audits = audit_count(verb)
        orders_before = len(bus_orders())
        data = call(verb, dest, f"route-{surface}-{verb}")
        if verb == "list":
            require(count() == prior and data[0]["node_id"] == 2, "list changed operation count or target")
            actual = {(str(rule["port"]), rule["action"]) for rule in data[0]["rules"]}
            require({(str(port), "allow"), (str(port+1), "deny")} <= actual, "list missed visible mutations")
            id_ = None
            execution = None
            require(len(bus_orders()) == orders_before, "list sent an executor order")
        else:
            id_ = data["id"]
            terminal = wait(id_, "firewall." + verb)
            execution = {"status": terminal["status"], **executor_result(id_, dest)}
            require(count() == prior + 1, "mutation did not create exactly one operation")
            require(rows(dest) == ([] if verb == "remove" else [(verb,)]), f"unexpected rows for {verb}")
        forwarded = trace()[before:]
        expected = [] if verb == "list" else [backend_request(verb)]
        if surface == "http" and verb == "allow":
            expected[0][1] = "/api/v1/nodes/%32/firewall-rules/allow"
        audit_delta = audit_count(verb) - audits
        if verb == "list" and surface != "http":
            require(audit_delta in (0, 1), f"duplicate list audit: {audit_delta}")
        else:
            require(audit_delta == 1, f"{surface} {verb}: expected one Activity, got {audit_delta}")
        require(forwarded == expected, f"{verb} handoff {forwarded} expected {expected}")
        evidence.append({"verb": verb, "operation": id_, "rust_trace": next(iter(forwarded), None), "operation_delta": count()-prior,
                         "audit_delta": audit_delta, "execution": execution})
    print(json.dumps({"surface": surface, "passed": 4, "evidence": evidence}))
elif surface == "controls":
    before = len(trace())
    prior = count()
    tools_status, catalogue = request("/mcp", {"jsonrpc": "2.0", "id": 8, "method": "tools/list"})
    tools = {tool["name"] for tool in catalogue["result"]["tools"] if tool["name"].startswith("firewall-")}
    require(tools_status == 200 and tools == {"firewall-list", "firewall-allow", "firewall-deny", "firewall-remove"},
            f"unexpected MCP catalogue entries {tools}")
    path = "/api/v1/nodes/2/firewall-rules/allow"
    data = {"port": "31098", "api_token": "fixture-sensitive-input"}
    spoof = ["X-Orbit-Ingress-Peer: " + caller, "X-Forwarded-For: " + caller]
    cases = [("127.0.0.2", data, 403, "node_access.required"),
             ("127.0.0.9", data, 403, "peer.identity_unknown"),
             (caller, {"port": "invalid"}, 422, "validation.failed")]
    with db:
        db.execute("update nodes set wireguard_ip='127.0.0.3', status='failed' where id=3")
    cases.insert(2, ("127.0.0.3", data, 403, "peer.identity_unknown"))
    for peer, payload, expected_status, code in cases:
        req_id = str(uuid.uuid4())
        status, body = request(path, payload, headers=[*spoof, "X-Orbit-Request-Id: " + req_id], peer=peer)
        require(status == expected_status and body["error"]["code"] == code, f"peer/input {status} {body}")
        rows_ = db.execute("select caller_ip, error_code, properties from activity_log where request_id=?", (req_id,)).fetchall()
        require(len(rows_) == 1 and rows_[0][:2] == (peer, code) and "fixture-sensitive-input" not in rows_[0][2],
                "expected one redacted Activity for the rejection")
    access_traces = trace()[before:]
    require(access_traces == [backend_request("allow", peer, status) for peer, _, status, _ in cases],
            f"Rust did not check each actual peer: {access_traces}")
    tcp_env = {**os.environ, "DB_DATABASE": str(args.fixture / "gateway.sqlite"),
               "SPIKE_HTTP_HOST": "127.0.0.1", "SPIKE_HTTP_PORT": "18432"}
    tcp_env.pop("SPIKE_FIREWALL_SOCKET", None)
    tcp_env.pop("ORBIT_RUST_LISTEN_SOCKET", None)
    binary = Path(os.environ.get("FW_ROUTING_BINARY", Path(__file__).resolve().parent / "rust-gateway"))
    with (r / "tcp.log").open("w") as log, subprocess.Popen([binary, "serve"], env=tcp_env, stdout=log, stderr=log) as tcp:
        try:
            for _ in range(50):
                ready = subprocess.run(["curl", "-s", "--noproxy", "*", "http://127.0.0.1:18432/up"],
                                       stdout=subprocess.DEVNULL).returncode == 0
                if ready:
                    break
                time.sleep(.1)
            status, body = request(path, data, headers=spoof, peer="127.0.0.9", endpoint="http://127.0.0.1:18432")
            require(status == 403 and body["error"]["code"] == "peer.identity_unknown", "TCP trusted forged identity")
        finally:
            tcp.terminate()
    before = len(trace())
    op = db.execute("select id from operations where kind='firewall.allow' and status='succeeded' order by id limit 1").fetchone()[0]
    mixed = rpc("/mcp/search", "execute_tools", {"calls": [
        {"name": "firewall-list", "arguments": {"node": 2}},
        {"name": "operation-show", "arguments": {"operation": op}}]})
    results = json.loads(mixed["content"][0]["text"])["results"]
    require(len(results) == 2 and all(not row.get("isError") for row in results), f"mixed result {str(results)[:600]}")
    require(json.loads(results[1]["content"][0]["text"])["data"]["id"] == op, "wrong PHP operation")
    observed = trace()[before:]
    require(observed == [], f"mixed trace {observed}")
    audits = audit_count("allow")
    socket_path = r / "backend.sock"
    offline = r / "offline.sock"
    socket_path.rename(offline)
    try:
        # Only the handoff is unavailable. A write must not run again in PHP.
        status, body = request("/api/v1/nodes/2/firewall-rules/allow",
                               {"port": "31099", "protocol": "tcp", "source": "any", "api_token": "fixture-sensitive-input"}, ["Idempotency-Key: down"])
        require(status == 503 and body["error"]["code"] == "firewall.gateway_unavailable", "expected 503")
        require(request(f"/api/v1/operations/{op}")[0] == 200, "PHP unavailable with Rust down")
        activity = db.execute("select status, error_code, properties from activity_log where command='firewall:allow' order by id desc limit 1").fetchone()
        require(audit_count("allow") == audits + 1 and activity[:2] == ("failed", "firewall.gateway_unavailable")
                and "fixture-sensitive-input" not in activity[2], "expected one redacted PHP failure Activity")
        require(not rows(31099) and count() == prior, "write fell back")
    finally:
        offline.rename(socket_path)
    audits = audit_count("allow")
    replay = rpc("/mcp", "firewall-allow", {"node": 2, "port": "31010", "protocol": "tcp", "source": "any",
                                           "Idempotency-Key": "route-http-allow"})
    require(not replay.get("isError"), f"cross-client replay: {replay}")
    replay_id = json.loads(replay["content"][0]["text"])["operation"]["id"]
    require(replay_id == op and count() == prior and not rows(31010) and audit_count("allow") == audits + 1, "replay repeated the removed rule")
    require(count() == prior, "refusal or replay admitted work")

    def hold_reply(listener, released):
        listener.settimeout(20)
        client, _ = listener.accept()
        with client, client.makefile("rb") as incoming, socket.socket(socket.AF_UNIX) as upstream:
            client.settimeout(5)
            upstream.settimeout(10)
            upstream.connect(str(offline))
            request_line = incoming.readline()
            header_lines = []
            while line := incoming.readline():
                if line == b"\r\n":
                    break
                header_lines.append(line)
            size = next(int(line.split(b":", 1)[1]) for line in header_lines if line.lower().startswith(b"content-length:"))
            upstream.sendall(request_line + b"".join(header_lines) + b"\r\n" + incoming.read(size))
            with upstream.makefile("rb") as response:
                require(response.readline().split()[1] == b"202", "Rust did not accept the delayed request")
                released.wait(20)

    req_id = str(uuid.uuid4())
    delayed_body = {"port": "31097", "protocol": "tcp", "source": "any"}
    delayed_headers = ["Idempotency-Key: delayed-reply", "X-Orbit-Request-Id: " + req_id]
    socket_path = r / "backend.sock"
    socket_path.rename(offline)
    released = Event()
    try:
        with socket.socket(socket.AF_UNIX) as listener, ThreadPoolExecutor(max_workers=1) as pool:
            listener.bind(str(socket_path))
            listener.listen()
            pending = pool.submit(hold_reply, listener, released)
            try:
                status, body = request(path, delayed_body, delayed_headers)
            finally:
                released.set()
            pending.result()
        require(status == 503 and body["error"]["code"] == "firewall.gateway_unavailable", "expected timeout 503")
    finally:
        socket_path.unlink(missing_ok=True)
        offline.rename(socket_path)
    activity = db.execute("select status from activity_log where request_id=?", (req_id,)).fetchall()
    require(activity == [("succeeded",)] and count() == prior + 1, "PHP repeated the admitted operation or its audit")
    status, body = request(path, delayed_body, ["Idempotency-Key: delayed-reply"])
    require(status == 202 and count() == prior + 1, "retry after lost response admitted work")
    delayed_op = body["data"]["id"]
    wait(delayed_op, "firewall.allow")
    delayed_effects = executor_result(delayed_op, 31097)
    print(json.dumps({"surface": surface, "passed": 7, "tools": sorted(tools),
                      "directed_denial": "403 node_access.required", "spoofed_peer_denial": "403 peer.identity_unknown",
                      "rust_traces_for_denials": access_traces, "tcp_spoof_denied": True, "mixed_search": [item["name"] for item in results],
                      "rust_unavailable": 503, "delayed_reply": delayed_effects, "php_operation_available": op, "replay_id": replay_id,
                      "operation_delta": count() - prior}))
else:
    engine = int((args.fixture / "pid/engine").read_text())
    bundle = Path(__file__).resolve().parent
    require(Path(f"/proc/{engine}/exe").resolve() == bundle / "rust-gateway", "unexpected engine executable")
    before = count()
    # Pause the fixture engine so an admitted Rust Operation is still queued during the config switch.
    port = 31090
    path = "/api/v1/nodes/2/firewall-rules/allow"
    form = "source=any&protocol=tcp"
    form_path = f"{path}?port={port}&protocol=udp"
    key = ["Idempotency-Key: rollback-queued"]

    def reject_text():
        status, result = request(path, '{"port":"31091","source":"any","protocol":"tcp"}', media_type="text/plain")
        require(status == 422 and result["error"]["code"] == "validation.failed"
                and "port" in result["error"]["details"] and not rows(31091), f"text/plain {status} {result}")
        return status, result["error"]

    rust_refusal = reject_text()
    require(count() == before, "text/plain request admitted an Operation")
    os.kill(engine, signal.SIGSTOP)
    try:
        log_start = len(trace())
        code, result = request(form_path, form, key, media_type="application/x-www-form-urlencoded")
        require(code == 202 and result["data"]["status"] == "queued", f"queued Rust admission {code} {result}")
        inflight = result["data"]["id"]
        effective = result["data"]["input"]
        require(effective["port"] == str(port) and effective["protocol"] == "tcp" and effective["source"] == "any",
                f"form and query precedence {effective}")
        require(trace()[log_start:] == [backend_request("allow")], "queued operation missed Rust")
        order_count = len(bus_orders())
        php_config = toggle("php")
        n = len(trace())
        php_refusal = reject_text()
        require(php_refusal == rust_refusal, f"validation response differs: {php_refusal} versus {rust_refusal}")
        code, php_list = request("/api/v1/firewall-rules?node=2")
        require(code == 200 and any(str(rule["port"]) == str(port) for rule in php_list["data"][0]["rules"]),
                f"PHP did not see Rust's queued rule: {code}")
        code, replay = request(form_path, form, key, media_type="application/x-www-form-urlencoded")
        require(code == 202 and replay["data"]["id"] == inflight and count() == before + 1,
                f"cross-owner replay {code} {replay}")
        status, conflict = request(form_path, "protocol=tcp&source=any", key, media_type="application/x-www-form-urlencoded")
        require(status == 409 and conflict["error"]["code"] == "operation.idempotency_conflict",
                f"changed form bytes did not conflict in PHP {status} {conflict}")
        require(len(bus_orders()) == order_count and len(trace()) == n and count() == before + 1,
                "PHP replay or rejected form forwarded or ordered work")
    finally:
        os.kill(engine, signal.SIGCONT)
    php_replay = replay["data"]["id"]
    terminal = wait(inflight, "firewall.allow")
    drained = executor_result(inflight, port)
    # Public SSH recovery on this fixture is a synchronous, protected PHP allow (no worker required).
    code, skipped = request("/api/v1/nodes/2/firewall-rules/allow",
                            {"port": "2222", "protocol": "tcp", "source": "any"}, ["Idempotency-Key: php-ssh"])
    require(code == 202 and skipped["data"]["status"] == "succeeded", f"PHP protected skip {code} {skipped}")
    php_op = skipped["data"]["id"]
    require(skipped["data"]["result"]["skipped"] == "firewall.rule_exists" and php_op != inflight
            and not rows(2222) and len(bus_orders()) == order_count + 1 and count() == before + 2 and len(trace()) == n,
            "PHP skip sent work or created an operator record")
    code, php_list = request("/api/v1/firewall-rules?node=2")
    require(code == 200 and len(trace()) == n, "rollback list did not stay in PHP")
    rust_config = toggle("rust")
    code, rust_list = request("/api/v1/firewall-rules?node=2")
    require(code == 200 and rust_list["data"] == php_list["data"] and trace()[n:] == [],
            "restored Rust list differs from PHP")
    code, replay = request("/api/v1/nodes/2/firewall-rules/allow",
                           {"port": "2222", "protocol": "tcp", "source": "any"}, ["Idempotency-Key: php-ssh"])
    require(code == 202 and replay["data"]["id"] == php_op and count() == before + 2
            and len(bus_orders()) == order_count + 1 and trace()[n:] == [backend_request("allow")],
            "restored Rust backend failed to replay the PHP admission")
    access = (r / "fpm-access.log").read_text().splitlines()
    scripts = {line.split()[0] for line in access}
    require(scripts == {str(bundle / "php/apps/gateway/public/index.php")}, f"unexpected entry scripts {scripts}")
    print(json.dumps({"surface": surface, "passed": 9, "inflight_operation": inflight, "rust_admission": "queued",
                      "php_replay": php_replay, "orders_during_replay": 0, "terminal": terminal["status"],
                      "form_input": {"protocol": effective["protocol"], "port": effective["port"], "source": effective["source"]},
                      "changed_form_bytes": conflict["error"]["code"], "text_plain_both_owners": rust_refusal,
                      "resumed_engine": drained, "rust_replay_of_php_operation": replay["data"]["id"],
                      "php_protected_operation": php_op, "php_result": skipped["data"]["result"],
                      "php_config": php_config, "rust_config": rust_config, "php_then_rust_list_equal": True,
                      "fpm_script": sorted(scripts), "fpm_requests": len(access), "operation_delta": count() - before}))

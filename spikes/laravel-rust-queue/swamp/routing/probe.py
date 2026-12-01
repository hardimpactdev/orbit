"""One routing matrix row per invocation, inside the disposable firewall namespace."""
import argparse
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import time

parser = argparse.ArgumentParser()
parser.add_argument("fixture", type=Path)
parser.add_argument("cli", type=Path)
parser.add_argument("surface", choices=["http", "mcp", "search", "cli", "controls"])
args = parser.parse_args()
r = args.fixture / "routing"
db = sqlite3.connect(args.fixture / "gateway.sqlite")
base = "https://127.0.0.1:18443"
surface = args.surface


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def trace():
    path = r / "trace.jsonl"
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def request(path, data=None, headers=(), peer="127.0.0.1"):
    cmd = ["curl", "--silent", "--show-error", "--max-time", "25", "--noproxy", "*",
           "--interface", peer, "--cacert", str(r / "cert"), "-H", "Accept: application/json",
           "-w", "\n%{http_code}", base + path]
    for h in headers:
        cmd.extend(["-H", h])
    if data is not None:
        cmd.extend(["-H", "Content-Type: application/json", "--data-binary", json.dumps(data)])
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
            return
        time.sleep(.25)
    raise RuntimeError(f"operation {id_} did not finish")


def call(verb, port, key):
    body = {"port": str(port), "source": "any", "protocol": "tcp"}
    if surface == "http":
        if verb == "list":
            status, response = request("/api/v1/firewall-rules?node=2&managed=1&live=1")
        else:
            status, response = request("/api/v1/nodes/2/firewall-rules/" + verb, body,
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


if surface != "controls":
    port = {"http": 31010, "mcp": 31020, "search": 31030, "cli": 31040}[surface]
    evidence = []
    for verb, dest in [("allow", port), ("deny", port + 1), ("list", port), ("remove", port)]:
        before = len(trace())
        prior = count()
        data = call(verb, dest, f"route-{surface}-{verb}")
        if verb == "list":
            require(count() == prior and data[0]["node_id"] == 2, "list changed operation count or target")
            actual = {(str(rule["port"]), rule["action"]) for rule in data[0]["rules"]}
            require({(str(port), "allow"), (str(port+1), "deny")} <= actual, "list missed visible mutations")
            id_ = None
        else:
            id_ = data["id"]
            wait(id_, "firewall." + verb)
            require(count() == prior + 1, "mutation did not create exactly one operation")
            require(rows(dest) == ([] if verb == "remove" else [(verb,)]), f"unexpected rows for {verb}")
        forwarded = trace()[before:]
        expected = ["firewall:" + verb, "127.0.0.1", 200 if verb == "list" else 202]
        require(forwarded == [expected], f"{verb} handoff {forwarded} expected {expected}")
        evidence.append({"verb": verb, "operation": id_, "rust_trace": forwarded[0], "operation_delta": count()-prior})
    print(json.dumps({"surface": surface, "passed": 4, "evidence": evidence}))
else:
    before = len(trace())
    prior = count()
    status, body = request("/api/v1/firewall-rules?node=2", peer="127.0.0.2")
    require(status == 403 and body["error"]["code"] == "node_access.required", f"directed access {status} {body}")
    status, body = request("/api/v1/firewall-rules", peer="127.0.0.9")
    require(status == 403 and body["error"]["code"] == "peer.identity_unknown", f"unknown peer {status} {body}")
    op = db.execute("select id from operations where kind='firewall.allow' and status='succeeded' order by id limit 1").fetchone()[0]
    mixed = rpc("/mcp/search", "execute_tools", {"calls": [
        {"name": "firewall-list", "arguments": {"node": 2}},
        {"name": "operation-show", "arguments": {"operation": op}}]})
    results = json.loads(mixed["content"][0]["text"])["results"]
    require(len(results) == 2 and all(not row.get("isError") for row in results), f"mixed result {str(results)[:600]}")
    require(json.loads(results[1]["content"][0]["text"])["data"]["id"] == op, "wrong PHP operation")
    observed = trace()[before:]
    require(observed == [["firewall:list","127.0.0.2",403],["firewall:list","127.0.0.9",403],
                         ["firewall:list","127.0.0.1",200]], f"mixed trace {observed}")
    socket = r / "backend.sock"
    offline = r / "offline.sock"
    socket.rename(offline)
    try:
        # Only the handoff is unavailable. A write must not run again in PHP.
        status, body = request("/api/v1/nodes/2/firewall-rules/allow",
                               {"port": "31099", "protocol": "tcp", "source": "any"}, ["Idempotency-Key: down"])
        require(status == 503 and body["error"]["code"] == "firewall.gateway_unavailable", "expected 503")
        require(request(f"/api/v1/operations/{op}")[0] == 200, "PHP unavailable with Rust down")
        require(not rows(31099) and count() == prior, "write fell back")
    finally:
        offline.rename(socket)
    replay = rpc("/mcp", "firewall-allow", {"node": 2, "port": "31010", "protocol": "tcp", "source": "any",
                                           "Idempotency-Key": "route-http-allow"})
    require(not replay.get("isError"), f"cross-client replay: {replay}")
    replay_id = json.loads(replay["content"][0]["text"])["operation"]["id"]
    require(replay_id == op and count() == prior and not rows(31010), "replay repeated the removed rule")
    php_switch = r / "use-php"
    php_switch.touch()
    try:
        n = len(trace())
        code, php_list = request("/api/v1/firewall-rules?node=2")
        require(code == 200 and len(trace()) == n, "explicit PHP switch did not take effect")
    finally:
        php_switch.unlink()
    code, rust_list = request("/api/v1/firewall-rules?node=2")
    require(code == 200 and rust_list["data"] == php_list["data"] and len(trace()) == n + 1,
            "restored Rust list differs from PHP")
    print(json.dumps({"surface": surface, "passed": 7, "replay_id": replay_id, "php_then_rust_list_equal": True, "access": observed[:2], "mixed_search": [r["name"] for r in results],
                      "rust_unavailable": status, "php_operation_available": op, "operation_delta": count()-prior}))

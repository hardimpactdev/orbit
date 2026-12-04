#!/usr/bin/env python3
import json
import os
import signal
import sqlite3
import subprocess
import sys
import time
import uuid
from http.client import HTTPConnection
from pathlib import Path

FAMILIES = {
    "node_roles": "node_roles",
    "cluster_router": "cluster",
    "fleet": "fleet",
    "fleet_peer_dns": "fleet",
    "tool": "tool",
}


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def http_req(method, path, body=None, key=None, req_id=None, source="127.0.0.1", mcp=False):
    headers = {"Accept": "application/json, text/event-stream" if mcp else "application/json"}
    if body is not None:
        headers["Content-Type"] = "application/json"
    if key is not None:
        headers["Idempotency-Key"] = key
    if req_id is not None:
        headers["X-Orbit-Request-Id"] = req_id
    conn = HTTPConnection("127.0.0.1", 18431, timeout=20, source_address=(source, 0))
    try:
        raw = None if body is None else (body.encode() if isinstance(body, str) else json.dumps(body).encode())
        conn.request(method, "/mcp" if mcp else "/api/v1/" + path, body=raw, headers=headers)
        resp = conn.getresponse()
        text = resp.read().decode("utf-8", errors="replace")
        try:
            data = json.loads(text)
        except json.JSONDecodeError as exc:
            raise RuntimeError(f"Non-JSON HTTP {resp.status} for {method} {path}: {text[:200]}") from exc
        return resp.status, data
    finally:
        conn.close()


def mcp_call(tool_name, arguments, req_id=None, source="127.0.0.1"):
    status, payload = http_req(
        "POST",
        "",
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": tool_name, "arguments": arguments},
        },
        req_id=req_id,
        source=source,
        mcp=True,
    )
    require(status == 200 and "result" in payload, f"MCP {tool_name} returned HTTP {status}: {payload}")
    result = payload["result"]
    parsed = json.loads(result["content"][0]["text"])
    return bool(result.get("isError", False)), parsed


def observe(bundle, suite, fixture=None):
    if fixture is not None and suite in ("fleet", "fleet_peer_dns", "tool"):
        conn = sqlite3.connect(str(fixture / "gateway.sqlite"), timeout=10.0)
        conn.row_factory = sqlite3.Row
        try:
            ops = [dict(r) for r in conn.execute("select id, kind, status, sequence, target_type, target_id, node_id, lock_key from operations order by id")]
            acts = [dict(r) for r in conn.execute("select id, request_id, command, status, error_code, caller_node_id, target_node_id from activity_log where log_name = 'commands' order by id")]
            return {"operations": ops, "activities": acts}
        finally:
            conn.close()
    raw = subprocess.check_output(["php", str(bundle / "public-seed.php"), "observe", suite])
    return json.loads(raw)


def wait_outbox_drained(fixture, timeout=10.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        conn = sqlite3.connect(str(fixture / "gateway.sqlite"), timeout=5.0)
        try:
            count = conn.execute("select count(*) from rust_broadcast_outbox").fetchone()[0]
        except sqlite3.OperationalError:
            count = 0
        finally:
            conn.close()
        if count == 0:
            break
        time.sleep(0.1)
    time.sleep(1.0)


def read_reverb(fixture):
    path = fixture / "reverb.jsonl"
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text().splitlines() if line.strip()]


def wait_request_frames(fixture, before_requests, observation, operations=()):
    owner = os.environ["PROOF_OWNER"]
    expected = {(event, row["request_id"]) for row in observation["activities"] if row["id"] not in before_requests
                for event in ("activity.created", "activity.updated")}
    deadline = time.monotonic() + 15
    while True:
        frames = read_reverb(fixture)
        received = {(frame.get("type"), frame.get("data", {}).get("request_id")) for frame in frames}
        missing = expected - received
        observed_operations = {(frame["type"], frame["data"]["id"], frame["data"]["sequence"])
                               for frame in frames if frame["type"].startswith("operation.")}
        missing_operations = set(operations) - observed_operations
        if not missing and not missing_operations:
            return frames
        if time.monotonic() >= deadline:
            worker_log = fixture / "worker.log"
            failures = [line for line in worker_log.read_text().splitlines() if line.startswith("Could not ")
                        and " broadcast_failures=" in line] if worker_log.exists() else []
            commands = {row["request_id"]: row["command"] for row in observation["activities"]}
            absent = sorted((event, commands[request_id]) for event, request_id in missing)
            raise RuntimeError(f"Reverb subscriber missed activities {absent} and operations {sorted(missing_operations)} from {owner}. "
                               f"Worker broadcast failures: {failures}")
        time.sleep(0.1)


def wait_reverb(fixture, min_count, timeout=5.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        frames = read_reverb(fixture)
        if len(frames) >= min_count:
            return frames
        time.sleep(0.05)
    return read_reverb(fixture)


def check_one_activity(before, after, command, expected_error=None, req_id=None):
    new_acts = [a for a in after["activities"] if a["id"] not in {x["id"] for x in before["activities"]}]
    matching = [a for a in new_acts if a["command"] == command]
    require(
        len(matching) == 1,
        f"Expected exactly 1 Activity for {command}, got {len(matching)} (all new: {new_acts})",
    )
    act = matching[0]
    if expected_error is not None:
        require(
            act["error_code"] == expected_error,
            f"Expected Activity error_code {expected_error} for {command}, got {act['error_code']}",
        )
    if req_id is not None:
        require(act["request_id"] == req_id, f"Request ID mismatch: {act['request_id']} != {req_id}")
    return act


def run_node_roles(bundle, fixture):
    seed = json.loads((fixture / "seed.json").read_text())
    target = seed["target_id"]
    target2 = seed["target2_id"]
    owner = os.environ["PROOF_OWNER"]
    results = {"owner": owner, "probes": {}, "caddies": {}}

    # 1. Peer refusals & 404 (1 Activity each)
    for name, src, path, status_exp, code_exp in [
        ("unknown_peer", "127.0.0.6", f"nodes/{target}/roles", 403, "peer.identity_unknown"),
        ("inactive_peer", "127.0.0.5", f"nodes/{target}/roles", 403, "peer.identity_unknown"),
        ("no_access_peer", "127.0.0.3", f"nodes/{target}/roles", 403, "node_access.required"),
        ("missing_node", "127.0.0.1", "nodes/999999/roles", 404, "http.404"),
    ]:
        before = observe(bundle, "node_roles")
        rid = str(uuid.uuid4())
        st, body = http_req("POST", path, {"role": "agent"}, req_id=rid, source=src)
        require((st, body.get("error", {}).get("code")) == (status_exp, code_exp), f"{name}: got {st} {body}")
        after = observe(bundle, "node_roles")
        check_one_activity(before, after, "node:role:add", code_exp, rid)
        results["probes"][name] = {"status": st, "code": code_exp}

    # 2. Validation refusals
    for name, method, path, payload, cmd in [
        ("add_unknown_field", "POST", f"nodes/{target}/roles", {"role": "agent", "bogus": 1}, "node:role:add"),
        ("add_protected_vpn", "POST", f"nodes/{target}/roles", {"role": "vpn"}, "node:role:add"),
        ("remove_no_force", "DELETE", f"nodes/{target}/roles/ingress", {}, "node:role:remove"),
        ("relocate_no_force", "POST", f"nodes/{target2}/roles/ingress/relocate", {}, "node:role:relocate"),
    ]:
        before = observe(bundle, "node_roles")
        rid = str(uuid.uuid4())
        st, body = http_req(method, path, payload, req_id=rid)
        require((st, body.get("error", {}).get("code")) == (422, "validation.failed"), f"{name}: got {st} {body}")
        after = observe(bundle, "node_roles")
        check_one_activity(before, after, cmd, "validation.failed", rid)
        results["probes"][name] = {"status": st, "code": "validation.failed"}

    # 3. Host-backed role add (ingress on target with ai-router extension site!)
    before = observe(bundle, "node_roles")
    rid = str(uuid.uuid4())
    st, body = http_req("POST", f"nodes/{target}/roles", {"role": "ingress"}, key="role-add-ingress", req_id=rid)
    require(st == 202, f"host role add failed: {st} {body}")
    op_add = body["data"]
    require(op_add["kind"] == "node.role_add" and op_add["status"] == "queued", f"bad op_add: {op_add}")
    after = observe(bundle, "node_roles")
    check_one_activity(before, after, "node:role:add", None, rid)
    require(len(after["operations"]) == len(before["operations"]) + 1, "expected 1 new op for host add")

    # Check Caddyfile keeps ai-router extension site!
    op_row = next(o for o in after["operations"] if o["id"] == op_add["id"])
    add_caddy = op_row["caddies"].get(f"native_role:{target}")
    require(add_caddy is not None and "ai-router.orbit" in add_caddy["content"], f"missing ai-router site in add caddy: {op_row['caddies'].keys()}")
    results["caddies"]["add_target"] = add_caddy

    # HTTP replay & MCP replay & key conflict
    before_rep = observe(bundle, "node_roles")
    rid_rep = str(uuid.uuid4())
    st, rep = http_req("POST", f"nodes/{target}/roles", {"role": "ingress"}, key="role-add-ingress", req_id=rid_rep)
    require(st == 202 and rep["data"]["id"] == op_add["id"], f"HTTP replay mismatch: {st} {rep}")
    after_rep = observe(bundle, "node_roles")
    check_one_activity(before_rep, after_rep, "node:role:add", None, rid_rep)
    require(len(after_rep["operations"]) == len(before_rep["operations"]), "replay created duplicate op")

    before_mcp = observe(bundle, "node_roles")
    is_err, mcp_rep = mcp_call("node-role-add", {"node": target, "role": "ingress", "Idempotency-Key": "role-add-ingress"})
    require(not is_err and mcp_rep["operation"]["id"] == op_add["id"], f"MCP replay mismatch: {is_err} {mcp_rep}")
    after_mcp = observe(bundle, "node_roles")
    check_one_activity(before_mcp, after_mcp, "node:role:add")
    require(len(after_mcp["operations"]) == len(before_mcp["operations"]), "MCP replay created duplicate op")

    before_conf = observe(bundle, "node_roles")
    st, conf = http_req("POST", f"nodes/{target}/roles", {"role": "app-dev"}, key="role-add-ingress")
    require((st, conf.get("error", {}).get("code")) == (409, "operation.idempotency_conflict"), f"conflict expected: {st} {conf}")
    check_one_activity(before_conf, observe(bundle, "node_roles"), "node:role:add", "operation.idempotency_conflict")

    # Settle ingress add so target holds active ingress
    subprocess.check_call(["php", str(bundle / "public-seed.php"), "settle-role", "node_roles", str(op_add["id"]), str(target), "ingress"])

    # 4. Record-only agent role add + converge + remove (emits node.updated on Reverb!)
    st, ag_add = http_req("POST", f"nodes/{target}/roles", {"role": "agent", "clients": ["claude"]}, key="agent-add-1")
    require(st == 202 and ag_add["data"]["status"] == "succeeded", f"agent add failed: {st} {ag_add}")
    st, ag_conv = http_req("POST", f"nodes/{target}/roles", {"role": "agent", "converge_existing": True, "clients": ["codex"]}, key="agent-conv-1")
    require(st == 202 and ag_conv["data"]["kind"] == "node.role_converge" and ag_conv["data"]["status"] == "succeeded", f"agent converge failed: {st} {ag_conv}")
    st, ag_rem = http_req("DELETE", f"nodes/{target}/roles/agent", {"force": True}, key="agent-rem-1")
    require(st == 202 and ag_rem["data"]["kind"] == "node.role_remove" and ag_rem["data"]["status"] == "succeeded", f"agent remove failed: {st} {ag_rem}")

    # 5. Host-backed role relocate (ingress target -> target2) + MCP replay + Caddy parity
    before = observe(bundle, "node_roles")
    rid = str(uuid.uuid4())
    st, body = http_req("POST", f"nodes/{target2}/roles/ingress/relocate", {"force": True}, key="role-relocate-ingress", req_id=rid)
    require(st == 202, f"relocate failed: {st} {body}")
    op_rel = body["data"]
    require(op_rel["kind"] == "node.role_relocate" and op_rel["status"] == "queued", f"bad op_rel: {op_rel}")
    after = observe(bundle, "node_roles")
    check_one_activity(before, after, "node:role:relocate", None, rid)
    op_rel_row = next(o for o in after["operations"] if o["id"] == op_rel["id"])
    rel_src_caddy = op_rel_row["caddies"].get(f"source:{target}")
    require(rel_src_caddy is not None and "ai-router.orbit" in rel_src_caddy["content"], f"missing ai-router in relocate source caddy: {op_rel_row['caddies'].keys()}")
    results["caddies"]["relocate_source_target"] = rel_src_caddy

    is_err, mcp_rel = mcp_call("node-role-relocate", {"node": target2, "role": "ingress", "force": True, "Idempotency-Key": "role-relocate-ingress"})
    require(not is_err and mcp_rel["operation"]["id"] == op_rel["id"], f"MCP relocate replay mismatch: {is_err} {mcp_rel}")

    subprocess.check_call(["php", str(bundle / "public-seed.php"), "settle-role", "node_roles", str(op_rel["id"]), str(target2), "ingress"])

    # 6. Host-backed role remove (ingress on target2) + MCP replay + Caddy parity
    before = observe(bundle, "node_roles")
    rid = str(uuid.uuid4())
    st, body = http_req("DELETE", f"nodes/{target2}/roles/ingress", {"force": True}, key="role-remove-ingress", req_id=rid)
    require(st == 202, f"remove failed: {st} {body}")
    op_rem = body["data"]
    require(op_rem["kind"] == "node.role_remove" and op_rem["status"] == "queued", f"bad op_rem: {op_rem}")
    after = observe(bundle, "node_roles")
    check_one_activity(before, after, "node:role:remove", None, rid)
    op_rem_row = next(o for o in after["operations"] if o["id"] == op_rem["id"])
    results["caddies"]["remove_target2"] = op_rem_row["caddies"]

    is_err, mcp_rem = mcp_call("node-role-remove", {"node": target2, "role": "ingress", "force": True, "Idempotency-Key": "role-remove-ingress"})
    require(not is_err and mcp_rem["operation"]["id"] == op_rem["id"], f"MCP remove replay mismatch: {is_err} {mcp_rem}")

    # Capture Reverb frames for the paired portion before outage/switchback!
    # Wait briefly for all Reverb frames to arrive
    time.sleep(1.5)
    pre_outage_obs = observe(bundle, "node_roles")
    pre_outage_reverb = read_reverb(fixture)
    results["pre_outage_operations"] = [
        {"kind": o["kind"], "status": o["status"], "sequence": o["sequence"], "target_type": o["target_type"], "target_id": o["target_id"]}
        for o in pre_outage_obs["operations"]
    ]
    results["pre_outage_activities"] = [
        {"command": a["command"], "status": a["status"], "error_code": a["error_code"], "caller_node_id": a["caller_node_id"], "target_node_id": a["target_node_id"]}
        for a in pre_outage_obs["activities"]
    ]
    results["reverb_frames"] = pre_outage_reverb

    # 7. On Rust leg: verify Rust-down 503 + 1 Activity, AND switch back to PHP!
    if owner == "rust":
        rust_pid = int((fixture / "rust.pid").read_text().strip())
        os.kill(rust_pid, signal.SIGTERM)
        for _ in range(50):
            try:
                os.kill(rust_pid, 0)
                time.sleep(0.05)
            except ProcessLookupError:
                break
        if Path(os.environ["ORBIT_RUST_SOCKET"]).exists():
            Path(os.environ["ORBIT_RUST_SOCKET"]).unlink(missing_ok=True)

        before_down = observe(bundle, "node_roles")
        rid_down = str(uuid.uuid4())
        st, down = http_req("POST", f"nodes/{target}/roles", {"role": "agent"}, req_id=rid_down)
        require((st, down.get("error", {}).get("code")) == (503, "node_roles.gateway_unavailable"), f"Expected 503 when Rust down, got {st} {down}")
        after_down = observe(bundle, "node_roles")
        check_one_activity(before_down, after_down, "node:role:add", "node_roles.gateway_unavailable", rid_down)
        require(len(after_down["operations"]) == len(before_down["operations"]), "503 created an Operation")
        results["rust_down_503"] = True

        # Switch back to PHP by restarting php -S with ORBIT_RUST_FAMILIES=""
        php_pid = int((fixture / "php.pid").read_text().strip())
        os.kill(php_pid, signal.SIGTERM)
        for _ in range(50):
            try:
                os.kill(php_pid, 0)
                time.sleep(0.05)
            except ProcessLookupError:
                break
        env_php = dict(os.environ)
        env_php["ORBIT_RUST_FAMILIES"] = ""
        env_php["ORBIT_RUST_DIRECT_BROADCAST"] = "false"
        with open(fixture / "http-switchback.log", "wb") as logf:
            proc = subprocess.Popen(
                ["php", "-S", "127.0.0.1:18431", "-t", "public", "public/index.php"],
                env=env_php,
                stdout=logf,
                stderr=logf,
            )
        (fixture / "php.pid").write_text(str(proc.pid))
        for _ in range(50):
            try:
                conn = HTTPConnection("127.0.0.1", 18431, timeout=1)
                conn.request("GET", "/up")
                if conn.getresponse().status == 200:
                    conn.close()
                    break
                conn.close()
            except OSError:
                time.sleep(0.1)

        # Replay Rust-admitted key on PHP -> same Operation ID!
        before_sb = observe(bundle, "node_roles")
        st, sb_rep = http_req("DELETE", f"nodes/{target2}/roles/ingress", {"force": True}, key="role-remove-ingress")
        require(st == 202 and sb_rep["data"]["id"] == op_rem["id"], f"Switchback replay mismatch: {st} {sb_rep}")
        check_one_activity(before_sb, observe(bundle, "node_roles"), "node:role:remove")

        # Fresh write on PHP -> succeeds + 1 Activity!
        before_fresh = observe(bundle, "node_roles")
        rid_fresh = str(uuid.uuid4())
        st, fresh = http_req("POST", f"nodes/{target}/roles", {"role": "agent"}, key="switchback-agent", req_id=rid_fresh)
        require(st == 202 and fresh["data"]["status"] == "succeeded", f"Switchback fresh write failed: {st} {fresh}")
        check_one_activity(before_fresh, observe(bundle, "node_roles"), "node:role:add", None, rid_fresh)
        results["switchback_to_php"] = True

    print(json.dumps(results, sort_keys=True))


def switchback_php(fixture):
    php_pid = int((fixture / "php.pid").read_text().strip())
    os.kill(php_pid, signal.SIGTERM)
    for _ in range(50):
        try:
            os.kill(php_pid, 0)
            time.sleep(0.05)
        except ProcessLookupError:
            break
    env_php = dict(os.environ)
    env_php["ORBIT_RUST_FAMILIES"] = ""
    env_php["ORBIT_RUST_DIRECT_BROADCAST"] = "false"
    with open(fixture / "http-switchback.log", "wb") as logf:
        proc = subprocess.Popen(
            ["php", "-S", "127.0.0.1:18431", "-t", "public", "public/index.php"],
            env=env_php,
            stdout=logf,
            stderr=logf,
        )
    (fixture / "php.pid").write_text(str(proc.pid))
    for _ in range(50):
        try:
            conn = HTTPConnection("127.0.0.1", 18431, timeout=1)
            conn.request("GET", "/up")
            if conn.getresponse().status == 200:
                conn.close()
                return
            conn.close()
        except OSError:
            time.sleep(0.1)


def stop_rust_listener(fixture):
    rust_pid = int((fixture / "rust.pid").read_text().strip())
    os.kill(rust_pid, signal.SIGTERM)
    for _ in range(50):
        try:
            os.kill(rust_pid, 0)
            time.sleep(0.05)
        except ProcessLookupError:
            break
    if Path(os.environ["ORBIT_RUST_SOCKET"]).exists():
        Path(os.environ["ORBIT_RUST_SOCKET"]).unlink(missing_ok=True)


def run_cluster_router(bundle, fixture):
    seed = json.loads((fixture / "seed.json").read_text())
    cluster = seed["cluster_id"]
    target = seed["target_id"]
    target2 = seed["target2_id"]
    owner = os.environ["PROOF_OWNER"]
    results = {"owner": owner, "probes": {}, "caddies": {}}

    # Reverb authorization is itself an API request completed before subscription.
    before_requests = {a["id"] for a in observe(bundle, "cluster_router")["activities"]}

    # 1. Peer refusals & 404 on set and unset
    for name, method, src, path, payload, cmd, status_exp, code_exp in [
        ("set_unknown_peer", "PUT", "127.0.0.6", f"clusters/{cluster}/router/{target}", None, "cluster:router:set", 403, "peer.identity_unknown"),
        ("set_inactive_peer", "PUT", "127.0.0.5", f"clusters/{cluster}/router/{target}", None, "cluster:router:set", 403, "peer.identity_unknown"),
        ("set_no_access_peer", "PUT", "127.0.0.3", f"clusters/{cluster}/router/{target}", None, "cluster:router:set", 403, "node_access.required"),
        ("set_missing_cluster", "PUT", "127.0.0.1", f"clusters/999999/router/{target}", None, "cluster:router:set", 404, "http.404"),
        ("unset_unknown_peer", "DELETE", "127.0.0.6", f"clusters/{cluster}/router", {"force": True}, "cluster:router:unset", 403, "peer.identity_unknown"),
        ("unset_no_access_peer", "DELETE", "127.0.0.3", f"clusters/{cluster}/router", {"force": True}, "cluster:router:unset", 403, "node_access.required"),
    ]:
        before = observe(bundle, "cluster_router")
        rid = str(uuid.uuid4())
        st, body = http_req(method, path, payload, req_id=rid, source=src)
        require((st, body.get("error", {}).get("code")) == (status_exp, code_exp), f"{name}: got {st} {body}")
        after = observe(bundle, "cluster_router")
        check_one_activity(before, after, cmd, code_exp, rid)
        results["probes"][name] = {"status": st, "code": code_exp}

    # 2. Validation refusal on unset (missing force and force=false)
    for name, payload in [("unset_missing_force", {}), ("unset_false_force", {"force": False})]:
        before = observe(bundle, "cluster_router")
        rid = str(uuid.uuid4())
        st, body = http_req("DELETE", f"clusters/{cluster}/router", payload, req_id=rid)
        require((st, body.get("error", {}).get("code")) == (422, "validation.failed"), f"{name}: got {st} {body}")
        check_one_activity(before, observe(bundle, "cluster_router"), "cluster:router:unset", "validation.failed", rid)
        results["probes"][name] = {"status": st, "code": "validation.failed"}

    # 3. Initial cluster:router:set on target (which has ai-router extension site!)
    before = observe(bundle, "cluster_router")
    rid = str(uuid.uuid4())
    st, body = http_req("PUT", f"clusters/{cluster}/router/{target}", {}, key="router-set-1", req_id=rid)
    require(st == 202, f"router set failed: {st} {body}")
    op_set1 = body["data"]
    require(op_set1["kind"] == "cluster.router_set" and op_set1["status"] == "queued", f"bad op_set1: {op_set1}")
    after = observe(bundle, "cluster_router")
    check_one_activity(before, after, "cluster:router:set", None, rid)
    op_row = next(o for o in after["operations"] if o["id"] == op_set1["id"])
    caddy_after = op_row["caddies"].get(f"render:{target}:after")
    require(caddy_after is not None and "ai-router.orbit" in caddy_after["content"], f"missing ai-router in router set caddy: {op_row['caddies'].keys()}")
    results["caddies"]["set1"] = op_row["caddies"]

    # HTTP replay, MCP replay, and idempotency conflict
    before_rep = observe(bundle, "cluster_router")
    st, rep = http_req("PUT", f"clusters/{cluster}/router/{target}", {}, key="router-set-1")
    require(st == 202 and rep["data"]["id"] == op_set1["id"], f"router set HTTP replay mismatch: {st} {rep}")
    check_one_activity(before_rep, observe(bundle, "cluster_router"), "cluster:router:set")

    before_mcp = observe(bundle, "cluster_router")
    is_err, mcp_rep = mcp_call("cluster-router-set", {"cluster": cluster, "node": target, "Idempotency-Key": "router-set-1"})
    require(not is_err and mcp_rep["operation"]["id"] == op_set1["id"], f"router set MCP replay mismatch: {is_err} {mcp_rep}")
    check_one_activity(before_mcp, observe(bundle, "cluster_router"), "cluster:router:set")

    before_conf = observe(bundle, "cluster_router")
    st, conf = http_req("PUT", f"clusters/{cluster}/router/{target2}", {}, key="router-set-1")
    require((st, conf.get("error", {}).get("code")) == (409, "operation.idempotency_conflict"), f"router conflict expected: {st} {conf}")
    check_one_activity(before_conf, observe(bundle, "cluster_router"), "cluster:router:set", "operation.idempotency_conflict")

    # Settle target as active router, then replace with target2!
    subprocess.check_call(["php", str(bundle / "public-seed.php"), "settle-router", "cluster_router", str(op_set1["id"]), str(cluster), str(target)])

    before = observe(bundle, "cluster_router")
    rid = str(uuid.uuid4())
    st, body = http_req("PUT", f"clusters/{cluster}/router/{target2}", None, key="router-set-2", req_id=rid)
    require(st == 202, f"router replace failed: {st} {body}")
    op_set2 = body["data"]
    require(op_set2["kind"] == "cluster.router_set" and op_set2["status"] == "queued", f"bad op_set2: {op_set2}")
    after = observe(bundle, "cluster_router")
    check_one_activity(before, after, "cluster:router:set", None, rid)
    op_row2 = next(o for o in after["operations"] if o["id"] == op_set2["id"])
    require(f"render:{target}:after" in op_row2["caddies"] and "ai-router.orbit" in op_row2["caddies"][f"render:{target}:after"]["content"], f"missing ai-router on old router in replace: {op_row2['caddies'].keys()}")
    results["caddies"]["set2"] = op_row2["caddies"]

    subprocess.check_call(["php", str(bundle / "public-seed.php"), "settle-router", "cluster_router", str(op_set2["id"]), str(cluster), str(target2)])

    # 4. cluster:router:unset (HTTP + MCP replay)
    before = observe(bundle, "cluster_router")
    rid = str(uuid.uuid4())
    st, body = http_req("DELETE", f"clusters/{cluster}/router", {"force": True}, key="router-unset-1", req_id=rid)
    require(st == 202, f"router unset failed: {st} {body}")
    op_unset = body["data"]
    require(op_unset["kind"] == "cluster.router_unset", f"bad op_unset: {op_unset}")
    after = observe(bundle, "cluster_router")
    check_one_activity(before, after, "cluster:router:unset", None, rid)
    op_unset_row = next(o for o in after["operations"] if o["id"] == op_unset["id"])
    results["caddies"]["unset"] = op_unset_row["caddies"]

    before_mcp = observe(bundle, "cluster_router")
    is_err, mcp_unset = mcp_call("cluster-router-unset", {"cluster": cluster, "force": True, "Idempotency-Key": "router-unset-1"})
    require(not is_err and mcp_unset["operation"]["id"] == op_unset["id"], f"router unset MCP replay mismatch: {is_err} {mcp_unset}")
    check_one_activity(before_mcp, observe(bundle, "cluster_router"), "cluster:router:unset")

    pre_outage_obs = observe(bundle, "cluster_router")
    results["pre_outage_operations"] = [
        {"kind": o["kind"], "status": o["status"], "sequence": o["sequence"], "target_type": o["target_type"], "target_id": o["target_id"]}
        for o in pre_outage_obs["operations"]
    ]
    results["pre_outage_activities"] = [
        {"command": a["command"], "status": a["status"], "error_code": a["error_code"], "caller_node_id": a["caller_node_id"], "target_node_id": a["target_node_id"]}
        for a in pre_outage_obs["activities"]
    ]
    results["reverb_frames"] = wait_request_frames(fixture, before_requests, pre_outage_obs)

    # 5. Rust-down 503 + 1 Activity, and switchback to PHP
    if owner == "rust":
        stop_rust_listener(fixture)
        before_down = observe(bundle, "cluster_router")
        rid_down = str(uuid.uuid4())
        st, down = http_req("DELETE", f"clusters/{cluster}/router", {"force": True}, req_id=rid_down)
        require((st, down.get("error", {}).get("code")) == (503, "cluster.gateway_unavailable"), f"Expected 503 when Rust down, got {st} {down}")
        after_down = observe(bundle, "cluster_router")
        check_one_activity(before_down, after_down, "cluster:router:unset", "cluster.gateway_unavailable", rid_down)
        require(len(after_down["operations"]) == len(before_down["operations"]), "503 created an Operation")
        results["rust_down_503"] = True

        switchback_php(fixture)
        before_sb = observe(bundle, "cluster_router")
        st, sb_rep = http_req("DELETE", f"clusters/{cluster}/router", {"force": True}, key="router-unset-1")
        require(st == 202 and sb_rep["data"]["id"] == op_unset["id"], f"Switchback replay mismatch: {st} {sb_rep}")
        check_one_activity(before_sb, observe(bundle, "cluster_router"), "cluster:router:unset")

        before_fresh = observe(bundle, "cluster_router")
        rid_fresh = str(uuid.uuid4())
        st, fresh = http_req("PUT", f"clusters/{cluster}/router/{target}", None, key="router-switchback-fresh", req_id=rid_fresh)
        require(st == 202 and fresh["data"]["kind"] == "cluster.router_set", f"Switchback fresh write failed: {st} {fresh}")
        check_one_activity(before_fresh, observe(bundle, "cluster_router"), "cluster:router:set", None, rid_fresh)
        results["switchback_to_php"] = True

    print(json.dumps(results, sort_keys=True))


def run_fleet(bundle, fixture):
    seed = json.loads((fixture / "seed.json").read_text())
    target = seed["target_id"]
    target2 = seed["target2_id"]
    owner = os.environ["PROOF_OWNER"]
    results = {"owner": owner, "probes": {}, "caddies": {}}
    obs = lambda: observe(bundle, "fleet", fixture)
    before_requests = {a["id"] for a in obs()["activities"]}

    # 1. Peer refusals on Fleet routes
    for name, src, path, payload, cmd, status_exp, code_exp in [
        ("unknown_peer", "127.0.0.6", "fleet/rollout", {}, "fleet:rollout", 403, "peer.identity_unknown"),
        ("inactive_peer", "127.0.0.5", "fleet/reboot", {}, "fleet:reboot", 403, "peer.identity_unknown"),
        ("no_access_peer", "127.0.0.3", "fleet/cli/converge", {}, "fleet:cli:converge", 403, "node_access.required"),
        ("no_access_conn", "127.0.0.3", "fleet/conn-server/rollout", {"dry_run": True, "scope": "canary"}, "fleet:conn-server:rollout", 403, "node_access.required"),
    ]:
        before = obs()
        rid = str(uuid.uuid4())
        st, body = http_req("POST", path, payload, req_id=rid, source=src)
        require((st, body.get("error", {}).get("code")) == (status_exp, code_exp), f"{name}: got {st} {body}")
        check_one_activity(before, obs(), cmd, code_exp, rid)
        results["probes"][name] = {"status": st, "code": code_exp}

    # 2. Validation refusals
    for name, path, payload, cmd in [
        ("rollout_empty_nodes", "fleet/rollout", {"node_ids": []}, "fleet:rollout"),
        ("reboot_bad_node", "fleet/reboot", {"node_ids": [999999]}, "fleet:reboot"),
        ("cli_dup_nodes", "fleet/cli/converge", {"node_ids": [target, target]}, "fleet:cli:converge"),
        ("conn_missing_fields", "fleet/conn-server/rollout", {}, "fleet:conn-server:rollout"),
        ("conn_bad_scope", "fleet/conn-server/rollout", {"dry_run": True, "scope": "invalid"}, "fleet:conn-server:rollout"),
    ]:
        before = obs()
        rid = str(uuid.uuid4())
        st, body = http_req("POST", path, payload, req_id=rid)
        require((st, body.get("error", {}).get("code")) == (422, "validation.failed"), f"{name}: got {st} {body}")
        check_one_activity(before, obs(), cmd, "validation.failed", rid)
        results["probes"][name] = {"status": st, "code": "validation.failed"}

    # 3. fleet:rollout (HTTP + HTTP replay + MCP replay + idempotency conflict)
    before = obs()
    rid = str(uuid.uuid4())
    st, body = http_req("POST", "fleet/rollout", {"node_ids": [target]}, key="fleet-rollout-1", req_id=rid)
    require(st == 202 and body["data"]["kind"] == "fleet.rollout", f"fleet rollout failed: {st} {body}")
    op_roll = body["data"]
    check_one_activity(before, obs(), "fleet:rollout", None, rid)

    st, rep = http_req("POST", "fleet/rollout", {"node_ids": [target]}, key="fleet-rollout-1")
    require(st == 202 and rep["data"]["id"] == op_roll["id"], f"rollout replay mismatch: {st} {rep}")

    before_mcp = obs()
    is_err, mcp_rep = mcp_call("fleet-rollout", {"node_ids": [target], "Idempotency-Key": "fleet-rollout-1"})
    require(not is_err and mcp_rep["operation"]["id"] == op_roll["id"], f"rollout MCP replay mismatch: {is_err} {mcp_rep}")
    check_one_activity(before_mcp, obs(), "fleet:rollout")

    st, conf = http_req("POST", "fleet/rollout", {"node_ids": [target2]}, key="fleet-rollout-1")
    require((st, conf.get("error", {}).get("code")) == (409, "operation.idempotency_conflict"), f"rollout conflict expected: {st} {conf}")

    subprocess.check_call(["php", str(bundle / "public-seed.php"), "settle-op", "fleet", str(op_roll["id"])])

    # 4. fleet:reboot (HTTP + MCP replay)
    before = obs()
    rid = str(uuid.uuid4())
    st, body = http_req("POST", "fleet/reboot", {"node_ids": [target]}, key="fleet-reboot-1", req_id=rid)
    require(st == 202 and body["data"]["kind"] == "fleet.reboot", f"fleet reboot failed: {st} {body}")
    op_reb = body["data"]
    check_one_activity(before, obs(), "fleet:reboot", None, rid)

    before_mcp = obs()
    is_err, mcp_rep = mcp_call("fleet-reboot", {"node_ids": [target], "Idempotency-Key": "fleet-reboot-1"})
    require(not is_err and mcp_rep["operation"]["id"] == op_reb["id"], f"reboot MCP replay mismatch: {is_err} {mcp_rep}")
    check_one_activity(before_mcp, obs(), "fleet:reboot")

    subprocess.check_call(["php", str(bundle / "public-seed.php"), "settle-op", "fleet", str(op_reb["id"])])

    # 5. fleet:cli:converge (HTTP + MCP replay)
    before = obs()
    rid = str(uuid.uuid4())
    st, body = http_req("POST", "fleet/cli/converge", {"node_ids": [target2]}, key="fleet-cli-1", req_id=rid)
    require(st == 202 and body["data"]["kind"] == "fleet.cli_converge", f"fleet cli failed: {st} {body}")
    op_cli = body["data"]
    check_one_activity(before, obs(), "fleet:cli:converge", None, rid)

    before_mcp = obs()
    is_err, mcp_rep = mcp_call("fleet-cli-converge", {"node_ids": [target2], "Idempotency-Key": "fleet-cli-1"})
    require(not is_err and mcp_rep["operation"]["id"] == op_cli["id"], f"cli MCP replay mismatch: {is_err} {mcp_rep}")
    check_one_activity(before_mcp, obs(), "fleet:cli:converge")

    subprocess.check_call(["php", str(bundle / "public-seed.php"), "settle-op", "fleet", str(op_cli["id"])])

    # 6. fleet:conn-server:rollout (HTTP + MCP replay)
    before = obs()
    rid = str(uuid.uuid4())
    st, body = http_req("POST", "fleet/conn-server/rollout", {"dry_run": True, "scope": "nodes", "node_ids": [target]}, key="fleet-conn-1", req_id=rid)
    require(st == 202 and body["data"]["kind"] == "fleet.conn_server_rollout", f"conn-server rollout failed: {st} {body}")
    op_conn = body["data"]
    check_one_activity(before, obs(), "fleet:conn-server:rollout", None, rid)

    before_mcp = obs()
    is_err, mcp_rep = mcp_call("fleet-conn-server-rollout", {"dry_run": True, "scope": "nodes", "node_ids": [target], "Idempotency-Key": "fleet-conn-1"})
    require(not is_err and mcp_rep["operation"]["id"] == op_conn["id"], f"conn-server MCP replay mismatch: {is_err} {mcp_rep}")
    check_one_activity(before_mcp, obs(), "fleet:conn-server:rollout")

    pre_outage_obs = obs()
    results["pre_outage_operations"] = [
        {"kind": o["kind"], "status": o["status"], "sequence": o["sequence"], "target_type": o["target_type"], "target_id": o["target_id"]}
        for o in pre_outage_obs["operations"]
    ]
    results["pre_outage_activities"] = [
        {"command": a["command"], "status": a["status"], "error_code": a["error_code"], "caller_node_id": a["caller_node_id"], "target_node_id": a["target_node_id"]}
        for a in pre_outage_obs["activities"]
    ]
    results["reverb_frames"] = wait_request_frames(fixture, before_requests, pre_outage_obs)

    # 7. Rust-down 503 + 1 Activity, and switchback to PHP
    if owner == "rust":
        stop_rust_listener(fixture)
        before_down = obs()
        rid_down = str(uuid.uuid4())
        st, down = http_req("POST", "fleet/cli/converge", {"node_ids": [target2]}, req_id=rid_down)
        require((st, down.get("error", {}).get("code")) == (503, "fleet.gateway_unavailable"), f"Expected 503 when Rust down, got {st} {down}")
        after_down = obs()
        check_one_activity(before_down, after_down, "fleet:cli:converge", "fleet.gateway_unavailable", rid_down)
        require(len(after_down["operations"]) == len(before_down["operations"]), "503 created an Operation")
        results["rust_down_503"] = True

        switchback_php(fixture)
        before_sb = obs()
        st, sb_rep = http_req("POST", "fleet/conn-server/rollout", {"dry_run": True, "scope": "nodes", "node_ids": [target]}, key="fleet-conn-1")
        require(st == 202 and sb_rep["data"]["id"] == op_conn["id"], f"Switchback replay mismatch: {st} {sb_rep}")
        check_one_activity(before_sb, obs(), "fleet:conn-server:rollout")

        before_fresh = obs()
        rid_fresh = str(uuid.uuid4())
        st, fresh = http_req("POST", "fleet/cli/converge", {"node_ids": [target2]}, key="fleet-cli-switchback", req_id=rid_fresh)
        require(st == 202 and fresh["data"]["kind"] == "fleet.cli_converge", f"Switchback fresh write failed: {st} {fresh}")
        check_one_activity(before_fresh, obs(), "fleet:cli:converge", None, rid_fresh)
        results["switchback_to_php"] = True

    print(json.dumps(results, sort_keys=True))


def run_fleet_peer_dns(bundle, fixture):
    seed = json.loads((fixture / "seed.json").read_text())
    target = seed["target_id"]
    target2 = seed["target2_id"]
    unmanaged = seed["unmanaged_id"]
    owner = os.environ["PROOF_OWNER"]
    results = {"owner": owner, "probes": {}, "caddies": {}}
    obs = lambda: observe(bundle, "fleet_peer_dns", fixture)
    before_requests = {a["id"] for a in obs()["activities"]}

    # 1. Peer refusals & 404
    for name, src, path, status_exp, code_exp in [
        ("unknown_peer", "127.0.0.6", f"fleet/nodes/{target}/peer-dns", 403, "peer.identity_unknown"),
        ("inactive_peer", "127.0.0.5", f"fleet/nodes/{target}/peer-dns", 403, "peer.identity_unknown"),
        ("no_access_peer", "127.0.0.3", f"fleet/nodes/{target}/peer-dns", 403, "node_access.required"),
        ("missing_node", "127.0.0.1", "fleet/nodes/999999/peer-dns", 404, "http.404"),
    ]:
        before = obs()
        rid = str(uuid.uuid4())
        st, body = http_req("POST", path, {}, req_id=rid, source=src)
        require((st, body.get("error", {}).get("code")) == (status_exp, code_exp), f"{name}: got {st} {body}")
        check_one_activity(before, obs(), "fleet:peer-dns:reconcile", code_exp, rid)
        results["probes"][name] = {"status": st, "code": code_exp}

    # 2. Unmanaged peer refusal (422)
    before = obs()
    rid = str(uuid.uuid4())
    st, body = http_req("POST", f"fleet/nodes/{unmanaged}/peer-dns", {}, req_id=rid)
    require((st, body.get("error", {}).get("code")) == (422, "vpn.peer_dns_unmanaged"), f"unmanaged: got {st} {body}")
    check_one_activity(before, obs(), "fleet:peer-dns:reconcile", "vpn.peer_dns_unmanaged", rid)
    results["probes"]["unmanaged_peer"] = {"status": st, "code": "vpn.peer_dns_unmanaged"}

    # 3. Valid fleet:peer-dns:reconcile (HTTP + HTTP replay + MCP replay + idempotency conflict)
    before = obs()
    rid = str(uuid.uuid4())
    st, body = http_req("POST", f"fleet/nodes/{target}/peer-dns", {}, key="peer-dns-1", req_id=rid)
    require(st == 202 and body["data"]["kind"] == "fleet.peer_dns", f"peer-dns failed: {st} {body}")
    op_dns = body["data"]
    check_one_activity(before, obs(), "fleet:peer-dns:reconcile", None, rid)

    before_rep = obs()
    st, rep = http_req("POST", f"fleet/nodes/{target}/peer-dns", {}, key="peer-dns-1")
    require(st == 202 and rep["data"]["id"] == op_dns["id"], f"peer-dns HTTP replay mismatch: {st} {rep}")
    check_one_activity(before_rep, obs(), "fleet:peer-dns:reconcile")

    before_mcp = obs()
    is_err, mcp_rep = mcp_call("fleet-peer-dns-reconcile", {"node": target, "Idempotency-Key": "peer-dns-1"})
    require(not is_err and mcp_rep["operation"]["id"] == op_dns["id"], f"peer-dns MCP replay mismatch: {is_err} {mcp_rep}")
    check_one_activity(before_mcp, obs(), "fleet:peer-dns:reconcile")

    before_conf = obs()
    st, conf = http_req("POST", f"fleet/nodes/{target2}/peer-dns", {}, key="peer-dns-1")
    require((st, conf.get("error", {}).get("code")) == (409, "operation.idempotency_conflict"), f"peer-dns conflict expected: {st} {conf}")
    check_one_activity(before_conf, obs(), "fleet:peer-dns:reconcile", "operation.idempotency_conflict")

    pre_outage_obs = obs()
    results["pre_outage_operations"] = [
        {"kind": o["kind"], "status": o["status"], "sequence": o["sequence"], "target_type": o["target_type"], "target_id": o["target_id"]}
        for o in pre_outage_obs["operations"]
    ]
    results["pre_outage_activities"] = [
        {"command": a["command"], "status": a["status"], "error_code": a["error_code"], "caller_node_id": a["caller_node_id"], "target_node_id": a["target_node_id"]}
        for a in pre_outage_obs["activities"]
    ]
    results["reverb_frames"] = wait_request_frames(fixture, before_requests, pre_outage_obs)

    # 4. Rust-down 503 + 1 Activity, and switchback to PHP
    if owner == "rust":
        stop_rust_listener(fixture)
        before_down = obs()
        rid_down = str(uuid.uuid4())
        st, down = http_req("POST", f"fleet/nodes/{target2}/peer-dns", {}, req_id=rid_down)
        require((st, down.get("error", {}).get("code")) == (503, "fleet.gateway_unavailable"), f"Expected 503 when Rust down, got {st} {down}")
        after_down = obs()
        check_one_activity(before_down, after_down, "fleet:peer-dns:reconcile", "fleet.gateway_unavailable", rid_down)
        require(len(after_down["operations"]) == len(before_down["operations"]), "503 created an Operation")
        results["rust_down_503"] = True

        switchback_php(fixture)
        before_sb = obs()
        st, sb_rep = http_req("POST", f"fleet/nodes/{target}/peer-dns", {}, key="peer-dns-1")
        require(st == 202 and sb_rep["data"]["id"] == op_dns["id"], f"Switchback replay mismatch: {st} {sb_rep}")
        check_one_activity(before_sb, obs(), "fleet:peer-dns:reconcile")

        before_fresh = obs()
        rid_fresh = str(uuid.uuid4())
        st, fresh = http_req("POST", f"fleet/nodes/{target2}/peer-dns", {}, key="peer-dns-switchback", req_id=rid_fresh)
        require(st == 202 and fresh["data"]["kind"] == "fleet.peer_dns", f"Switchback fresh write failed: {st} {fresh}")
        check_one_activity(before_fresh, obs(), "fleet:peer-dns:reconcile", None, rid_fresh)
        results["switchback_to_php"] = True

    print(json.dumps(results, sort_keys=True))


def run_tool(bundle, fixture):
    seed = json.loads((fixture / "seed.json").read_text())
    target = seed["target_id"]
    target2 = seed["target2_id"]
    tool_update = seed["tool_update_id"]
    tool_relinquish = seed["tool_relinquish_id"]
    owner = os.environ["PROOF_OWNER"]
    results = {"owner": owner, "probes": {}, "caddies": {}}
    obs = lambda: observe(bundle, "tool", fixture)
    before_requests = {a["id"] for a in obs()["activities"]}

    def settle_op(op_id):
        subprocess.check_call(["php", str(bundle / "public-seed.php"), "settle-op", "tool", str(op_id)])

    valid_repo_def = {
        "uris": ["https://apt.example.test/debian"],
        "suites": ["noble"],
        "components": ["main"],
        "architectures": ["amd64"],
        "signing_key": {
            "url": "https://apt.example.test/key.asc",
            "fingerprint": "A" * 40,
        },
    }

    # 1. Peer refusals & 404
    for name, method, path, body, src, cmd, status_exp, code_exp in [
        ("unknown_peer", "POST", "tools", {"node_id": target, "manager": "apt", "package": "ripgrep"}, "127.0.0.6", "tool:install", 403, "peer.identity_unknown"),
        ("inactive_peer", "POST", "tools", {"node_id": target, "manager": "apt", "package": "ripgrep"}, "127.0.0.5", "tool:install", 403, "peer.identity_unknown"),
        ("no_access_install", "POST", "tools", {"node_id": target, "manager": "apt", "package": "ripgrep"}, "127.0.0.3", "tool:install", 403, "node_access.required"),
        ("no_access_converge", "POST", f"nodes/{target}/tools/converge", {}, "127.0.0.3", "tool:converge", 403, "node_access.required"),
        ("missing_tool_update", "POST", "tools/999999/update", {}, "127.0.0.1", "tool:update", 404, "http.404"),
        ("missing_tool_remove", "DELETE", "tools/999999", None, "127.0.0.1", "tool:remove", 404, "http.404"),
        ("missing_node_converge", "POST", "nodes/999999/tools/converge", {}, "127.0.0.1", "tool:converge", 404, "http.404"),
    ]:
        before = obs()
        rid = str(uuid.uuid4())
        st, resp = http_req(method, path, body, req_id=rid, source=src)
        require((st, resp.get("error", {}).get("code")) == (status_exp, code_exp), f"{name}: got {st} {resp}")
        check_one_activity(before, obs(), cmd, code_exp, rid)
        results["probes"][name] = {"status": st, "code": code_exp}

    # 2. Validation & ToolOperationException domain refusal
    bad_repo_def = {**valid_repo_def, "uris": ["http://insecure.example.test/debian"]}
    for name, method, path, body, cmd, status_exp, code_exp in [
        ("repo_bad_def", "POST", "apt-repositories", {"node_id": target, "name": "extra", "definition": bad_repo_def}, "tool:apt-repository-add", 422, "validation.failed"),
        ("install_unknown_key", "POST", "tools", {"node_id": target, "manager": "apt", "package": "ripgrep", "bogus": 1}, "tool:install", 422, "validation.failed"),
        ("install_bad_pkg", "POST", "tools", {"node_id": target, "manager": "apt", "package": "bad pkg!"}, "tool:install", 422, "tool.package_invalid"),
        ("converge_empty_ids", "POST", f"nodes/{target}/tools/converge", {"tool_ids": []}, "tool:converge", 422, "validation.failed"),
    ]:
        before = obs()
        rid = str(uuid.uuid4())
        st, resp = http_req(method, path, body, req_id=rid)
        require((st, resp.get("error", {}).get("code")) == (status_exp, code_exp), f"{name}: got {st} {resp}")
        check_one_activity(before, obs(), cmd, code_exp, rid)
        results["probes"][name] = {"status": st, "code": code_exp}

    # 3. POST /api/v1/apt-repositories (HTTP + HTTP replay + MCP replay + conflict)
    repo_payload = {"node_id": target, "name": "orbit-extra", "definition": valid_repo_def}
    before = obs()
    rid = str(uuid.uuid4())
    st, resp = http_req("POST", "apt-repositories", repo_payload, key="tool-repo-add-1", req_id=rid)
    require(st == 202 and resp["data"]["kind"] == "tool.apt_repository_add", f"repo add failed: {st} {resp}")
    op_repo = resp["data"]
    check_one_activity(before, obs(), "tool:apt-repository-add", None, rid)

    before_rep = obs()
    st, rep = http_req("POST", "apt-repositories", repo_payload, key="tool-repo-add-1")
    require(st == 202 and rep["data"]["id"] == op_repo["id"], f"repo add HTTP replay mismatch: {st} {rep}")
    check_one_activity(before_rep, obs(), "tool:apt-repository-add")

    before_mcp = obs()
    is_err, mcp_rep = mcp_call("tool-apt-repository-add", {**repo_payload, "Idempotency-Key": "tool-repo-add-1"})
    require(not is_err and mcp_rep["operation"]["id"] == op_repo["id"], f"repo add MCP replay mismatch: {is_err} {mcp_rep}")
    check_one_activity(before_mcp, obs(), "tool:apt-repository-add")

    before_conf = obs()
    st, conf = http_req("POST", "apt-repositories", {**repo_payload, "name": "other-repo"}, key="tool-repo-add-1")
    require((st, conf.get("error", {}).get("code")) == (409, "operation.idempotency_conflict"), f"repo add conflict expected: {st} {conf}")
    check_one_activity(before_conf, obs(), "tool:apt-repository-add", "operation.idempotency_conflict")
    settle_op(op_repo["id"])

    # 4. POST /api/v1/tools (install ripgrep: HTTP + HTTP replay + MCP replay + conflict)
    install_payload = {"node_id": target, "manager": "apt", "package": "ripgrep"}
    before = obs()
    rid = str(uuid.uuid4())
    st, resp = http_req("POST", "tools", install_payload, key="tool-install-1", req_id=rid)
    require(st == 202 and resp["data"]["kind"] == "tool.install", f"tool install failed: {st} {resp}")
    op_install = resp["data"]
    check_one_activity(before, obs(), "tool:install", None, rid)

    before_rep = obs()
    st, rep = http_req("POST", "tools", install_payload, key="tool-install-1")
    require(st == 202 and rep["data"]["id"] == op_install["id"], f"tool install HTTP replay mismatch: {st} {rep}")
    check_one_activity(before_rep, obs(), "tool:install")

    before_mcp = obs()
    is_err, mcp_rep = mcp_call("tool-install", {**install_payload, "Idempotency-Key": "tool-install-1"})
    require(not is_err and mcp_rep["operation"]["id"] == op_install["id"], f"tool install MCP replay mismatch: {is_err} {mcp_rep}")
    check_one_activity(before_mcp, obs(), "tool:install")

    before_conf = obs()
    st, conf = http_req("POST", "tools", {**install_payload, "package": "fd-find"}, key="tool-install-1")
    require((st, conf.get("error", {}).get("code")) == (409, "operation.idempotency_conflict"), f"tool install conflict expected: {st} {conf}")
    check_one_activity(before_conf, obs(), "tool:install", "operation.idempotency_conflict")
    settle_op(op_install["id"])

    # 5. POST /api/v1/tools/{tool}/update (HTTP + HTTP replay + MCP replay + conflict)
    update_payload = {"desired_version": "1.7.1"}
    before = obs()
    rid = str(uuid.uuid4())
    st, resp = http_req("POST", f"tools/{tool_update}/update", update_payload, key="tool-update-1", req_id=rid)
    require(st == 202 and resp["data"]["kind"] == "tool.update", f"tool update failed: {st} {resp}")
    op_update = resp["data"]
    check_one_activity(before, obs(), "tool:update", None, rid)

    before_rep = obs()
    st, rep = http_req("POST", f"tools/{tool_update}/update", update_payload, key="tool-update-1")
    require(st == 202 and rep["data"]["id"] == op_update["id"], f"tool update HTTP replay mismatch: {st} {rep}")
    check_one_activity(before_rep, obs(), "tool:update")

    before_mcp = obs()
    is_err, mcp_rep = mcp_call("tool-update", {"tool": tool_update, **update_payload, "Idempotency-Key": "tool-update-1"})
    require(not is_err and mcp_rep["operation"]["id"] == op_update["id"], f"tool update MCP replay mismatch: {is_err} {mcp_rep}")
    check_one_activity(before_mcp, obs(), "tool:update")

    before_conf = obs()
    st, conf = http_req("POST", f"tools/{tool_update}/update", {"desired_version": "1.8.0"}, key="tool-update-1")
    require((st, conf.get("error", {}).get("code")) == (409, "operation.idempotency_conflict"), f"tool update conflict expected: {st} {conf}")
    check_one_activity(before_conf, obs(), "tool:update", "operation.idempotency_conflict")
    settle_op(op_update["id"])

    # 6. POST /api/v1/nodes/{node}/tools/converge (HTTP + HTTP replay + MCP replay + conflict)
    converge_payload = {"tool_ids": [tool_update]}
    before = obs()
    rid = str(uuid.uuid4())
    st, resp = http_req("POST", f"nodes/{target}/tools/converge", converge_payload, key="tool-converge-1", req_id=rid)
    require(st == 202 and resp["data"]["kind"] == "tool.converge", f"tool converge failed: {st} {resp}")
    op_converge = resp["data"]
    check_one_activity(before, obs(), "tool:converge", None, rid)

    before_rep = obs()
    st, rep = http_req("POST", f"nodes/{target}/tools/converge", converge_payload, key="tool-converge-1")
    require(st == 202 and rep["data"]["id"] == op_converge["id"], f"tool converge HTTP replay mismatch: {st} {rep}")
    check_one_activity(before_rep, obs(), "tool:converge")

    before_mcp = obs()
    is_err, mcp_rep = mcp_call("tool-converge", {"node": target, **converge_payload, "Idempotency-Key": "tool-converge-1"})
    require(not is_err and mcp_rep["operation"]["id"] == op_converge["id"], f"tool converge MCP replay mismatch: {is_err} {mcp_rep}")
    check_one_activity(before_mcp, obs(), "tool:converge")

    before_conf = obs()
    st, conf = http_req("POST", f"nodes/{target}/tools/converge", {}, key="tool-converge-1")
    require((st, conf.get("error", {}).get("code")) == (409, "operation.idempotency_conflict"), f"tool converge conflict expected: {st} {conf}")
    check_one_activity(before_conf, obs(), "tool:converge", "operation.idempotency_conflict")
    settle_op(op_converge["id"])

    # 7. DELETE /api/v1/tools/{tool} — relinquish (unowned, immediate succeeded + deleted-tool replay)
    before = obs()
    rid = str(uuid.uuid4())
    st, resp = http_req("DELETE", f"tools/{tool_relinquish}", None, key="tool-relinquish-1", req_id=rid)
    require(st == 202 and resp["data"]["kind"] == "tool.remove" and resp["data"]["status"] == "succeeded", f"tool relinquish failed: {st} {resp}")
    op_rel = resp["data"]
    check_one_activity(before, obs(), "tool:remove", None, rid)

    before_rep = obs()
    st, rep = http_req("DELETE", f"tools/{tool_relinquish}", None, key="tool-relinquish-1")
    require(st == 202 and rep["data"]["id"] == op_rel["id"], f"tool relinquish HTTP replay mismatch: {st} {rep}")
    check_one_activity(before_rep, obs(), "tool:remove")

    before_mcp = obs()
    is_err, mcp_rep = mcp_call("tool-remove", {"tool": tool_relinquish, "Idempotency-Key": "tool-relinquish-1"})
    require(not is_err and mcp_rep["operation"]["id"] == op_rel["id"], f"tool relinquish MCP replay mismatch: {is_err} {mcp_rep}")
    check_one_activity(before_mcp, obs(), "tool:remove")

    # 8. DELETE /api/v1/tools/{tool} — physical remove (owned, queued + HTTP replay + MCP replay)
    before = obs()
    rid = str(uuid.uuid4())
    st, resp = http_req("DELETE", f"tools/{tool_update}", None, key="tool-remove-1", req_id=rid)
    require(st == 202 and resp["data"]["kind"] == "tool.remove" and resp["data"]["status"] == "queued", f"tool remove failed: {st} {resp}")
    op_rem = resp["data"]
    check_one_activity(before, obs(), "tool:remove", None, rid)

    before_rep = obs()
    st, rep = http_req("DELETE", f"tools/{tool_update}", None, key="tool-remove-1")
    require(st == 202 and rep["data"]["id"] == op_rem["id"], f"tool remove HTTP replay mismatch: {st} {rep}")
    check_one_activity(before_rep, obs(), "tool:remove")

    before_mcp = obs()
    is_err, mcp_rep = mcp_call("tool-remove", {"tool": tool_update, "Idempotency-Key": "tool-remove-1"})
    require(not is_err and mcp_rep["operation"]["id"] == op_rem["id"], f"tool remove MCP replay mismatch: {is_err} {mcp_rep}")
    check_one_activity(before_mcp, obs(), "tool:remove")

    wait_outbox_drained(fixture)
    pre_outage_obs = obs()
    results["pre_outage_operations"] = [
        {"kind": o["kind"], "status": o["status"], "sequence": o["sequence"], "target_type": o["target_type"], "target_id": o["target_id"]}
        for o in pre_outage_obs["operations"]
    ]
    results["pre_outage_activities"] = [
        {"command": a["command"], "status": a["status"], "error_code": a["error_code"], "caller_node_id": a["caller_node_id"], "target_node_id": a["target_node_id"]}
        for a in pre_outage_obs["activities"]
    ]
    expected_operations = [("operation.created", op["id"], 1) for op in pre_outage_obs["operations"]]
    expected_operations.append(("operation.updated", op_rel["id"], 2))
    results["reverb_frames"] = wait_request_frames(fixture, before_requests, pre_outage_obs, expected_operations)

    # 9. Rust-down 503 + 1 Activity, and switchback to PHP
    if owner == "rust":
        stop_rust_listener(fixture)
        before_down = obs()
        rid_down = str(uuid.uuid4())
        st, down = http_req("POST", f"nodes/{target2}/tools/converge", {}, req_id=rid_down)
        require((st, down.get("error", {}).get("code")) == (503, "tool.gateway_unavailable"), f"Expected 503 when Rust down, got {st} {down}")
        after_down = obs()
        check_one_activity(before_down, after_down, "tool:converge", "tool.gateway_unavailable", rid_down)
        require(len(after_down["operations"]) == len(before_down["operations"]), "503 created an Operation")
        results["rust_down_503"] = True

        switchback_php(fixture)
        before_sb = obs()
        st, sb_rep = http_req("POST", "tools", install_payload, key="tool-install-1")
        require(st == 202 and sb_rep["data"]["id"] == op_install["id"], f"Switchback replay mismatch: {st} {sb_rep}")
        check_one_activity(before_sb, obs(), "tool:install")

        before_fresh = obs()
        rid_fresh = str(uuid.uuid4())
        st, fresh = http_req("POST", f"nodes/{target2}/tools/converge", {}, key="tool-converge-switchback", req_id=rid_fresh)
        require(st == 202 and fresh["data"]["kind"] == "tool.converge", f"Switchback fresh write failed: {st} {fresh}")
        check_one_activity(before_fresh, obs(), "tool:converge", None, rid_fresh)
        results["switchback_to_php"] = True

    print(json.dumps(results, sort_keys=True))


def normalize_frames(frames):
    out = []
    for frame in frames:
        ev = frame.get("type")
        data = frame.get("data", {})
        if ev in ("activity.created", "activity.updated"):
            out.append((ev, data.get("command"), data.get("status"), data.get("error_code"), data.get("caller_node_id"), data.get("target_node_id")))
        elif ev in ("operation.created", "operation.updated"):
            out.append((ev, data.get("kind"), data.get("status"), data.get("sequence"), data.get("target_type"), data.get("target_id")))
        elif ev == "node.updated":
            roles = sorted((a["role"], a["status"]) for a in data.get("assignments", []))
            out.append((ev, data.get("id"), roles))
    return out


def compare(suite, php_path, rust_path):
    php = json.loads(Path(php_path).read_text())
    rust = json.loads(Path(rust_path).read_text())

    require(php["probes"] == rust["probes"], f"Probes differ: php={php['probes']} rust={rust['probes']}")
    require(
        php["pre_outage_operations"] == rust["pre_outage_operations"],
        f"Operations differ:\nPHP: {php['pre_outage_operations']}\nRUST: {rust['pre_outage_operations']}",
    )
    require(
        php["pre_outage_activities"] == rust["pre_outage_activities"],
        f"Activities differ:\nPHP: {php['pre_outage_activities']}\nRUST: {rust['pre_outage_activities']}",
    )
    require(
        php["caddies"] == rust["caddies"],
        f"Caddy output is NOT byte-identical!\nPHP keys: {list(php['caddies'])}\nRUST keys: {list(rust['caddies'])}",
    )
    require(rust.get("rust_down_503") is True, "Rust down 503 not verified")
    require(rust.get("switchback_to_php") is True, "Switchback to PHP not verified")

    php_frames = normalize_frames(php["reverb_frames"])
    rust_frames = normalize_frames(rust["reverb_frames"])
    require(len(php_frames) > 0, "No Reverb frames captured on PHP leg")
    # Compare exact counts & normalized frame multisets per event category, plus exact order for operations and node.updated.
    php_ops = [f for f in php_frames if f[0].startswith("operation.")]
    rust_ops = [f for f in rust_frames if f[0].startswith("operation.")]
    require(php_ops == rust_ops, f"Operation Reverb frames differ:\nPHP: {php_ops}\nRUST: {rust_ops}")
    php_nodes = [f for f in php_frames if f[0] == "node.updated"]
    rust_nodes = [f for f in rust_frames if f[0] == "node.updated"]
    require(php_nodes == rust_nodes, f"NodeUpdated Reverb frames differ:\nPHP: {php_nodes}\nRUST: {rust_nodes}")
    act_key = lambda row: tuple("" if v is None else str(v) for v in row)
    php_acts = sorted((f for f in php_frames if f[0].startswith("activity.")), key=act_key)
    rust_acts = sorted((f for f in rust_frames if f[0].startswith("activity.")), key=act_key)
    require(php_acts == rust_acts, f"Activity Reverb frames differ:\nPHP: {php_acts}\nRUST: {rust_acts}")

    print(
        json.dumps(
            {
                "suite": suite,
                "paired": True,
                "reverb_parity": True,
                "caddy_byte_identical": True,
                "extension_sites_kept": True,
                "rust_down_503": True,
                "switchback_to_php": True,
                "operations": len(rust["pre_outage_operations"]),
                "activities": len(rust["pre_outage_activities"]),
                "reverb_frames": len(rust_frames),
            },
            sort_keys=True,
            separators=(",", ":"),
        )
    )


def main():
    cmd = sys.argv[1]
    if cmd == "family":
        print(FAMILIES[sys.argv[2]])
    elif cmd == "run":
        suite, bundle, fixture = sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4])
        if suite == "node_roles":
            run_node_roles(bundle, fixture)
        elif suite == "cluster_router":
            run_cluster_router(bundle, fixture)
        elif suite == "fleet":
            run_fleet(bundle, fixture)
        elif suite == "fleet_peer_dns":
            run_fleet_peer_dns(bundle, fixture)
        elif suite == "tool":
            run_tool(bundle, fixture)
        else:
            raise SystemExit(f"Unknown suite: {suite}")
    elif cmd == "compare":
        compare(sys.argv[2], sys.argv[3], sys.argv[4])
    else:
        raise SystemExit(2)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
from collections import Counter
import json
import pathlib
import re
import sqlite3
import subprocess
import sys
import uuid

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
from relay_cases import check_changed_retry, check_rejections

mode, root_str, addr, owner = sys.argv[1:5]
root = pathlib.Path(root_str)
fixture = json.loads((root / "renew-fixture.json").read_text())
db = sqlite3.connect("/home/orbit/.orbit/gateway.sqlite")


def http_req(method, path, payload=None, headers=None, source_ip=None):
    req_id = str(uuid.uuid4())
    cmd = [
        "curl",
        "--noproxy",
        "*",
        "-sS",
        "--max-time",
        "12",
        "-X",
        method,
        "-H",
        "Accept: application/json",
        "-H",
        f"X-Orbit-Request-Id: {req_id}",
        "-w",
        "\n%{http_code}",
    ]
    if source_ip:
        cmd.extend(["--interface", source_ip])
    if headers:
        for k, v in headers.items():
            cmd.extend(["-H", f"{k}: {v}"])
    if payload is not None:
        cmd.extend(["-H", "Content-Type: application/json", "--data", json.dumps(payload)])
    cmd.append(f"http://{addr}:18080{path}")
    out = subprocess.check_output(cmd, text=True)
    body, code = out.rsplit("\n", 1)
    return int(code), json.loads(body) if body.strip() else None, req_id


def mcp_call(tool, arguments):
    status, data, req_id = http_req(
        "POST",
        "/mcp",
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": tool, "arguments": arguments},
        },
        {"Accept": "application/json, text/event-stream"},
    )
    assert status == 200, (mode, owner, tool, status, data)
    result = data["result"]
    assert not result.get("isError"), (mode, owner, tool, result)
    return json.loads(result["content"][0]["text"]), req_id


def op_row(op_id):
    row = db.execute(
        "select kind, target_type, target_id, node_id, input, state, lock_key, triggered_by, request_id from operations where id = ?",
        (op_id,),
    ).fetchone()
    assert row is not None, f"missing operation {op_id}"
    return {
        "kind": row[0],
        "target_type": row[1],
        "target_id": row[2],
        "node_id": row[3],
        "input": json.loads(row[4]),
        "state": json.loads(row[5]) if row[5] else None,
        "lock_key": row[6],
        "triggered_by": row[7],
        "request_id": row[8],
    }


def normalize(val):
    if isinstance(val, dict):
        out = {}
        for k, v in val.items():
            if k in ("conn_environment_id", "instance_id"):
                out[k] = f"<{k}>"
            else:
                out[k] = normalize(v)
        return out
    if isinstance(val, list):
        return [normalize(x) for x in val]
    if isinstance(val, str):
        val = re.sub(r"instance-\d+", "instance-<ID>", val)
        val = re.sub(r"env-rn-(?:http|mcp)-(?:php|rust)", "env-rn-<CASE>", val)
        val = re.sub(r":394[1-6]\b", ":<T3_PORT>", val)
        val = re.sub(r"operation:\d+", "operation:<ID>", val)
        return val
    return val


def verify_peer_and_validation(leg):
    target_env = fixture[f"{leg}_http"]["environment_id"]
    path = f"/api/v1/conn/environments/{target_env}/renew"
    if leg == "rust":
        check_rejections(addr, db, path, r"Orbit\Extensions\Conn\Models\ConnEnvironment", *db.execute("select id, node_id from conn_environments where environment_id=?", (target_env,)).fetchone())
    out = {}

    st, data, _ = http_req("POST", path, {}, {"Idempotency-Key": f"unk-{leg}"}, source_ip="10.45.0.242")
    assert st == 403 and data["error"]["code"] == "peer.identity_unknown", (leg, "unk", st, data)
    out["unknown_peer"] = [st, data["error"]["code"]]

    st, data, _ = http_req("POST", path, {}, {"Idempotency-Key": f"unauth-{leg}"}, source_ip="10.45.0.241")
    assert st == 403 and data["error"]["code"] == "node_access.required", (leg, "unauth", st, data)
    out["unauth_peer"] = [st, data["error"]["code"]]

    st, data, _ = http_req("POST", "/api/v1/conn/environments/env-missing-999999/renew", {})
    assert st == 404 and data["error"]["code"] == "http.404", (leg, "missing", st, data)
    out["missing"] = [st, data["error"]["code"]]

    host_env = fixture["host_env"]["environment_id"]
    st, data, _ = http_req("POST", f"/api/v1/conn/environments/{host_env}/renew", {})
    assert st == 409 and data["error"]["code"] == "conn.environment_not_instance", (leg, "host", st, data)
    out["not_instance"] = [st, data["error"]["code"]]

    inact_env = fixture["inactive"]["environment_id"]
    st, data, _ = http_req("POST", f"/api/v1/conn/environments/{inact_env}/renew", {})
    assert st == 409 and data["error"]["code"] == "instance.lifecycle_not_active", (leg, "inactive", st, data)
    out["inactive"] = [st, data["error"]["code"]]

    return out


if mode == "capture":
    capture = root / owner
    cases = {"validation": verify_peer_and_validation(owner)}

    # 1. HTTP renew on conn-server clone + same-owner replay + target_busy refusal
    hc = fixture[f"{owner}_http"]
    hkey = f"rn-http-{owner}-{uuid.uuid4().hex[:8]}"
    st, data, _ = http_req("POST", f"/api/v1/conn/environments/{hc['environment_id']}/renew", {}, {"Idempotency-Key": hkey})
    assert st == 202, (owner, "http", st, data)
    op_http = data["data"]["id"]
    st2, data2, _ = http_req("POST", f"/api/v1/conn/environments/{hc['environment_id']}/renew", {}, {"Idempotency-Key": hkey})
    assert st2 == 202 and data2["data"]["id"] == op_http, (owner, "http-replay", st2, data2)
    check_changed_retry(addr, db, f"/api/v1/conn/environments/{hc['environment_id']}/renew", hkey, op_http, b'{"value":')
    st_busy, busy_data, _ = http_req("POST", f"/api/v1/conn/environments/{hc['environment_id']}/renew", {}, {"Idempotency-Key": f"rn-busy-{owner}-{uuid.uuid4().hex[:8]}"})
    assert st_busy == 409 and busy_data["error"]["code"] == "operation.target_busy", (owner, "busy", st_busy, busy_data)
    cases["http"] = {"op": op_http, "key": hkey, "environment_id": hc["environment_id"], "env_db_id": hc["env_db_id"]}

    # 2. MCP conn-environment-renew on t3-server clone
    mc = fixture[f"{owner}_mcp"]
    mkey = f"rn-mcp-{owner}-{uuid.uuid4().hex[:8]}"
    mdata, _ = mcp_call("conn-environment-renew", {"environment": mc["environment_id"], "Idempotency-Key": mkey})
    op_mcp = (mdata.get("operation") or mdata["data"])["id"]
    cases["mcp"] = {"op": op_mcp, "key": mkey, "environment_id": mc["environment_id"], "env_db_id": mc["env_db_id"]}

    # 3. Cross-owner PHP -> Rust replay + key reuse conflict
    if owner == "rust":
        php_cases = json.loads((root / "php" / "cases.json").read_text())
        pc = php_cases["http"]
        st, rdata, _ = http_req("POST", f"/api/v1/conn/environments/{pc['environment_id']}/renew", {}, {"Idempotency-Key": pc["key"]})
        assert st == 202 and rdata["data"]["id"] == pc["op"], ("php->rust replay", st, rdata)
        # Same key against a different environment -> 409 operation.idempotency_conflict
        st_c, cerr, _ = http_req("POST", f"/api/v1/conn/environments/{hc['environment_id']}/renew", {}, {"Idempotency-Key": pc["key"]})
        assert st_c == 409 and cerr["error"]["code"] == "operation.idempotency_conflict", ("php->rust conflict", st_c, cerr)
        print("conn-renew-two-owners-php-to-rust=matched")

    (capture / "cases.json").write_text(json.dumps(cases))

elif mode == "outage":
    sb = fixture["switchback"]
    st, data, req_id = http_req("POST", f"/api/v1/conn/environments/{sb['environment_id']}/renew", {}, {"Idempotency-Key": f"outage-{uuid.uuid4().hex[:8]}"})
    assert st == 503 and data["error"]["code"] == "conn.gateway_unavailable", (st, data)
    count = db.execute("select count(*) from activity_log where request_id = ? and error_code = ?", (req_id, "conn.gateway_unavailable")).fetchone()[0]
    assert count == 1, (req_id, count)
    print("conn-renew-backend-outage=matched")

elif mode == "switchback":
    rust_cases = json.loads((root / "rust" / "cases.json").read_text())
    rc = rust_cases["http"]
    st, rdata, _ = http_req("POST", f"/api/v1/conn/environments/{rc['environment_id']}/renew", {}, {"Idempotency-Key": rc["key"]})
    assert st == 202 and rdata["data"]["id"] == rc["op"], ("rust->php replay", st, rdata)

    sb = fixture["switchback"]
    st, fresh, _ = http_req("POST", f"/api/v1/conn/environments/{sb['environment_id']}/renew", {}, {"Idempotency-Key": f"sb-{uuid.uuid4().hex[:8]}"})
    assert st == 202, ("switchback fresh php renew", st, fresh)
    print("conn-renew-switchback=matched")

elif mode == "compare":
    php_cases = json.loads((root / "php" / "cases.json").read_text())
    rust_cases = json.loads((root / "rust" / "cases.json").read_text())
    assert php_cases["validation"] == rust_cases["validation"], ("validation", php_cases["validation"], rust_cases["validation"])
    print("conn-renew-peer-and-validation=matched")

    for key in ("http", "mcp"):
        pr = op_row(php_cases[key]["op"])
        rr = op_row(rust_cases[key]["op"])
        assert pr["kind"] == rr["kind"] == "conn.environment_renew"
        assert pr["target_type"] == rr["target_type"] == "conn_environment"
        assert pr["node_id"] == rr["node_id"], (key, "node_id", pr["node_id"], rr["node_id"])
        assert pr["triggered_by"] == rr["triggered_by"] == "operator"
        assert pr["request_id"] is None and rr["request_id"] is None, (key, "request_id", pr["request_id"], rr["request_id"])
        assert pr["lock_key"] == f"conn_environment:{php_cases[key]['env_db_id']}"
        assert rr["lock_key"] == f"conn_environment:{rust_cases[key]['env_db_id']}"
        assert normalize(pr["input"]) == normalize(rr["input"]), (key, "input", normalize(pr["input"]), normalize(rr["input"]))
        # Verify swamp_start workflow name matches
        assert (pr["state"] or {}).get("swamp_start", {}).get("workflow") == "operation-conn-environment-renew", (key, "php state", pr["state"])
        assert (rr["state"] or {}).get("swamp_start", {}).get("workflow") == "operation-conn-environment-renew", (key, "rust state", rr["state"])
    print("conn-renew-payload-parity=matched")

    notices = Counter()
    for line in (root / "publishers").read_text().splitlines():
        _, runtime, notice = line.split(" ", 2)
        notices[runtime, *json.loads(notice)] += 1
    for event in ("activity.created", "activity.updated", "operation.created"):
        php_count = sum(v for (rt, ch, ev, _, _), v in notices.items() if rt == "php" and ch == "orbit" and ev == event)
        rust_count = sum(v for (rt, ch, ev, _, _), v in notices.items() if rt == "rust" and ch == "orbit" and ev == event)
        assert php_count > 0 and rust_count > 0, (event, php_count, rust_count, notices)
    php_upd = sum(v for (rt, ch, ev, _, _), v in notices.items() if rt == "php" and ch == "orbit" and ev == "operation.updated")
    rust_upd = sum(v for (rt, ch, ev, _, _), v in notices.items() if rt == "rust" and ch == "orbit" and ev == "operation.updated")
    assert php_upd == rust_upd, ("operation.updated", php_upd, rust_upd)
    print("conn-renew-reverb-parity=matched")

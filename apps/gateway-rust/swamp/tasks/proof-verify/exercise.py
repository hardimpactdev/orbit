#!/usr/bin/env python3
"""Paired PHP vs Rust admission proof for POST /api/v1/proof/verify."""

import collections
import http.client
import json
from pathlib import Path
import secrets
import sqlite3
import subprocess
import sys
from uuid import uuid4

capture = Path(sys.argv[1])
address = sys.argv[2]
phase = sys.argv[3]

root = Path("/home/orbit/orbit")
php_bin = "/opt/orbit-runtime/current/php/8.5/bin/php"
db_path = "/home/orbit/.orbit/gateway.sqlite"
setup_script = root / "apps/gateway-rust/swamp/tasks/proof-verify/setup.php"
fixture_file = capture / "proof-verify-fixture.json"


def http_req(
    method: str,
    path: str,
    body: str = "",
    *,
    source_ip: str | None = None,
    request_id: str | None = None,
    key: str | None = None,
) -> tuple[int, dict, dict]:
    headers = {"Accept": "application/json"}
    if body != "":
        headers["Content-Type"] = "application/json"
    if request_id:
        headers["X-Orbit-Request-Id"] = request_id
    if key is not None:
        headers["Idempotency-Key"] = key
    conn = http.client.HTTPConnection(
        address, 18080, timeout=30,
        source_address=(source_ip, 0) if source_ip else None,
    )
    try:
        conn.request(method, path, body=body.encode() if body != "" else None, headers=headers)
        resp = conn.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        hdrs = {k.lower(): v for k, v in resp.getheaders()}
        return resp.status, (json.loads(raw) if raw.strip() else {}), hdrs
    finally:
        conn.close()


def mcp_call(tool: str, arguments: dict) -> dict:
    payload = json.dumps({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": tool, "arguments": arguments},
    })
    status, body, _ = http_req("POST", "/mcp", payload)
    assert status == 200, (tool, status, body)
    result = body["result"]
    assert not result.get("isError"), (tool, result)
    text = "".join(item.get("text", "") for item in result.get("content", []))
    return json.loads(text)


def normalize_op(op: dict, *, group_id: int, leg_name: str, slug: str) -> dict:
    out = dict(op)
    for k in ("id", "target_id", "created_at", "updated_at", "started_at", "finished_at"):
        if k in out and out[k] is not None:
            out[k] = "norm"
    if isinstance(out.get("input"), dict):
        inp = dict(out["input"])
        inst_id = inp.get("instance_id")
        if isinstance(inp.get("container"), dict):
            ct = dict(inp["container"])
            ct["bridge_admitted_at"] = 0
            inp["container"] = ct
        text = json.dumps(inp)
        text = text.replace(f"pv-{leg_name}-{slug}", f"pv-leg-{slug}")
        text = text.replace("10.253.1.231", "10.253.1.230").replace("10.253.1.232", "10.253.1.230")
        text = text.replace("3971", "3970").replace("3972", "3970")
        if isinstance(inst_id, int):
            text = text.replace(f"instance-{inst_id}", "instance-0")
            text = text.replace(f"/{inst_id}.git", "/0.git")
            text = text.replace(f"ORBIT_INSTANCE_ID={inst_id}", "ORBIT_INSTANCE_ID=0")
            text = text.replace(f"Orbit Instance {inst_id}", "Orbit Instance 0")
            text = text.replace(f"\"instance_id\": {inst_id}", "\"instance_id\": 0")
        text = text.replace(f"\"group_id\": {group_id}", "\"group_id\": 0")
        out["input"] = json.loads(text)
    return out


def do_setup() -> None:
    slug = secrets.token_hex(4)
    proc = subprocess.run(
        ["runuser", "-u", "orbit", "--", php_bin, str(setup_script), slug],
        cwd="/home/orbit/orbit/apps/gateway",
        text=True,
        capture_output=True,
        check=True,
    )
    fixture = json.loads(proc.stdout)
    fixture_file.write_text(json.dumps(fixture, indent=2))
    for ip in (fixture["ungranted_peer_ip"], fixture["unknown_peer_ip"]):
        subprocess.run(["ip", "address", "add", ip + "/32", "dev", "lo"], check=True, capture_output=True)


def do_cleanup() -> None:
    if not fixture_file.exists():
        return
    fixture = json.loads(fixture_file.read_text())
    for ip in (fixture.get("ungranted_peer_ip"), fixture.get("unknown_peer_ip")):
        if ip:
            subprocess.run(["ip", "address", "del", ip + "/32", "dev", "lo"], check=False, capture_output=True)
    subprocess.run(
        ["runuser", "-u", "orbit", "--", php_bin, str(setup_script), "cleanup"],
        cwd="/home/orbit/orbit/apps/gateway",
        input=json.dumps(fixture),
        text=True,
        capture_output=True,
        check=False,
    )


def run_leg(leg_name: str) -> None:
    fixture = json.loads(fixture_file.read_text())
    leg = fixture["legs"][leg_name]
    group = leg["group"]
    no_copy = leg["no_copy_group"]
    wrong_proj = leg["wrong_project_group"]

    # 1. Peer & validation refusals
    s, b, _ = http_req("POST", "/api/v1/proof/verify", json.dumps({"command": "firewall:allow", "group": group}), source_ip=fixture["unknown_peer_ip"], key=f"pv-unk-{leg_name}")
    assert s == 403 and b["error"]["code"] == "peer.identity_unknown", (leg_name, s, b)
    s, b, _ = http_req("POST", "/api/v1/proof/verify", json.dumps({"command": "firewall:allow", "group": group}), source_ip=fixture["ungranted_peer_ip"], key=f"pv-ung-{leg_name}")
    assert s == 403 and b["error"]["code"] == "node_access.required", (leg_name, s, b)
    s, b, _ = http_req("POST", "/api/v1/proof/verify", json.dumps({"command": "firewall:allow", "group": group}))
    assert s == 422 and b["error"]["code"] == "validation.failed", (leg_name, s, b)
    s, b, _ = http_req("POST", "/api/v1/proof/verify", json.dumps({"command": "bad"}), key=f"pv-bad-{leg_name}")
    assert s == 422 and b["error"]["code"] == "validation.failed", (leg_name, s, b)
    s, b, _ = http_req("POST", "/api/v1/proof/verify", json.dumps({"command": "firewall:allow"}), key=f"pv-nogrp-{leg_name}")
    assert s == 422 and b["error"]["code"] == "proof.group_required", (leg_name, s, b)
    s, b, _ = http_req("POST", "/api/v1/proof/verify", json.dumps({"command": "firewall:allow", "group": no_copy}), key=f"pv-nocopy-{leg_name}")
    assert s == 409 and b["error"]["code"] == "tasks.no_workspace", (leg_name, s, b)
    s, b, _ = http_req("POST", "/api/v1/proof/verify", json.dumps({"command": "firewall:allow", "group": wrong_proj}), key=f"pv-wrong-{leg_name}")
    assert s == 409 and b["error"]["code"] == "proof.wrong_project", (leg_name, s, b)

    # 2. Valid admission + HTTP replay + conflict + MCP replay
    req_id = str(uuid4())
    key = f"pv-{fixture['slug']}-{leg_name}"
    payload = json.dumps({"command": "firewall:allow", "group": group})
    s, b_ok, _ = http_req("POST", "/api/v1/proof/verify", payload, request_id=req_id, key=key)
    assert s == 202 and b_ok["data"]["kind"] == "proof.verify", (leg_name, s, b_ok)
    op_id = b_ok["data"]["id"]

    s, b_rep, _ = http_req("POST", "/api/v1/proof/verify", payload, key=key)
    assert s == 202 and b_rep["data"]["id"] == op_id, (leg_name, s, b_rep)
    s, b_conf, _ = http_req("POST", "/api/v1/proof/verify", json.dumps({"command": "firewall:deny", "group": group}), key=key)
    assert s == 409 and b_conf["error"]["code"] == "operation.idempotency_conflict", (leg_name, s, b_conf)

    mcp_res = mcp_call("proof", {"command": "firewall:allow", "group": group, "Idempotency-Key": key})
    assert mcp_res["operation"]["id"] == op_id, (leg_name, mcp_res)

    (capture / leg_name / "identity.json").write_text(json.dumps({
        "req_id": req_id,
        "op_id": op_id,
        "body": normalize_op(b_ok["data"], group_id=group, leg_name=leg_name, slug=fixture["slug"]),
    }, indent=2))
    print(f"proof-verify-{leg_name}=ok op={op_id}", flush=True)


def collect_frames(directory: Path):
    identity = json.loads((directory / "identity.json").read_text())
    publishers = collections.Counter()
    if directory.name == "rust":
        publishers.update(
            tuple(json.loads(line)) for line in (capture / "rust-publishers").read_text().splitlines()
        )
    act_frames = []
    op_frames = []
    for line in (directory / "frames.jsonl").read_text().splitlines():
        frame = json.loads(line)
        event = frame["event"]
        payload = json.loads(frame["data"])
        data = payload["data"]
        is_act = event.startswith("activity.") and data.get("request_id") == identity["req_id"]
        is_op = event == "operation.created" and payload["id"] == identity["op_id"]
        if not (is_act or is_op):
            continue
        assert frame["channel"] == "private-orbit", frame
        if directory.name == "rust":
            pub_key = ("orbit", event, payload["id"], data.get("sequence"))
            assert publishers[pub_key] > 0, (pub_key, publishers)
            publishers[pub_key] -= 1
        norm = dict(payload)
        norm_data = dict(data)
        if is_act:
            norm_data.update(
                id=0, request_id="req", occurred_at="ts",
                duration_ms=None if norm_data.get("duration_ms") is None else 0,
            )
            norm.update(id=0, at="ts", data=norm_data)
            act_frames.append((event, norm))
        else:
            norm_data.update(id=0, target_id=0)
            norm.update(id=0, at="ts", data=norm_data)
            op_frames.append((event, norm))
    assert collections.Counter(e for e, _ in act_frames) == {"activity.created": 1, "activity.updated": 1}, (directory.name, act_frames)
    assert len(op_frames) == 1, (directory.name, op_frames)
    return act_frames, op_frames


def do_compare() -> None:
    php_id = json.loads((capture / "php" / "identity.json").read_text())
    rust_id = json.loads((capture / "rust" / "identity.json").read_text())
    assert php_id["body"] == rust_id["body"], ("proof.verify body mismatch", php_id["body"], rust_id["body"])
    php_act, php_op = collect_frames(capture / "php")
    rust_act, rust_op = collect_frames(capture / "rust")
    assert php_act == rust_act, ("Reverb activity mismatch", php_act, rust_act)
    assert php_op == rust_op, ("Reverb operation mismatch", php_op, rust_op)
    print("proof-verify-reverb=matched", flush=True)


def do_outage() -> None:
    fixture = json.loads(fixture_file.read_text())
    group = fixture["switchback_group"]
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    before = db.execute("select count(*) from activity_log where command='proof'").fetchone()[0]
    ops_before = db.execute("select count(*) from operations where target_type='task_group' and target_id=?", (group,)).fetchone()[0]
    s, b, _ = http_req("POST", "/api/v1/proof/verify", json.dumps({"command": "firewall:allow", "group": group}), key=f"pv-outage-{fixture['slug']}")
    assert s == 503 and b["error"]["code"] == "proof.gateway_unavailable", (s, b)
    after = db.execute("select count(*) from activity_log where command='proof'").fetchone()[0]
    ops_after = db.execute("select count(*) from operations where target_type='task_group' and target_id=?", (group,)).fetchone()[0]
    db.close()
    assert after == before + 1, f"Expected +1 Activity on outage, got {after - before}"
    assert ops_after == ops_before, f"Expected 0 Operations on outage, got {ops_after - ops_before}"


def do_switchback() -> None:
    fixture = json.loads(fixture_file.read_text())
    group = fixture["switchback_group"]
    s, b, _ = http_req("POST", "/api/v1/proof/verify", json.dumps({"command": "firewall:allow", "group": group}), key=f"pv-switch-{fixture['slug']}")
    assert s == 202 and b["data"]["kind"] == "proof.verify", (s, b)


if phase == "setup":
    do_setup()
elif phase == "cleanup":
    do_cleanup()
elif phase in ("php", "rust"):
    run_leg(phase)
elif phase == "compare":
    do_compare()
elif phase == "outage":
    do_outage()
elif phase == "switchback":
    do_switchback()
else:
    raise SystemExit(f"unknown phase: {phase}")

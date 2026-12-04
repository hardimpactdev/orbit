#!/usr/bin/env python3
"""Paired PHP vs Rust admission proof for task:pr-ready, task:pr-merge, and task:dependency-merge."""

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
setup_script = root / "apps/gateway-rust/swamp/tasks/pr/admission/setup.php"
fixture_file = capture / "tasks-pr-fixture.json"
HEAD = "b" * 40


def http_req(
    method: str,
    path: str,
    body: str = "",
    *,
    source_ip: str | None = None,
    request_id: str | None = None,
    key: str | None = None,
    extra_headers: dict[str, str] | None = None,
) -> tuple[int, dict, dict]:
    headers = {"Accept": "application/json"}
    if body != "":
        headers["Content-Type"] = "application/json"
    if request_id:
        headers["X-Orbit-Request-Id"] = request_id
    if key is not None:
        headers["Idempotency-Key"] = key
    if extra_headers:
        headers.update(extra_headers)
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


def normalize_op(op: dict) -> dict:
    out = dict(op)
    for k in ("id", "target_id", "created_at", "updated_at", "started_at", "finished_at"):
        if k in out and out[k] is not None:
            out[k] = "norm"
    if "request_id" in out and out["request_id"] is not None:
        out["request_id"] = "req"
    if "idempotency_key" in out and out["idempotency_key"] is not None:
        out["idempotency_key"] = "key"
    if isinstance(out.get("input"), dict):
        inp = dict(out["input"])
        if "group_id" in inp:
            inp["group_id"] = 0
        if isinstance(inp.get("execution_secrets"), dict):
            sec = dict(inp["execution_secrets"])
            if isinstance(sec.get("write_token"), dict):
                wt = dict(sec["write_token"])
                wt["key"] = "token"
                sec["write_token"] = wt
            inp["execution_secrets"] = sec
        out["input"] = inp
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
    ready_group = leg["ready_group"]
    child_task = leg["child_task"]
    merge_group = leg["merge_group"]
    copy_group = leg["copy_group"]

    # 1. Peer & level & validation refusals
    s, b, _ = http_req("POST", f"/api/v1/tasks/{ready_group}/pr-ready", json.dumps({"head_sha": HEAD, "mode": "manual"}), source_ip=fixture["unknown_peer_ip"], key=f"unk-{leg_name}")
    assert s == 403 and b["error"]["code"] == "peer.identity_unknown", (leg_name, s, b)
    s, b, _ = http_req("POST", f"/api/v1/tasks/{ready_group}/pr-ready", json.dumps({"head_sha": HEAD, "mode": "manual"}), source_ip=fixture["ungranted_peer_ip"], key=f"ung-{leg_name}")
    assert s == 403 and b["error"]["code"] == "node_access.required", (leg_name, s, b)
    s, b, _ = http_req("POST", f"/api/v1/tasks/{child_task}/pr-ready", json.dumps({"head_sha": HEAD, "mode": "manual"}), key=f"lvl-{leg_name}")
    assert s == 409 and b["error"]["code"] == "task.level_invalid", (leg_name, s, b)
    s, b, _ = http_req("POST", f"/api/v1/tasks/{ready_group}/pr-ready", json.dumps({"head_sha": HEAD, "mode": "manual"}))
    assert s == 422 and b["error"]["code"] == "validation.failed", (leg_name, s, b)
    s, b, _ = http_req("POST", f"/api/v1/tasks/{ready_group}/pr-ready", json.dumps({"head_sha": HEAD, "mode": "invalid"}), key=f"badmode-{leg_name}")
    assert s == 422 and b["error"]["code"] == "validation.failed", (leg_name, s, b)

    # 2. pr-ready admission + HTTP replay + idempotency conflict + MCP replay
    ready_req = str(uuid4())
    ready_key = f"pr-ready-{fixture['slug']}-{leg_name}"
    ready_payload = json.dumps({"head_sha": HEAD, "mode": "manual"})
    s, b_ready, _ = http_req("POST", f"/api/v1/tasks/{ready_group}/pr-ready", ready_payload, request_id=ready_req, key=ready_key)
    assert s == 202, (leg_name, s, b_ready)
    ready_op_id = b_ready["data"]["id"]

    s, b_replay, _ = http_req("POST", f"/api/v1/tasks/{ready_group}/pr-ready", ready_payload, key=ready_key)
    assert s == 202 and b_replay["data"]["id"] == ready_op_id, (leg_name, s, b_replay)
    s, b_conflict, _ = http_req("POST", f"/api/v1/tasks/{ready_group}/pr-ready", json.dumps({"head_sha": HEAD, "mode": "automatic"}), key=ready_key)
    assert s == 409 and b_conflict["error"]["code"] == "operation.idempotency_conflict", (leg_name, s, b_conflict)

    mcp_ready = mcp_call("task-pr-ready", {"task": str(ready_group), "head_sha": HEAD, "mode": "manual", "Idempotency-Key": ready_key})
    assert mcp_ready["operation"]["id"] == ready_op_id, (leg_name, mcp_ready)

    # 3. pr-merge copy-group no-merge refusal BEFORE GitHub read, then valid pr-merge + MCP replay
    s, b_nomerge, _ = http_req("POST", f"/api/v1/tasks/{copy_group}/pr-merge", json.dumps({"head_sha": HEAD}), key=f"nomerge-{leg_name}")
    assert s == 409 and b_nomerge["error"]["code"] == "tasks.copy_pr_no_merge", (leg_name, s, b_nomerge)

    merge_req = str(uuid4())
    merge_key = f"pr-merge-{fixture['slug']}-{leg_name}"
    s, b_merge, _ = http_req("POST", f"/api/v1/tasks/{merge_group}/pr-merge", json.dumps({"head_sha": HEAD}), request_id=merge_req, key=merge_key)
    assert s == 202, (leg_name, s, b_merge)
    merge_op_id = b_merge["data"]["id"]

    mcp_merge = mcp_call("task-pr-merge", {"task": str(merge_group), "head_sha": HEAD, "Idempotency-Key": merge_key})
    assert mcp_merge["operation"]["id"] == merge_op_id, (leg_name, mcp_merge)

    # 4. dependency-merge: non-services peer 403 (default services_node_id is unset) + missing key 422
    s, b_dep_key, _ = http_req("POST", f"/api/v1/tasks/{merge_group}/dependency-merge", json.dumps({"publish_operation_id": 1, "head_sha": HEAD}))
    assert s == 422 and b_dep_key["error"]["code"] == "validation.failed", (leg_name, s, b_dep_key)
    s, b_dep_forb, _ = http_req("POST", f"/api/v1/tasks/{merge_group}/dependency-merge", json.dumps({"publish_operation_id": 1, "head_sha": HEAD}), key=f"dep-{leg_name}")
    assert s == 403 and b_dep_forb["error"]["code"] == "dependency_merge.forbidden", (leg_name, s, b_dep_forb)

    # Inspect stored operation inputs for exact parity
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    ready_input = json.loads(db.execute("select input from operations where id=?", (ready_op_id,)).fetchone()[0])
    merge_input = json.loads(db.execute("select input from operations where id=?", (merge_op_id,)).fetchone()[0])
    db.close()
    for inp in (ready_input, merge_input):
        inp["group_id"] = 0
        if "execution_secrets" in inp and "write_token" in inp["execution_secrets"]:
            inp["execution_secrets"]["write_token"]["key"] = "token"

    (capture / leg_name / "identity.json").write_text(json.dumps({
        "ready_req": ready_req,
        "merge_req": merge_req,
        "ready_op": ready_op_id,
        "merge_op": merge_op_id,
        "ready_body": normalize_op(b_ready["data"]),
        "merge_body": normalize_op(b_merge["data"]),
        "ready_input": ready_input,
        "merge_input": merge_input,
    }, indent=2))
    print(f"pr-{leg_name}=ok ready={ready_op_id} merge={merge_op_id} dep_forb=403", flush=True)


def collect_frames(directory: Path):
    identity = json.loads((directory / "identity.json").read_text())
    publishers = collections.Counter()
    if directory.name == "rust":
        publishers.update(
            tuple(json.loads(line)) for line in (capture / "rust-publishers").read_text().splitlines()
        )

    act_frames = []
    op_frames = []
    target_reqs = {identity["ready_req"]: "ready", identity["merge_req"]: "merge"}
    target_ops = {identity["ready_op"]: "ready", identity["merge_op"]: "merge"}

    for line in (directory / "frames.jsonl").read_text().splitlines():
        frame = json.loads(line)
        event = frame["event"]
        payload = json.loads(frame["data"])
        data = payload["data"]
        req = data.get("request_id")
        is_act = event.startswith("activity.") and req in target_reqs
        is_op = event == "operation.created" and payload["id"] in target_ops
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
                id=0, request_id=target_reqs[req], occurred_at="ts",
                duration_ms=None if norm_data.get("duration_ms") is None else 0,
            )
            norm.update(id=0, at="ts", data=norm_data)
            act_frames.append((event, norm))
        else:
            norm_data.update(id=0, target_id=0)
            norm.update(id=0, at="ts", data=norm_data)
            op_frames.append((event, norm))

    assert collections.Counter(e for e, _ in act_frames) == {"activity.created": 2, "activity.updated": 2}, (directory.name, act_frames)
    assert len(op_frames) == 2, (directory.name, op_frames)
    return act_frames, op_frames


def do_compare() -> None:
    php_id = json.loads((capture / "php" / "identity.json").read_text())
    rust_id = json.loads((capture / "rust" / "identity.json").read_text())
    assert php_id["ready_body"] == rust_id["ready_body"], ("pr-ready body mismatch", php_id["ready_body"], rust_id["ready_body"])
    assert php_id["merge_body"] == rust_id["merge_body"], ("pr-merge body mismatch", php_id["merge_body"], rust_id["merge_body"])
    assert php_id["ready_input"] == rust_id["ready_input"], ("pr-ready input mismatch", php_id["ready_input"], rust_id["ready_input"])
    assert php_id["merge_input"] == rust_id["merge_input"], ("pr-merge input mismatch", php_id["merge_input"], rust_id["merge_input"])

    php_act, php_op = collect_frames(capture / "php")
    rust_act, rust_op = collect_frames(capture / "rust")
    assert php_act == rust_act, ("Reverb activity mismatch", php_act, rust_act)
    assert php_op == rust_op, ("Reverb operation mismatch", php_op, rust_op)
    print("pr-reverb=matched", flush=True)


def do_outage() -> None:
    fixture = json.loads(fixture_file.read_text())
    group = fixture["switchback_group"]
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    before = db.execute("select count(*) from activity_log where command='task:pr-ready'").fetchone()[0]
    ops_before = db.execute("select count(*) from operations where target_type='task_group' and target_id=?", (group,)).fetchone()[0]
    s, b, _ = http_req("POST", f"/api/v1/tasks/{group}/pr-ready", json.dumps({"head_sha": HEAD, "mode": "manual"}), key=f"outage-{fixture['slug']}")
    assert s == 503 and b["error"]["code"] == "tasks.gateway_unavailable", (s, b)
    after = db.execute("select count(*) from activity_log where command='task:pr-ready'").fetchone()[0]
    ops_after = db.execute("select count(*) from operations where target_type='task_group' and target_id=?", (group,)).fetchone()[0]
    db.close()
    assert after == before + 1, f"Expected +1 Activity on outage, got {after - before}"
    assert ops_after == ops_before, f"Expected 0 Operations on outage, got {ops_after - ops_before}"


def do_switchback() -> None:
    fixture = json.loads(fixture_file.read_text())
    group = fixture["switchback_group"]
    key = f"switchback-{fixture['slug']}"
    s, b, _ = http_req("POST", f"/api/v1/tasks/{group}/pr-ready", json.dumps({"head_sha": HEAD, "mode": "manual"}), key=key)
    assert s == 202 and b["data"]["kind"] == "tasks.pr_ready", (s, b)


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

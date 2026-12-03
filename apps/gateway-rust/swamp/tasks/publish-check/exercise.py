#!/usr/bin/env python3
"""Paired PHP vs Rust admission proof for POST /api/v1/tasks/{task}/{publish,check}."""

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
setup_script = root / "apps/gateway-rust/swamp/tasks/publish-check/setup.php"
fixture_file = capture / "publish-check-fixture.json"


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


def normalize_publish(op: dict) -> dict:
    out = dict(op)
    for k in ("id", "target_id", "created_at", "updated_at", "started_at", "finished_at"):
        if k in out and out[k] is not None:
            out[k] = "norm"
    inp = dict(out["input"])
    for k in ("check", "done_check", "group_id", "instance_id"):
        if k in inp and inp[k] is not None:
            inp[k] = 0
    if isinstance(inp.get("branch"), str):
        inp["branch"] = "task-0"
    if isinstance(inp.get("refspec"), str):
        inp["refspec"] = inp["refspec"].rsplit("task-", 1)[0] + "task-0"
    if isinstance(inp.get("pull_head"), str):
        inp["pull_head"] = inp["pull_head"].rsplit("task-", 1)[0] + "task-0"
    if isinstance(inp.get("execution_secrets"), dict):
        sec = {}
        for k, v in inp["execution_secrets"].items():
            v2 = dict(v)
            assert v2["key"].startswith("task-publish-token-"), v2
            v2["key"] = "task-publish-token-norm"
            sec[k] = v2
        inp["execution_secrets"] = sec
    if isinstance(inp.get("workspace"), dict):
        ws = dict(inp["workspace"])
        ws["branch"] = "task-0"
        ws["snapshot_id"] = "uuid"
        if isinstance(ws.get("runtime"), dict):
            rt = dict(ws["runtime"])
            rt["name"] = "instance-0"
            ws["runtime"] = rt
        inp["workspace"] = ws
    out["input"] = inp
    return out


def normalize_check(op: dict) -> dict:
    out = dict(op)
    for k in ("id", "target_id", "created_at", "updated_at", "started_at", "finished_at"):
        if k in out and out[k] is not None:
            out[k] = "norm"
    inp = dict(out["input"])
    for k in ("group_id", "subtask", "check_id", "instance_id"):
        if k in inp and inp[k] is not None:
            inp[k] = 0
    if isinstance(inp.get("branch"), str):
        inp["branch"] = "task-0/handoff"
    if "admitted_at" in inp:
        assert isinstance(inp["admitted_at"], str) and inp["admitted_at"].endswith("Z"), inp["admitted_at"]
        inp["admitted_at"] = "ts"
    if isinstance(inp.get("workspace"), dict):
        ws = dict(inp["workspace"])
        ws["branch"] = "task-0"
        ws["snapshot_id"] = "uuid"
        if isinstance(ws.get("runtime"), dict):
            rt = dict(ws["runtime"])
            rt["name"] = "instance-0"
            ws["runtime"] = rt
        inp["workspace"] = ws
    if isinstance(inp.get("copy_base"), dict):
        cb = dict(inp["copy_base"])
        cb["mirror"] = "/var/lib/orbit/instance-repositories/0.git"
        if isinstance(cb.get("git_authorization"), dict):
            ga = dict(cb["git_authorization"])
            assert ga["key"].startswith("task-sync-token-"), ga
            ga["key"] = "task-sync-token-norm"
            cb["git_authorization"] = ga
        inp["copy_base"] = cb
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
    pub = leg["publish"]
    base = leg["baseline"]
    hoff = leg["handoff"]
    no_work = leg["no_work_parent"]

    # 1. Peer refusals
    for path, body in (
        (f"/api/v1/tasks/{pub['group']}/publish", "{}"),
        (f"/api/v1/tasks/{base['subtask']}/check", json.dumps({"phase": "baseline"})),
    ):
        s, b, _ = http_req("POST", path, body, source_ip=fixture["unknown_peer_ip"])
        assert s == 403 and b["error"]["code"] == "peer.identity_unknown", (leg_name, path, s, b)
        s, b, _ = http_req("POST", path, body, source_ip=fixture["ungranted_peer_ip"])
        assert s == 403 and b["error"]["code"] == "node_access.required", (leg_name, path, s, b)

    # 2. Level refusals
    s, b, _ = http_req("POST", f"/api/v1/tasks/{pub['subtask']}/publish", "{}")
    assert s == 409 and b["error"]["code"] == "task.level_invalid", (leg_name, s, b)
    s, b, _ = http_req("POST", f"/api/v1/tasks/{no_work}/check", json.dumps({"phase": "baseline"}))
    assert s == 409 and b["error"]["code"] == "task.level_invalid", (leg_name, s, b)

    # 3. Validation errors
    s, b, _ = http_req("POST", f"/api/v1/tasks/{pub['group']}/publish", json.dumps({"pull_request": {"title": "T", "body": "B"}}))
    assert s == 422 and b["error"]["code"] == "validation.failed", (leg_name, s, b)
    s, b, _ = http_req("POST", f"/api/v1/tasks/{base['subtask']}/check", json.dumps({"phase": "bogus"}))
    assert s == 422 and b["error"]["code"] == "validation.failed", (leg_name, s, b)

    # 4. Domain refusals
    s, b, _ = http_req("POST", f"/api/v1/tasks/{pub['group']}/publish", json.dumps({"check": pub["failed_check"]}))
    assert s == 422 and b["error"]["code"] == "tasks.commit_not_checked", (leg_name, s, b)
    s, b, _ = http_req("POST", f"/api/v1/tasks/{hoff['group']}/check", json.dumps({"phase": "baseline"}))
    assert s == 409 and b["error"]["code"] == "tasks.baseline_done", (leg_name, s, b)

    # 5. Publish done-check release + keyed replay + conflict + MCP replay
    pub_req = str(uuid4())
    pub_key = f"pub-{fixture['slug']}-{leg_name}"
    s, b_pub, _ = http_req("POST", f"/api/v1/tasks/{pub['group']}/publish", "{}", request_id=pub_req, key=pub_key)
    assert s == 202 and b_pub["data"]["kind"] == "tasks.publish", (leg_name, s, b_pub)
    pub_op = b_pub["data"]["id"]
    s, b_pub_rep, _ = http_req("POST", f"/api/v1/tasks/{pub['group']}/publish", "{}", key=pub_key)
    assert s == 202 and b_pub_rep["data"]["id"] == pub_op, (leg_name, s, b_pub_rep)
    s, b_pub_conf, _ = http_req("POST", f"/api/v1/tasks/{pub['group']}/publish", json.dumps({"check": pub["done_check"]}), key=pub_key)
    assert s == 409 and b_pub_conf["error"]["code"] == "operation.idempotency_conflict", (leg_name, s, b_pub_conf)
    mcp_pub = mcp_call("task-publish", {"task": str(pub["group"]), "Idempotency-Key": pub_key})
    assert mcp_pub["operation"]["id"] == pub_op, (leg_name, mcp_pub)

    # 6. Check baseline on subtask WITHOUT Idempotency-Key (optional key)
    base_req = str(uuid4())
    s, b_base, _ = http_req("POST", f"/api/v1/tasks/{base['subtask']}/check", json.dumps({"phase": "baseline"}), request_id=base_req)
    assert s == 202 and b_base["data"]["kind"] == "tasks.check", (leg_name, s, b_base)
    base_op = b_base["data"]["id"]

    # 7. Check handoff on PARENT ID (resolving work row) WITH key + replay + conflict + MCP replay
    hoff_req = str(uuid4())
    hoff_key = f"chk-{fixture['slug']}-{leg_name}"
    s, b_hoff, _ = http_req("POST", f"/api/v1/tasks/{hoff['group']}/check", json.dumps({"phase": "handoff"}), request_id=hoff_req, key=hoff_key)
    assert s == 202 and b_hoff["data"]["kind"] == "tasks.check", (leg_name, s, b_hoff)
    hoff_op = b_hoff["data"]["id"]
    s, b_hoff_rep, _ = http_req("POST", f"/api/v1/tasks/{hoff['group']}/check", json.dumps({"phase": "handoff"}), key=hoff_key)
    assert s == 202 and b_hoff_rep["data"]["id"] == hoff_op, (leg_name, s, b_hoff_rep)
    s, b_hoff_conf, _ = http_req("POST", f"/api/v1/tasks/{hoff['group']}/check", json.dumps({"phase": "baseline"}), key=hoff_key)
    assert s == 409 and b_hoff_conf["error"]["code"] == "operation.idempotency_conflict", (leg_name, s, b_hoff_conf)
    mcp_chk = mcp_call("task-check", {"task": str(hoff["group"]), "phase": "handoff", "Idempotency-Key": hoff_key})
    assert mcp_chk["operation"]["id"] == hoff_op, (leg_name, mcp_chk)

    # Check created task_checks rows in DB
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    base_check_row = db.execute("select kind, status, task_id from task_checks where id=?", (b_base["data"]["input"]["check_id"],)).fetchone()
    hoff_check_row = db.execute("select kind, status, task_id from task_checks where id=?", (b_hoff["data"]["input"]["check_id"],)).fetchone()
    db.close()
    assert base_check_row == ("baseline", "running", base["subtask"]), (leg_name, base_check_row)
    assert hoff_check_row == ("handoff", "running", hoff["subtask"]), (leg_name, hoff_check_row)

    (capture / leg_name / "identity.json").write_text(json.dumps({
        "cases": [
            {"name": "publish", "req_id": pub_req, "op_id": pub_op, "group_id": pub["group"], "expect_group_updated": False, "body": normalize_publish(b_pub["data"])},
            {"name": "baseline", "req_id": base_req, "op_id": base_op, "group_id": base["group"], "expect_group_updated": True, "body": normalize_check(b_base["data"])},
            {"name": "handoff", "req_id": hoff_req, "op_id": hoff_op, "group_id": hoff["group"], "expect_group_updated": True, "body": normalize_check(b_hoff["data"])},
        ],
    }, indent=2))
    print(f"publish-check-{leg_name}=ok pub={pub_op} base={base_op} hoff={hoff_op}", flush=True)


def collect_frames(directory: Path):
    identity = json.loads((directory / "identity.json").read_text())
    req_ids = {c["req_id"]: c["name"] for c in identity["cases"]}
    op_ids = {c["op_id"]: c["name"] for c in identity["cases"]}
    grp_ids = {c["group_id"]: c["name"] for c in identity["cases"]}
    publishers = collections.Counter()
    if directory.name == "rust":
        publishers.update(
            tuple(json.loads(line)) for line in (capture / "rust-publishers").read_text().splitlines()
        )
    by_case: dict[str, list] = {c["name"]: [] for c in identity["cases"]}
    for line in (directory / "frames.jsonl").read_text().splitlines():
        frame = json.loads(line)
        event = frame["event"]
        payload = json.loads(frame["data"])
        data = payload["data"]
        case = None
        if event.startswith("activity.") and data.get("request_id") in req_ids:
            case = req_ids[data["request_id"]]
        elif event == "operation.created" and payload["id"] in op_ids:
            case = op_ids[payload["id"]]
        elif event == "task_group.updated" and payload["id"] in grp_ids:
            case = grp_ids[payload["id"]]
        if case is None:
            continue
        assert frame["channel"] == "private-orbit", frame
        if directory.name == "rust":
            pub_key = ("orbit", event, payload["id"], data.get("sequence"))
            assert publishers[pub_key] > 0, (pub_key, publishers)
            publishers[pub_key] -= 1
        norm = dict(payload)
        norm_data = dict(data)
        if event.startswith("activity."):
            norm_data.update(
                id=0, request_id="req", occurred_at="ts",
                duration_ms=None if norm_data.get("duration_ms") is None else 0,
            )
            norm.update(id=0, at="ts", data=norm_data)
        elif event == "operation.created":
            norm_data.update(id=0, target_id=0)
            norm.update(id=0, at="ts", data=norm_data)
        elif event == "task_group.updated":
            norm_data.update(id=0)
            norm.update(id=0, at="ts", data=norm_data)
        by_case[case].append((event, norm))
    for c in identity["cases"]:
        counts = collections.Counter(e for e, _ in by_case[c["name"]])
        expected = {"activity.created": 1, "activity.updated": 1, "operation.created": 1}
        if c["expect_group_updated"]:
            expected["task_group.updated"] = 1
        assert counts == expected, (directory.name, c["name"], counts, expected)
    return {k: sorted(v, key=lambda item: item[0]) for k, v in by_case.items()}


def do_compare() -> None:
    php_id = json.loads((capture / "php" / "identity.json").read_text())
    rust_id = json.loads((capture / "rust" / "identity.json").read_text())
    for p_case, r_case in zip(php_id["cases"], rust_id["cases"], strict=True):
        assert p_case["name"] == r_case["name"]
        assert p_case["body"] == r_case["body"], (p_case["name"], p_case["body"], r_case["body"])
    php_frames = collect_frames(capture / "php")
    rust_frames = collect_frames(capture / "rust")
    assert php_frames == rust_frames, ("Reverb mismatch", php_frames, rust_frames)
    print("publish-check-reverb=matched", flush=True)


def do_outage() -> None:
    fixture = json.loads(fixture_file.read_text())
    sw_pub = fixture["switchback"]["publish"]
    sw_chk = fixture["switchback"]["check"]
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    pub_before = db.execute("select count(*) from activity_log where command='task:publish'").fetchone()[0]
    chk_before = db.execute("select count(*) from activity_log where command='task:check'").fetchone()[0]
    ops_before = db.execute(
        "select count(*) from operations where target_type='task_group' and target_id in (?, ?)",
        (sw_pub["group"], sw_chk["group"]),
    ).fetchone()[0]

    s1, b1, _ = http_req("POST", f"/api/v1/tasks/{sw_pub['group']}/publish", "{}")
    assert s1 == 503 and b1["error"]["code"] == "tasks.gateway_unavailable", (s1, b1)
    s2, b2, _ = http_req("POST", f"/api/v1/tasks/{sw_chk['subtask']}/check", json.dumps({"phase": "baseline"}))
    assert s2 == 503 and b2["error"]["code"] == "tasks.gateway_unavailable", (s2, b2)

    pub_after = db.execute("select count(*) from activity_log where command='task:publish'").fetchone()[0]
    chk_after = db.execute("select count(*) from activity_log where command='task:check'").fetchone()[0]
    ops_after = db.execute(
        "select count(*) from operations where target_type='task_group' and target_id in (?, ?)",
        (sw_pub["group"], sw_chk["group"]),
    ).fetchone()[0]
    db.close()
    assert pub_after == pub_before + 1, f"publish outage activities: {pub_after - pub_before}"
    assert chk_after == chk_before + 1, f"check outage activities: {chk_after - chk_before}"
    assert ops_after == ops_before, f"outage ops created: {ops_after - ops_before}"


def do_switchback() -> None:
    fixture = json.loads(fixture_file.read_text())
    sw_pub = fixture["switchback"]["publish"]
    sw_chk = fixture["switchback"]["check"]
    s1, b1, _ = http_req("POST", f"/api/v1/tasks/{sw_pub['group']}/publish", "{}")
    assert s1 == 202 and b1["data"]["kind"] == "tasks.publish", (s1, b1)
    s2, b2, _ = http_req("POST", f"/api/v1/tasks/{sw_chk['subtask']}/check", json.dumps({"phase": "baseline"}))
    assert s2 == 202 and b2["data"]["kind"] == "tasks.check", (s2, b2)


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

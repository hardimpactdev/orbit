#!/usr/bin/env python3
"""Paired PHP vs Rust admission proof for POST /api/v1/tasks/{task}/turn."""

import collections
import http.client
import json
from pathlib import Path
import re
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
setup_script = root / "apps/gateway-rust/swamp/tasks/turn/setup.php"
fixture_file = capture / "turn-fixture.json"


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


def normalize_turn(op: dict, *, leg_name: str, slug: str) -> dict:
    out = dict(op)
    for k in ("id", "target_id", "created_at", "updated_at", "started_at", "finished_at"):
        if k in out and out[k] is not None:
            out[k] = "norm"
    inp = dict(out["input"])
    for k in ("subtask", "check", "group_id", "instance_id", "thread_id"):
        if k in inp and inp[k] is not None:
            inp[k] = 0
    if isinstance(inp.get("branch"), str):
        inp["branch"] = "task-0"
    if isinstance(inp.get("runtime"), dict):
        rt = dict(inp["runtime"])
        rt["name"] = "instance-0"
        inp["runtime"] = rt
    if isinstance(inp.get("turn"), dict):
        t = dict(inp["turn"])
        t["t3_thread_id"] = "t3-thread-norm"
        t["message_id"] = "msg-norm"
        t["title"] = "Orbit task 0 thread 0"
        if isinstance(t.get("prompt"), str):
            p = t["prompt"]
            p = p.replace(f" {leg_name}", " leg")
            p = re.sub(r"check \d+,", "check 0,", p)
            p = re.sub(r"Orbit ends this turn at \d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z\.", "Orbit ends this turn at TS.", p)
            t["prompt"] = p
        inp["turn"] = t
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
    impl_new = leg["impl_new"]
    cont = leg["cont"]
    rev = leg["rev"]

    # 1. Peer refusals
    path = f"/api/v1/tasks/{impl_new['subtask']}/turn"
    body = json.dumps({"role": "implementer", "prompt": "Start work"})
    s, b, _ = http_req("POST", path, body, source_ip=fixture["unknown_peer_ip"])
    assert s == 403 and b["error"]["code"] == "peer.identity_unknown", (leg_name, s, b)
    s, b, _ = http_req("POST", path, body, source_ip=fixture["ungranted_peer_ip"])
    assert s == 403 and b["error"]["code"] == "node_access.required", (leg_name, s, b)

    # 2. Level refusal & VM-removed refusal
    s, b, _ = http_req("POST", f"/api/v1/tasks/{leg['no_work_parent']}/turn", body)
    assert s == 409 and b["error"]["code"] == "task.level_invalid", (leg_name, s, b)
    s, b, _ = http_req("POST", f"/api/v1/tasks/{leg['no_copy_subtask']}/turn", body)
    assert s == 422 and b["error"]["code"] == "tasks.vm_runtime_removed", (leg_name, s, b)

    # 3. Validation (exact custom messages for consult and model)
    s, b, _ = http_req("POST", path, json.dumps({"role": "consult", "prompt": "Hi"}))
    assert s == 422 and b["error"]["details"]["role"] == [
        "The role is implementer or reviewer. The consult role belonged to the removed task VM turn."
    ], (leg_name, s, b)
    s, b, _ = http_req("POST", path, json.dumps({"role": "implementer", "prompt": "Hi", "model": "opus"}))
    assert s == 422 and b["error"]["details"]["model"] == [
        "A turn takes its role's model. The model option belonged to the removed task VM turn."
    ], (leg_name, s, b)
    s, b, _ = http_req("POST", path, json.dumps({"role": "reviewer", "prompt": "Hi"}))
    assert s == 422 and b["error"]["code"] == "validation.failed", (leg_name, s, b)
    s, b, _ = http_req("POST", path, json.dumps({"role": "implementer", "prompt": "Hi", "check": 1}))
    assert s == 422 and b["error"]["code"] == "validation.failed", (leg_name, s, b)

    # 4. New implementer turn WITHOUT Idempotency-Key (moves todo -> running, emits task_group.updated + agent_thread.updated)
    impl_req = str(uuid4())
    s, b_impl, _ = http_req(
        "POST",
        f"/api/v1/tasks/{impl_new['subtask']}/turn",
        json.dumps({"role": "implementer", "prompt": "Implement d1 now."}),
        request_id=impl_req,
    )
    assert s == 202 and b_impl["data"]["kind"] == "tasks.copy_turn", (leg_name, s, b_impl)
    impl_op = b_impl["data"]["id"]
    impl_thread_id = b_impl["data"]["input"]["thread_id"]

    # 5. Continue existing implementer thread via PARENT ID (RequireTaskLevel:work) with stored question + keyed replay + conflict + MCP replay
    cont_req = str(uuid4())
    cont_key = f"trn-{fixture['slug']}-{leg_name}"
    cont_body = json.dumps({"role": "implementer", "prompt": "Yes, keep API compatible."})
    s, b_cont, _ = http_req("POST", f"/api/v1/tasks/{cont['group']}/turn", cont_body, request_id=cont_req, key=cont_key)
    assert s == 202 and b_cont["data"]["kind"] == "tasks.copy_turn", (leg_name, s, b_cont)
    cont_op = b_cont["data"]["id"]
    assert b_cont["data"]["input"]["thread_id"] == cont["thread"], (leg_name, b_cont["data"]["input"])
    s, b_cont_rep, _ = http_req("POST", f"/api/v1/tasks/{cont['group']}/turn", cont_body, key=cont_key)
    assert s == 202 and b_cont_rep["data"]["id"] == cont_op, (leg_name, s, b_cont_rep)
    s, b_cont_conf, _ = http_req(
        "POST",
        f"/api/v1/tasks/{cont['group']}/turn",
        json.dumps({"role": "implementer", "prompt": "Different answer."}),
        key=cont_key,
    )
    assert s == 409 and b_cont_conf["error"]["code"] == "operation.idempotency_conflict", (leg_name, s, b_cont_conf)
    mcp_res = mcp_call("task-turn", {
        "task": str(cont["group"]),
        "role": "implementer",
        "prompt": "Yes, keep API compatible.",
        "Idempotency-Key": cont_key,
    })
    assert mcp_res["operation"]["id"] == cont_op, (leg_name, mcp_res)

    # 6. Reviewer turn on checked candidate (includes handoff_note + deliverables + PrTextRule)
    rev_req = str(uuid4())
    s, b_rev, _ = http_req(
        "POST",
        f"/api/v1/tasks/{rev['subtask']}/turn",
        json.dumps({"role": "reviewer", "prompt": "Review carefully.", "check": rev["check"]}),
        request_id=rev_req,
    )
    assert s == 202 and b_rev["data"]["kind"] == "tasks.copy_turn", (leg_name, s, b_rev)
    rev_op = b_rev["data"]["id"]
    rev_thread_id = b_rev["data"]["input"]["thread_id"]

    # Verify DB mutations
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    sub_status, sub_tid = db.execute("select status, implementer_agent_thread_id from tasks where id=?", (impl_new["subtask"],)).fetchone()
    rev_tid = db.execute("select reviewer_agent_thread_id from tasks where id=?", (rev["group"],)).fetchone()[0]
    db.close()
    assert sub_status == "running" and sub_tid == impl_thread_id, (leg_name, sub_status, sub_tid, impl_thread_id)
    assert rev_tid == rev_thread_id, (leg_name, rev_tid, rev_thread_id)

    (capture / leg_name / "identity.json").write_text(json.dumps({
        "cases": [
            {
                "name": "impl_new",
                "req_id": impl_req,
                "op_id": impl_op,
                "group_id": impl_new["group"],
                "thread_id": impl_thread_id,
                "expect_group_updated": True,
                "body": normalize_turn(b_impl["data"], leg_name=leg_name, slug=fixture["slug"]),
            },
            {
                "name": "cont",
                "req_id": cont_req,
                "op_id": cont_op,
                "group_id": cont["group"],
                "thread_id": cont["thread"],
                "expect_group_updated": False,
                "body": normalize_turn(b_cont["data"], leg_name=leg_name, slug=fixture["slug"]),
            },
            {
                "name": "rev",
                "req_id": rev_req,
                "op_id": rev_op,
                "group_id": rev["group"],
                "thread_id": rev_thread_id,
                "expect_group_updated": True,
                "body": normalize_turn(b_rev["data"], leg_name=leg_name, slug=fixture["slug"]),
            },
        ],
    }, indent=2))
    print(f"turn-{leg_name}=ok impl={impl_op} cont={cont_op} rev={rev_op}", flush=True)


def collect_frames(directory: Path):
    identity = json.loads((directory / "identity.json").read_text())
    req_ids = {c["req_id"]: c["name"] for c in identity["cases"]}
    op_ids = {c["op_id"]: c["name"] for c in identity["cases"]}
    grp_ids = {c["group_id"]: c["name"] for c in identity["cases"]}
    thr_ids = {c["thread_id"]: c["name"] for c in identity["cases"]}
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
        elif event == "agent_thread.updated" and payload["id"] in thr_ids:
            case = thr_ids[payload["id"]]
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
        elif event == "agent_thread.updated":
            norm_data.update(id=0, task_group_id=0, task_id=0)
            norm.update(id=0, at="ts", data=norm_data)
        by_case[case].append((event, norm))
    for c in identity["cases"]:
        counts = collections.Counter(e for e, _ in by_case[c["name"]])
        expected = {
            "activity.created": 1,
            "activity.updated": 1,
            "operation.created": 1,
            "agent_thread.updated": 1,
        }
        if c["expect_group_updated"]:
            expected["task_group.updated"] = 1
        assert counts == expected, (directory.name, c["name"], counts, expected)
    # Sort each case's frames by event name so ordering between outbox triggers and explicit notices matches cleanly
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
    print("turn-reverb=matched", flush=True)


def do_outage() -> None:
    fixture = json.loads(fixture_file.read_text())
    sw = fixture["switchback"]
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    before = db.execute("select count(*) from activity_log where command='task:turn'").fetchone()[0]
    ops_before = db.execute(
        "select count(*) from operations where target_type='task_group' and target_id=?",
        (sw["group"],),
    ).fetchone()[0]
    s, b, _ = http_req(
        "POST",
        f"/api/v1/tasks/{sw['subtask']}/turn",
        json.dumps({"role": "implementer", "prompt": "Outage check"}),
    )
    assert s == 503 and b["error"]["code"] == "tasks.gateway_unavailable", (s, b)
    after = db.execute("select count(*) from activity_log where command='task:turn'").fetchone()[0]
    ops_after = db.execute(
        "select count(*) from operations where target_type='task_group' and target_id=?",
        (sw["group"],),
    ).fetchone()[0]
    db.close()
    assert after == before + 1, f"Expected +1 Activity on outage, got {after - before}"
    assert ops_after == ops_before, f"Expected 0 Operations on outage, got {ops_after - ops_before}"


def do_switchback() -> None:
    fixture = json.loads(fixture_file.read_text())
    sw = fixture["switchback"]
    s, b, _ = http_req(
        "POST",
        f"/api/v1/tasks/{sw['subtask']}/turn",
        json.dumps({"role": "implementer", "prompt": "Switchback check"}),
    )
    assert s == 202 and b["data"]["kind"] == "tasks.copy_turn", (s, b)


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

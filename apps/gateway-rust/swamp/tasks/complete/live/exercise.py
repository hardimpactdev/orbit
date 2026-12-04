#!/usr/bin/env python3
"""Paired live-copy proof for Tasks complete over HTTP and MCP (PHP vs Rust)."""

from __future__ import annotations

import collections
import http.client
import json
import secrets
import sqlite3
import subprocess
import sys
import time
from pathlib import Path
from uuid import uuid4

capture, address, phase = sys.argv[1:]
capture = Path(capture)
fixture_file = capture / "tasks-complete-fixture.json"
php_bin = "/opt/orbit-runtime/current/php/8.5/bin/php"
setup_script = Path(__file__).with_name("setup.php")
db_path = "/home/orbit/.orbit/gateway.sqlite"

node_ssh = [
    "runuser", "-u", "orbit", "--", "ssh", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes",
    "-oConnectTimeout=5", "-oUserKnownHostsFile=/home/orbit/.orbit/ssh/known_hosts",
    "-i", "/home/orbit/.orbit/ssh/id_ed25519", "orbit@10.45.0.2",
]


def ssh(command: str, data: bytes | None = None, check: bool = True, timeout: int = 90) -> subprocess.CompletedProcess:
    kwargs = {"input": data} if data is not None else {"stdin": subprocess.DEVNULL}
    result = subprocess.run(node_ssh + [command], capture_output=True, timeout=timeout, **kwargs)
    if check and result.returncode != 0:
        raise RuntimeError(f"Node command failed ({result.returncode}): {result.stderr.decode(errors='replace')[:300]}")
    return result


def http_req(method: str, path: str, body: str | None = None, request_id: str | None = None, key: str | None = None, peer: str | None = None, timeout: int = 60):
    conn = http.client.HTTPConnection(
        address, 18080, timeout=timeout, source_address=(peer, 0) if peer else None
    )
    headers = {"Accept": "application/json, text/event-stream"}
    if body is not None:
        headers["Content-Type"] = "application/json"
    if request_id:
        headers["X-Orbit-Request-Id"] = request_id
    if key is not None:
        headers["Idempotency-Key"] = key
    try:
        conn.request(method, path, body, headers)
        reply = conn.getresponse()
        raw = reply.read().decode()
        completed = time.time_ns() // 1000
        if raw.startswith("data:"):
            raw = next(line[5:] for line in raw.splitlines() if line.startswith("data:"))
        try:
            return reply.status, json.loads(raw), completed
        except ValueError as err:
            raise RuntimeError(f"Expected JSON from {method} {path}: HTTP {reply.status} body={raw[:300]!r}") from err
    finally:
        conn.close()


def mcp_call(tool: str, arguments: dict, request_id: str | None = None):
    payload = json.dumps({
        "jsonrpc": "2.0",
        "id": str(uuid4()),
        "method": "tools/call",
        "params": {"name": tool, "arguments": arguments},
    })
    status, reply, completed = http_req("POST", "/mcp", payload, request_id=request_id)
    assert status == 200, (tool, status, reply)
    result = reply["result"]
    text = result["content"][0]["text"]
    return bool(result.get("isError")), json.loads(text), completed


def wait_op(op_id: int, timeout: float = 120.0) -> dict:
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    db.row_factory = sqlite3.Row
    try:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            row = db.execute("select * from operations where id=?", (op_id,)).fetchone()
            assert row is not None, f"Operation {op_id} missing"
            if row["status"] == "succeeded":
                return dict(row)
            if row["status"] in ("failed", "cancelled", "interrupted"):
                raise RuntimeError(f"Operation {op_id} ({row['kind']}) ended in {row['status']}: {row['error_code']} {row['result']}")
            time.sleep(0.5)
        raise RuntimeError(f"Operation {op_id} timed out")
    finally:
        db.close()


def pg_exists(fixture: dict, db_name: str, db_user: str) -> tuple[bool, bool]:
    cname = fixture["db_container"]
    pw = fixture["db_password"]
    sql = f"select exists(select 1 from pg_database where datname='{db_name}'), exists(select 1 from pg_roles where rolname='{db_user}');\n"
    res = ssh(
        f"sudo -n docker exec -i -e PGPASSWORD={pw} {cname} psql -U postgres -tAc \"$(cat)\"",
        data=sql.encode(),
    )
    out = res.stdout.decode().strip()
    d, u = out.split("|")
    return d == "t", u == "t"


def caddy_has(domain: str) -> bool:
    res = ssh("sudo -n cat /etc/caddy/Caddyfile")
    return domain in res.stdout.decode()


def container_exists(cname: str) -> bool:
    res = ssh(f"sudo -n incus info --project orbit-instances {cname}", check=False)
    return res.returncode == 0


def do_setup() -> None:
    slug = secrets.token_hex(4)
    password = secrets.token_hex(12)
    proc = subprocess.run(
        ["runuser", "-u", "orbit", "--", php_bin, str(setup_script), slug],
        cwd="/home/orbit/orbit/apps/gateway",
        input=password,
        text=True,
        capture_output=True,
        check=True,
    )
    fixture = json.loads(proc.stdout)
    fixture_file.write_text(json.dumps(fixture, indent=2))
    for ip in (fixture["ungranted_peer_ip"], fixture["unknown_peer_ip"]):
        subprocess.run(["ip", "address", "add", ip + "/32", "dev", "lo"], check=True, capture_output=True)

    # Start real PostgreSQL 18 Docker container on nested-app-dev
    pg_name = fixture["db_container"]
    ssh(
        f"sudo -n docker rm -f {pg_name} >/dev/null 2>&1 || true; "
        f"sudo -n docker run -d --pull=never --name {pg_name} -e POSTGRES_PASSWORD={password} postgres:18"
    )
    for _ in range(40):
        res = ssh(f"sudo -n docker exec {pg_name} pg_isready -U postgres", check=False)
        if res.returncode == 0:
            break
        time.sleep(0.5)
    else:
        raise RuntimeError("Postgres container did not become ready")

    route_ids = []
    for leg_name in ("php", "rust"):
        leg = fixture["legs"][leg_name]
        cname = leg["live_container"]
        ssh(
            f"sudo -n incus init --project orbit-instances orbit-instance {cname} -c security.idmap.isolated=true && "
            f"sudo -n incus config device override --project orbit-instances {cname} eth0 ipv4.address={leg['live_ip']} security.acls=orbitinst0-proxy && "
            f"sudo -n incus start --project orbit-instances {cname}"
        )
        ssh(
            f"sudo -n incus exec --project orbit-instances {cname} -- bash -lc "
            "'mkdir -p /srv/workspace && cd /srv/workspace && "
            "git init -b main && git config user.email proof@orbit.test && git config user.name Orbit && "
            "echo ok > README.md && git add README.md && git commit -m init && "
            "git clone --bare /srv/workspace /tmp/origin.git && git remote add origin /tmp/origin.git && "
            "git fetch origin && git branch --set-upstream-to=origin/main main'"
        )
        # Create real DB + user
        sql = f"CREATE ROLE {leg['db_user']} LOGIN PASSWORD 'testpass'; CREATE DATABASE {leg['db_name']} OWNER {leg['db_user']};\n"
        ssh(
            f"sudo -n docker exec -i -e PGPASSWORD={password} {pg_name} psql -U postgres -v ON_ERROR_STOP=1",
            data=sql.encode(),
        )
        assert pg_exists(fixture, leg["db_name"], leg["db_user"]) == (True, True)

        # Publish real Route via Gateway API so Caddyfile + route_targets are authoritative!
        status, reply, _ = http_req(
            "POST",
            "/api/v1/routes",
            json.dumps({
                "domain": leg["live_domain"],
                "instance_id": leg["live_instance"],
            }),
            request_id=str(uuid4()),
            key=f"cmp-route-{slug}-{leg_name}",
        )
        assert status == 202, (leg_name, status, reply)
        wait_op(reply["data"]["id"])
        db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
        rid = db.execute("select id from routes where domain=?", (leg["live_domain"],)).fetchone()[0]
        db.close()
        route_ids.append(rid)
        assert caddy_has(leg["live_domain"]), f"Route {leg['live_domain']} not in Caddyfile"

    fixture["route_ids"] = route_ids
    fixture_file.write_text(json.dumps(fixture, indent=2))


def normalize_group(payload: dict, expected_title_prefix: str) -> dict:
    assert list(payload.keys()) == ["data", "meta"], list(payload.keys())
    data = dict(payload["data"])
    assert data["title"].startswith(expected_title_prefix), data["title"]
    data["id"] = 0
    data["title"] = "TITLE"
    if data["taskable_id"] is not None:
        data["taskable_id"] = 0
    if data["preview_url"] is not None:
        assert data["preview_url"].startswith("https://cmp-"), data["preview_url"]
        data["preview_url"] = "https://DOMAIN"
    if data["last_activity_at"] is not None:
        data["last_activity_at"] = "TS"
    if data["work"] is not None:
        w = dict(data["work"])
        w["id"] = 0
        w["parent_id"] = 0
        if w["check"] is not None:
            c = dict(w["check"])
            c["id"] = 0
            c["started_at"] = "TS"
            if c["finished_at"] is not None:
                c["finished_at"] = "TS"
            w["check"] = c
        data["work"] = w
    return {"keys": list(payload["data"].keys()), "data": data}


def run_leg(leg_name: str) -> None:
    fixture = json.loads(fixture_file.read_text())
    leg = fixture["legs"][leg_name]
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    db.row_factory = sqlite3.Row

    # 1. Peer refusals
    s_unk, b_unk, _ = http_req("POST", f"/api/v1/tasks/{leg['empty_group']}/complete", "{}", peer=fixture["unknown_peer_ip"])
    assert s_unk == 403 and b_unk["error"]["code"] == "peer.identity_unknown", (leg_name, s_unk, b_unk)
    s_ung, b_ung, _ = http_req("POST", f"/api/v1/tasks/{leg['empty_group']}/complete", "{}", peer=fixture["ungranted_peer_ip"])
    assert s_ung == 403 and b_ung["error"]["code"] == "node_access.required", (leg_name, s_ung, b_ung)

    # 2. Wrong-level subtask refusal -> 409 task.level_invalid
    s_lvl, b_lvl, _ = http_req("POST", f"/api/v1/tasks/{leg['child_task']}/complete", "{}")
    assert s_lvl == 409 and b_lvl["error"]["code"] == "task.level_invalid", (leg_name, s_lvl, b_lvl)

    # 3. Validation refusal (unexpected JSON field) -> 422 validation.failed
    s_val, b_val, _ = http_req("POST", f"/api/v1/tasks/{leg['empty_group']}/complete", '{"extra":1}')
    assert s_val == 422 and b_val["error"]["code"] == "validation.failed", (leg_name, s_val, b_val)

    # 4. Todo status refusal -> 409 tasks.not_settling (reason=status)
    s_st, b_st, _ = http_req("POST", f"/api/v1/tasks/{leg['todo_group']}/complete", "{}")
    assert s_st == 409 and b_st["error"]["code"] == "tasks.not_settling", (leg_name, s_st, b_st)
    assert b_st["error"]["details"]["reason"] == "status", (leg_name, b_st)

    # 5. Settling group without copy (HTTP 200 + ends work + clears removal_failure)
    empty_req = str(uuid4())
    s_emp, b_emp, emp_done = http_req("POST", f"/api/v1/tasks/{leg['empty_group']}/complete", "{}", request_id=empty_req)
    assert s_emp == 200, (leg_name, s_emp, b_emp)
    assert b_emp["data"]["status"] == "completed", b_emp
    assert b_emp["data"]["assistance_requested"] is False, b_emp
    assert b_emp["data"]["work"]["status"] == "cancelled", b_emp
    assert b_emp["data"]["work"]["check"]["status"] == "cancelled", b_emp
    norm_empty = normalize_group(b_emp, "Complete empty")

    # 6. MCP repeat complete on completed no-copy group -> 200 OK
    mcp_err, mcp_body, _ = mcp_call("task-complete", {"task": leg["empty_group"]})
    assert not mcp_err, (leg_name, mcp_body)
    assert mcp_body["data"]["status"] == "completed", mcp_body
    norm_mcp = normalize_group(mcp_body, "Complete empty")

    # This group's only request during the entire subscription is a no-op retry.
    retry_status, retry, _ = http_req("POST", f"/api/v1/tasks/{leg['completed_group']}/complete", "{}")
    assert retry_status == 200 and retry["data"]["status"] == "completed"

    # 7. Live copy: dirty refusal first, then clean complete + full native destroy!
    cname = leg["live_container"]
    ssh(f"sudo -n incus exec --project orbit-instances {cname} -- bash -lc 'echo dirty > /srv/workspace/untracked.txt'")
    s_dirty, b_dirty, _ = http_req("POST", f"/api/v1/tasks/{leg['live_group']}/complete", "{}")
    assert s_dirty == 409 and b_dirty["error"]["code"] == "tasks.copy_unpublished_work", (leg_name, s_dirty, b_dirty)
    ssh(f"sudo -n incus exec --project orbit-instances {cname} -- rm -f /srv/workspace/untracked.txt")

    live_req = str(uuid4())
    s_live, b_live, live_done = http_req("POST", f"/api/v1/tasks/{leg['live_group']}/complete", "{}", request_id=live_req)
    assert s_live == 200, (leg_name, s_live, b_live)
    assert b_live["data"]["status"] == "completed", b_live
    assert b_live["data"]["taskable_id"] == leg["live_instance"], b_live
    assert b_live["data"]["assistance_requested"] is False, b_live
    norm_live = normalize_group(b_live, "Complete live")

    destroy_op = db.execute(
        "select * from operations where kind='instance.destroy' and target_type='instance' and target_id=? order by id desc limit 1",
        (leg["live_instance"],),
    ).fetchone()
    assert destroy_op is not None, (leg_name, "missing standalone instance.destroy")
    assert destroy_op["triggered_by"] == "tasks", dict(destroy_op)
    assert destroy_op["request_id"] is None, dict(destroy_op)
    destroy_id = destroy_op["id"]
    wait_op(destroy_id)

    assert not container_exists(cname), f"{leg_name}: container {cname} still exists"
    assert not caddy_has(leg["live_domain"]), f"{leg_name}: Route {leg['live_domain']} still in Caddyfile"
    assert pg_exists(fixture, leg["db_name"], leg["db_user"]) == (False, False), f"{leg_name}: DB/user not dropped"
    group_after = db.execute("select status, taskable_id from tasks where id=?", (leg["live_group"],)).fetchone()
    assert group_after["status"] == "completed" and group_after["taskable_id"] is None, dict(group_after)

    (capture / leg_name / "identity.json").write_text(json.dumps({
        "completed_group": leg["completed_group"],
        "empty_req": empty_req,
        "empty_group": leg["empty_group"],
        "empty_done_us": emp_done,
        "empty_body": norm_empty,
        "mcp_body": norm_mcp,
        "live_req": live_req,
        "live_group": leg["live_group"],
        "live_done_us": live_done,
        "live_body": norm_live,
        "destroy_op": destroy_id,
    }))
    db.close()
    print(f"complete-{leg_name}=ok empty=200 mcp=200 live_destroy=succeeded db=dropped route=withdrawn", flush=True)


def collect_frames(directory: Path):
    identity = json.loads((directory / "identity.json").read_text())
    publishers = collections.Counter()
    if directory.name == "rust":
        publishers.update(
            tuple(json.loads(line)) for line in (capture / "rust-publishers").read_text().splitlines()
        )
    act_frames = []
    op_frames = []
    group_updates = []
    for line in (directory / "frames.jsonl").read_text().splitlines():
        frame = json.loads(line)
        payload = json.loads(frame["data"])
        data = payload["data"]
        event = frame["event"]
        assert (event, payload["id"]) != ("task_group.updated", identity["completed_group"]), "No-op retry broadcast a group update"
        is_empty_act = event.startswith("activity.") and data.get("request_id") == identity["empty_req"]
        is_live_act = event.startswith("activity.") and data.get("request_id") == identity["live_req"]
        is_destroy = event == "operation.created" and payload["id"] == identity["destroy_op"]
        is_group = event == "task_group.updated" and payload["id"] in {identity["empty_group"], identity["live_group"]}
        if not (is_empty_act or is_live_act or is_destroy or is_group):
            continue
        assert frame["channel"] == "private-orbit", frame
        if directory.name == "rust":
            pub_key = ("orbit", event, payload["id"], data.get("sequence"))
            assert publishers[pub_key] > 0, (pub_key, publishers)
            publishers[pub_key] -= 1
        norm = dict(payload)
        norm_data = dict(data)
        if event.startswith("activity."):
            tag = "empty" if is_empty_act else "live"
            norm_data.update(
                id=0, request_id=tag, occurred_at="ts",
                duration_ms=None if norm_data.get("duration_ms") is None else 0,
            )
            norm.update(id=0, at="ts", data=norm_data)
            act_frames.append((event, norm))
        elif is_destroy:
            norm_data.update(id=0, target_id=0)
            norm.update(id=0, at="ts", data=norm_data)
            op_frames.append((event, norm))
        elif is_group:
            group_updates.append(norm_data["status"])
    assert collections.Counter(e for e, _ in act_frames) == {
        "activity.created": 3, "activity.updated": 2,
    }, (directory.name, act_frames)
    assert len(op_frames) == 1, (directory.name, op_frames)
    if directory.name == "rust":
        assert "completed" in group_updates, group_updates
    return act_frames, op_frames


def do_compare() -> None:
    php_id = json.loads((capture / "php" / "identity.json").read_text())
    rust_id = json.loads((capture / "rust" / "identity.json").read_text())
    assert php_id["empty_body"] == rust_id["empty_body"], ("Empty 200 TaskGroupData mismatch", php_id["empty_body"], rust_id["empty_body"])
    assert php_id["mcp_body"] == rust_id["mcp_body"], ("MCP 200 TaskGroupData mismatch", php_id["mcp_body"], rust_id["mcp_body"])
    assert php_id["live_body"] == rust_id["live_body"], ("Live 200 TaskGroupData mismatch", php_id["live_body"], rust_id["live_body"])

    php_act, php_op = collect_frames(capture / "php")
    rust_act, rust_op = collect_frames(capture / "rust")
    assert php_act == rust_act, ("Reverb activity mismatch", php_act, rust_act)
    assert php_op == rust_op, ("Reverb operation mismatch", php_op, rust_op)
    print("complete-reverb=matched", flush=True)


def do_outage() -> None:
    fixture = json.loads(fixture_file.read_text())
    group = fixture["switchback_group"]
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    before = db.execute("select count(*) from activity_log where command='task:complete'").fetchone()[0]
    status, body, _ = http_req("POST", f"/api/v1/tasks/{group}/complete", "{}")
    assert status == 503 and body["error"]["code"] == "tasks.gateway_unavailable", (status, body)
    after = db.execute("select count(*) from activity_log where command='task:complete'").fetchone()[0]
    gstatus = db.execute("select status from tasks where id=?", (group,)).fetchone()[0]
    db.close()
    assert after == before + 1, f"Expected +1 Activity row on outage, got {after - before}"
    assert gstatus == "settling", f"Expected group still settling after outage, got {gstatus}"


def do_switchback() -> None:
    fixture = json.loads(fixture_file.read_text())
    group = fixture["switchback_group"]
    status, body, _ = http_req("POST", f"/api/v1/tasks/{group}/complete", "{}")
    assert status == 200 and body["data"]["status"] == "completed", (status, body)


def do_cleanup() -> None:
    if not fixture_file.exists():
        return
    fixture = json.loads(fixture_file.read_text())
    for leg in fixture.get("legs", {}).values():
        ssh(f"sudo -n incus delete --project orbit-instances --force {leg['live_container']}", check=False)
    if fixture.get("db_container"):
        ssh(f"sudo -n docker rm -f {fixture['db_container']}", check=False)
    for key in ("ungranted_peer_ip", "unknown_peer_ip"):
        ip = fixture.get(key)
        if ip:
            subprocess.run(["ip", "address", "del", ip + "/32", "dev", "lo"], capture_output=True)
    subprocess.run(
        ["runuser", "-u", "orbit", "--", php_bin, str(setup_script), "cleanup"],
        cwd="/home/orbit/orbit/apps/gateway",
        input=json.dumps(fixture),
        text=True,
        capture_output=True,
        check=False,
    )


if phase == "setup":
    do_setup()
elif phase in ("php", "rust"):
    run_leg(phase)
elif phase == "compare":
    do_compare()
elif phase == "outage":
    do_outage()
elif phase == "switchback":
    do_switchback()
elif phase == "cleanup":
    do_cleanup()
else:
    raise ValueError(f"Unknown phase: {phase}")

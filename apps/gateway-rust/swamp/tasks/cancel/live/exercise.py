"""Paired live-copy proof for Tasks cancel over HTTP and MCP (PHP vs Rust)."""
import collections
import http.client
import json
from pathlib import Path
import secrets
import sqlite3
import subprocess
import sys
import time
from uuid import uuid4

capture, address, phase = sys.argv[1:]
capture = Path(capture)
fixture_file = capture / "tasks-cancel-fixture.json"
php_bin = "/opt/orbit-runtime/current/php/8.5/bin/php"
setup_script = Path(__file__).with_name("setup.php")
seed_snapshot = "instance-2/seed-f32d7019cbd0ab0c378b3154c551d0c60c553ebc"

node_ssh = [
    "runuser", "-u", "orbit", "--", "ssh", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes",
    "-oConnectTimeout=5", "-oUserKnownHostsFile=/home/orbit/.orbit/ssh/known_hosts",
    "-i", "/home/orbit/.orbit/ssh/id_ed25519", "orbit@10.45.0.2",
]
denied_ips = ("10.45.0.245", "10.45.0.246", "10.45.0.247")


def ssh(command, data=None, check=True, timeout=90):
    kwargs = {"input": data} if data is not None else {"stdin": subprocess.DEVNULL}
    result = subprocess.run(node_ssh + [command], capture_output=True, timeout=timeout, **kwargs)
    if check and result.returncode != 0:
        raise RuntimeError(f"Node command failed ({result.returncode}): {result.stderr.decode(errors='replace')[:300]}")
    return result


def http_req(method, path, body=None, request_id=None, key=None, peer=None, timeout=30):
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


def wait_operation(op_id, timeout=180):
    deadline = time.time() + timeout
    while time.time() < deadline:
        status, reply, _ = http_req("GET", f"/api/v1/operations/{op_id}")
        assert status == 200, (op_id, status, reply)
        op_status = reply["data"]["status"]
        if op_status == "succeeded":
            return reply["data"]
        if op_status in {"failed", "cancelled", "interrupted"}:
            raise AssertionError(f"Operation {op_id} ended {op_status}: {reply['data'].get('error_code')} step={reply['data'].get('failed_step')}")
        time.sleep(1.0)
    raise AssertionError(f"Operation {op_id} timed out after {timeout}s")


def do_setup():
    slug = "tc" + secrets.token_hex(4)
    password = secrets.token_hex(20)
    env = dict(**{"APP_CONFIG_CACHE": str(capture / "config.php")})
    proc = subprocess.run(
        ["runuser", "-u", "orbit", "--", "env", f"APP_CONFIG_CACHE={capture / 'config.php'}",
         php_bin, str(setup_script), slug],
        input=password.encode(), capture_output=True, timeout=20,
    )
    out = proc.stdout.decode(errors="replace")
    err = proc.stderr.decode(errors="replace")
    if proc.returncode != 0 or not out.strip().startswith("{"):
        raise RuntimeError(f"setup.php rc={proc.returncode} out={out.replace(password, '<redacted>')[:500]} err={err.replace(password, '<redacted>')[:500]}")
    fixture = json.loads(out)
    fixture["pg_password"] = password
    fixture_file.write_text(json.dumps(fixture))

    for ip in denied_ips:
        subprocess.run(["ip", "address", "add", ip + "/32", "dev", "lo"], check=True, capture_output=True)

    # Start disposable postgres:18 container on nested-app-dev
    container = fixture["db_container"]
    pg_dir = f"/home/orbit/{slug}"
    ssh(f"mkdir -m 700 {pg_dir} && sudo -n docker network create {slug}")
    ssh(f"umask 077; cat > {pg_dir}/pg.env", f"POSTGRES_USER=postgres\nPOSTGRES_PASSWORD={password}\n".encode())
    ssh(f"sudo -n docker run --detach --pull=never --network {slug} --name {container} --env-file {pg_dir}/pg.env postgres:18")
    for _ in range(60):
        if ssh(f"sudo -n docker exec {container} pg_isready -U postgres -h 127.0.0.1", check=False).returncode == 0:
            break
        time.sleep(0.5)
    else:
        raise RuntimeError("postgres:18 did not become ready")

    route_ids = []
    for leg_name in ("php", "rust"):
        leg = fixture["legs"][leg_name]
        ssh(f"sudo -n incus init --project orbit-instances orbit-instance {leg['failed_container']} -c security.idmap.isolated=true")
        # Create managed PG role and database owned by this copy
        sql = (
            f"CREATE ROLE {leg['db_user']} LOGIN PASSWORD '{secrets.token_hex(12)}';\n"
            f"CREATE DATABASE {leg['db_name']} OWNER {leg['db_user']};\n"
        ).encode()
        ssh(
            f"sudo -n docker exec -i {container} sh -c 'IFS= read -r PGPASSWORD && export PGPASSWORD && psql --no-psqlrc -h 127.0.0.1 -U postgres -d postgres -v ON_ERROR_STOP=1'",
            f"{password}\n".encode() + sql,
        )
        # Launch live Incus container from orbit-instance image and initialize git workspace as agent
        cname = leg["live_container"]
        ssh(
            f"sudo -n incus init --project orbit-instances orbit-instance {cname} -c security.idmap.isolated=true && "
            f"sudo -n incus config device override --project orbit-instances {cname} eth0 ipv4.address={leg['live_ip']} security.acls=orbitinst0-proxy && "
            f"sudo -n incus start --project orbit-instances {cname}"
        )
        init_res = ssh(
            f"sudo -n incus exec --project orbit-instances {cname} -- su -s /bin/bash agent -c "
            f"'mkdir -p /srv/workspace && cd /srv/workspace && git init -b 13.x >/dev/null && "
            f"git config user.email proof@orbit.test && git config user.name proof && "
            f"echo proof > README.md && git add README.md && git commit -m baseline >/dev/null && "
            f"echo dirty > dirty.txt && git rev-parse HEAD'"
        )
        head_sha = init_res.stdout.decode().strip().splitlines()[-1]
        assert len(head_sha) == 40, head_sha
        with sqlite3.connect("/home/orbit/.orbit/gateway.sqlite", timeout=5) as wdb:
            wdb.execute("update instances set starting_commit=? where id=?", (head_sha, leg["live_instance"]))
        # Publish a real Route for this copy via stock PHP Gateway
        status, reply, _ = http_req(
            "POST", "/api/v1/routes",
            json.dumps({"domain": leg["live_domain"], "instance_id": leg["live_instance"]}),
            request_id=str(uuid4()), key=f"route-setup-{cname}",
        )
        assert status == 202, (cname, status, reply)
        op = wait_operation(reply["data"]["id"], timeout=90)
        route_id = op["target_id"]
        route_ids.append(route_id)
        leg["route_id"] = route_id

    fixture["route_ids"] = route_ids
    fixture_file.write_text(json.dumps(fixture))


def do_cleanup():
    if not fixture_file.exists():
        return
    fixture = json.loads(fixture_file.read_text())
    slug = fixture["slug"]
    for leg_name in ("php", "rust"):
        for name in ("live_container", "failed_container"):
            cname = fixture["legs"][leg_name][name]
            ssh(f"sudo -n incus delete --force --project orbit-instances {cname}", check=False)
    ssh(f"sudo -n docker rm -fv {fixture['db_container']}", check=False)
    ssh(f"sudo -n docker network rm {slug} >/dev/null 2>&1 || true; rm -rf /home/orbit/{slug}", check=False)
    for ip in denied_ips:
        subprocess.run(["ip", "address", "del", ip + "/32", "dev", "lo"], capture_output=True)
    # Remove pg_password before sending to cleanup
    clean_payload = {k: v for k, v in fixture.items() if k != "pg_password"}
    subprocess.run(
        ["runuser", "-u", "orbit", "--", "env", f"APP_CONFIG_CACHE={capture / 'config.php'}",
         php_bin, str(setup_script), "cleanup"],
        input=json.dumps(clean_payload).encode(), capture_output=True, timeout=20,
    )


def cancel_call(db, task_id, body, expected_status, code=None, *, mcp=False, peer=None, key=None, wait_activity=True):
    request = str(uuid4())
    if mcp:
        args = {"task": task_id}
        if key is not None:
            args["Idempotency-Key"] = key
        if body and body != "{}":
            args.update(json.loads(body))
        payload = {"jsonrpc": "2.0", "id": 19, "method": "tools/call",
                   "params": {"name": "task-cancel", "arguments": args}}
        transport, reply, completed = http_req("POST", "/mcp", json.dumps(payload), request, peer=peer)
        assert transport == 200 and "result" in reply, (phase, task_id, reply)
        assert bool(reply["result"].get("isError")) == (code is not None), (phase, task_id, reply)
        reply = json.loads(reply["result"]["content"][0]["text"])
        request = reply.get("meta", {}).get("request_id", request)
    else:
        status, reply, completed = http_req("POST", f"/api/v1/tasks/{task_id}/cancel", body, request, key, peer, timeout=45)
        assert status == expected_status, (phase, task_id, status, expected_status, reply)
    if code:
        assert reply["error"]["code"] == code, (phase, task_id, code, reply)
    if wait_activity and (not mcp or "meta" in reply):
        gateway_id = db.execute("select id from nodes where wireguard_ip=?", (address,)).fetchone()[0]
        expected = [("failed" if code else "succeeded", code, gateway_id)]
        events = []
        for _ in range(80):
            events = db.execute(
                "select status, error_code, target_node_id from activity_log where command='task:cancel' and request_id=?",
                (request,),
            ).fetchall()
            if events == expected:
                break
            time.sleep(0.05)
        assert events == expected, (phase, task_id, request, expected, events)
    return completed, reply, request


def normalize_subtask(body):
    data = dict(body["data"])
    for key in ("id", "parent_id"):
        data[key] = 0
    for key in ("created_at", "updated_at", "settled_at", "ended_at"):
        if data.get(key) is not None:
            data[key] = "timestamp"
    return data


def pg_exists(fixture, query):
    container = fixture["db_container"]
    password = fixture["pg_password"]
    res = ssh(
        f"sudo -n docker exec -i {container} sh -c 'IFS= read -r PGPASSWORD && export PGPASSWORD && psql --no-psqlrc -h 127.0.0.1 -U postgres -d postgres -tA -v ON_ERROR_STOP=1'",
        f"{password}\n{query};\n".encode(),
    )
    return res.stdout.decode().strip()


def run_leg(leg_name):
    fixture = json.loads(fixture_file.read_text())
    leg = fixture["legs"][leg_name]
    db = sqlite3.connect("file:/home/orbit/.orbit/gateway.sqlite?mode=ro", uri=True)

    # Cross-runtime replay when entering Rust leg
    if leg_name == "rust":
        php_id = json.loads((capture / "php" / "identity.json").read_text())
        php_empty = fixture["legs"]["php"]["empty_group"]
        _, cross, _ = cancel_call(db, php_empty, "{}", 202, key=f"cancel-empty-{php_empty}")
        assert cross["data"]["id"] == php_id["empty_op"], (cross, php_id)

    # 1. Subtask cancel: HTTP (cancels queued PHP-owned op) and MCP (cancels queued Rust-owned op)
    sub_done, sub_reply, sub_req = cancel_call(db, leg["sub_php"], "{}", 200)
    assert sub_reply["data"]["status"] == "cancelled"
    assert db.execute("select status from operations where id=?", (leg["sub_op_php"],)).fetchone() == ("cancelled",)

    if leg_name == "php":
        # PHP asks the Rust worker over NATS to cancel a Rust-owned queued op, returning 409 until settled
        cancel_call(db, leg["sub_rust"], "{}", 409, "operation.target_busy", mcp=True)
        for _ in range(80):
            if db.execute("select status from operations where id=?", (leg["sub_op_rust"],)).fetchone() == ("cancelled",):
                break
            time.sleep(0.05)
        assert db.execute("select status from operations where id=?", (leg["sub_op_rust"],)).fetchone() == ("cancelled",)
    _, sub_mcp, _ = cancel_call(db, leg["sub_rust"], "{}", 200, mcp=True)
    assert sub_mcp["data"]["status"] == "cancelled"
    assert db.execute("select status from operations where id=?", (leg["sub_op_rust"],)).fetchone() == ("cancelled",)

    # 2. Running operations (both PHP-owned and Rust-owned) return 409 target_busy and record cancel_requested_at
    _, busy_php, _ = cancel_call(db, leg["busy_php_group"], "{}", 409, "operation.target_busy", key=f"cancel-bphp-{leg['busy_php_group']}")
    assert busy_php["error"]["details"]["operation_id"] == leg["busy_php_op"]
    assert db.execute("select cancel_requested_at is not null from operations where id=?", (leg["busy_php_op"],)).fetchone() == (1,)

    _, busy_rust, _ = cancel_call(db, leg["busy_rust_group"], "{}", 409, "operation.target_busy", key=f"cancel-brust-{leg['busy_rust_group']}")
    assert busy_rust["error"]["details"]["operation_id"] == leg["busy_rust_op"]
    assert db.execute("select cancel_requested_at is not null from operations where id=?", (leg["busy_rust_op"],)).fetchone() == (1,)

    # 3. Group without a copy: queued PHP-owned op (HTTP + MCP replay) and queued Rust-owned op
    empty_done, empty_reply, empty_req = cancel_call(db, leg["empty_group"], "{}", 202, key=f"cancel-empty-{leg['empty_group']}")
    empty_op = empty_reply["data"]["id"]
    assert empty_reply["data"]["kind"] == "tasks.cancel"
    assert empty_reply["data"]["status"] == "succeeded"
    assert db.execute("select status from operations where id=?", (leg["empty_op_php"],)).fetchone() == ("cancelled",)
    assert db.execute("select status from tasks where id=?", (leg["empty_group"],)).fetchone() == ("cancelled",)
    assert db.execute("select status from tasks where id=?", (leg["empty_child"],)).fetchone() == ("cancelled",)
    _, empty_mcp, _ = cancel_call(db, leg["empty_group"], "{}", 202, mcp=True, key=f"cancel-empty-{leg['empty_group']}")
    assert empty_mcp["operation"]["id"] == empty_op
    assert empty_mcp["poll"]["tool"] == "operation-show"
    assert db.execute("select count(*) from operations where kind='tasks.cancel' and target_id=?", (leg["empty_group"],)).fetchone() == (1,)

    if leg_name == "php":
        cancel_call(db, leg["empty_rust_op_group"], "{}", 409, "operation.target_busy", key=f"cancel-erust-stop-{leg['empty_rust_op_group']}")
        for _ in range(80):
            if db.execute("select status from operations where id=?", (leg["empty_op_rust"],)).fetchone() == ("cancelled",):
                break
            time.sleep(0.05)
        assert db.execute("select status from operations where id=?", (leg["empty_op_rust"],)).fetchone() == ("cancelled",)
    _, empty_rust_reply, _ = cancel_call(db, leg["empty_rust_op_group"], "{}", 202, key=f"cancel-erust-{leg['empty_rust_op_group']}")
    assert empty_rust_reply["data"]["status"] == "succeeded"
    assert db.execute("select status from operations where id=?", (leg["empty_op_rust"],)).fetchone() == ("cancelled",)
    assert db.execute("select status from tasks where id=?", (leg["empty_rust_op_group"],)).fetchone() == ("cancelled",)

    # 4. Validation and peer refusals
    cancel_call(db, leg["live_group"], "{}", 422, "validation.failed")  # missing Idempotency-Key
    cancel_call(db, leg["live_group"], '{"discard":"yes"}', 422, "validation.failed", key=f"cancel-bad1-{leg_name}")
    cancel_call(db, leg["live_group"], '{"unsupported":true}', 422, "validation.failed", key=f"cancel-bad2-{leg_name}")
    cancel_call(db, leg["live_group"], "{}", 403, "peer.identity_unknown", peer="10.45.0.245", key=f"cancel-p1-{leg_name}")
    cancel_call(db, leg["live_group"], "{}", 403, "peer.identity_unknown", peer="10.45.0.246", key=f"cancel-p2-{leg_name}")
    cancel_call(db, leg["live_group"], "{}", 403, "node_access.required", peer="10.45.0.247", key=f"cancel-p3-{leg_name}")

    _, recovered, _ = cancel_call(db, leg["failed_group"], '{"discard":true}', 202, key=f"cancel-failed-{leg['failed_group']}")
    recovered_destroy = recovered["data"]["result"]["destroy_operation_id"]
    assert db.execute(
        "select json_extract(input,'$.members[0].failed_creation'), json_extract(input,'$.members[0].runtime_published') from operations where id=?",
        (recovered_destroy,),
    ).fetchone() == (1, 0)
    wait_operation(recovered_destroy)
    wait_operation(recovered["data"]["id"])
    assert db.execute("select status, taskable_id from tasks where id=?", (leg["failed_group"],)).fetchone() == ("cancelled", None)
    assert db.execute("select id from instances where id=?", (leg["failed_instance"],)).fetchone() is None
    assert ssh(f"sudo -n incus info --project orbit-instances {leg['failed_container']}", check=False).returncode != 0

    # 5. Live copy with Route and managed PostgreSQL database:
    #    First verify dirty copy refuses without discard, then cancel with discard:true (HTTP admission + MCP replay + terminal settlement)
    cancel_call(db, leg["live_group"], "{}", 409, "tasks.copy_unpublished_work", key=f"cancel-dirty-{leg['live_group']}")

    live_done, live_reply, live_req = cancel_call(db, leg["live_group"], '{"discard":true}', 202, key=f"cancel-live-{leg['live_group']}")
    live_op = live_reply["data"]["id"]
    destroy_op = live_reply["data"]["result"]["destroy_operation_id"]
    assert live_reply["data"]["kind"] == "tasks.cancel"
    assert live_reply["data"]["status"] == "running"
    assert isinstance(destroy_op, int) and destroy_op > 0

    _, live_mcp, _ = cancel_call(db, leg["live_group"], '{"discard":true}', 202, mcp=True, key=f"cancel-live-{leg['live_group']}")
    assert live_mcp["operation"]["id"] == live_op
    assert db.execute("select count(*) from operations where kind='tasks.cancel' and target_id=?", (leg["live_group"],)).fetchone() == (1,)

    # Wait for the real native operation-instance-destroy workflow and parent cancel to settle
    wait_operation(destroy_op, timeout=180)
    wait_operation(live_op, timeout=60)

    # Verify fleet side-effects: task cancelled, instance gone, container gone, route gone, PG db & role gone
    assert db.execute("select status, taskable_id from tasks where id=?", (leg["live_group"],)).fetchone() == ("cancelled", None)
    assert db.execute("select count(*) from instances where id=?", (leg["live_instance"],)).fetchone() == (0,)
    assert db.execute("select count(*) from routes where domain=?", (leg["live_domain"],)).fetchone() == (0,)
    assert db.execute("select count(*) from database_connections where id=?", (leg["db_connection"],)).fetchone() == (0,)
    assert ssh(f"sudo -n incus info --project orbit-instances {leg['live_container']}", check=False).returncode != 0
    caddy = ssh("sudo -n cat /etc/caddy/Caddyfile").stdout.decode()
    assert leg["live_domain"] not in caddy, (leg_name, leg["live_domain"])
    assert pg_exists(fixture, f"select 1 from pg_database where datname='{leg['db_name']}'") == ""
    assert pg_exists(fixture, f"select 1 from pg_roles where rolname='{leg['db_user']}'") == ""

    (capture / leg_name / "identity.json").write_text(json.dumps({
        "empty_req": empty_req,
        "empty_op": empty_op,
        "empty_group": leg["empty_group"],
        "empty_done_us": empty_done,
        "live_req": live_req,
        "live_op": live_op,
        "destroy_op": destroy_op,
        "live_group": leg["live_group"],
        "live_done_us": live_done,
        "sub_req": sub_req,
        "sub_body": normalize_subtask(sub_reply),
    }))
    print(f"cancel-{leg_name}=accepted subtask=200 empty=202 live_destroy=succeeded db=dropped route=withdrawn")


def collect_frames(directory):
    identity = json.loads((directory / "identity.json").read_text())
    publishers = collections.Counter()
    if directory.name == "rust":
        publishers.update(
            tuple(json.loads(line)) for line in (capture / "rust-publishers").read_text().splitlines()
        )
    empty_out = []
    empty_group_updates = []
    live_admit = []
    for line in (directory / "frames.jsonl").read_text().splitlines():
        frame = json.loads(line)
        payload = json.loads(frame["data"])
        data = payload["data"]
        event = frame["event"]
        pub_key = ("orbit", event, payload["id"], data.get("sequence"))
        is_empty = (
            (event.startswith("activity.") and data.get("request_id") == identity["empty_req"])
            or (event.startswith("operation.") and payload["id"] == identity["empty_op"])
            or (event == "task_group.updated" and payload["id"] == identity["empty_group"])
        )
        is_live_admit = (
            (event.startswith("activity.") and data.get("request_id") == identity["live_req"])
            or (event == "operation.created" and payload["id"] in {identity["live_op"], identity["destroy_op"]})
            or (event == "operation.updated" and payload["id"] == identity["live_op"] and data.get("status") == "running")
        )
        if not (is_empty or is_live_admit):
            continue
        assert frame["channel"] == "private-orbit", frame
        if directory.name == "rust":
            done_us = identity["empty_done_us"] if is_empty else identity["live_done_us"]
            assert frame["received_us"] >= done_us, (event, frame["received_us"], done_us)
            assert publishers[pub_key] > 0, pub_key
            publishers[pub_key] -= 1
        norm = dict(payload)
        norm_data = dict(data)
        if event.startswith("activity."):
            norm_data.update(id=0, request_id="req", occurred_at="ts",
                             duration_ms=None if norm_data.get("duration_ms") is None else 0)
        elif event.startswith("operation."):
            kind_tag = "destroy" if payload["id"] == identity["destroy_op"] else "cancel"
            norm_data.update(id=0, target_id=0, _tag=kind_tag)
        elif event == "task_group.updated":
            assert norm_data["status"] == "cancelled", norm_data
            assert set(norm_data.keys()) == {"id", "status", "lines_added", "lines_deleted", "line_diff"}, norm_data
            empty_group_updates.append(norm_data["status"])
            continue
        norm.update(id=0, at="ts", data=norm_data)
        if is_empty:
            empty_out.append((event, norm))
        if is_live_admit:
            live_admit.append((event, norm))
    assert collections.Counter(e for e, _ in empty_out) == {
        "activity.created": 1, "operation.created": 1, "operation.updated": 1,
        "activity.updated": 1,
    }, empty_out
    if directory.name == "rust":
        assert empty_group_updates == ["cancelled"], empty_group_updates
    assert collections.Counter(e for e, _ in live_admit) == {
        "activity.created": 1, "operation.created": 2, "operation.updated": 1,
        "activity.updated": 1,
    }, live_admit
    return empty_out, live_admit


if phase == "setup":
    do_setup()
elif phase == "cleanup":
    do_cleanup()
elif phase in {"php", "rust"}:
    run_leg(phase)
elif phase == "compare":
    php_id = json.loads((capture / "php" / "identity.json").read_text())
    rust_id = json.loads((capture / "rust" / "identity.json").read_text())
    assert php_id["sub_body"] == rust_id["sub_body"], ("Subtask 200 mismatch", php_id["sub_body"], rust_id["sub_body"])
    php_empty, php_live = collect_frames(capture / "php")
    rust_empty, rust_live = collect_frames(capture / "rust")
    assert php_empty == rust_empty, ("Empty Reverb mismatch", php_empty, rust_empty)
    assert php_live == rust_live, ("Live admission Reverb mismatch", php_live, rust_live)
    print("cancel-reverb=matched")
elif phase == "outage":
    fixture = json.loads(fixture_file.read_text())
    db = sqlite3.connect("file:/home/orbit/.orbit/gateway.sqlite?mode=ro", uri=True)
    group = fixture["switchback_group"]
    cancel_call(db, group, "{}", 503, "tasks.gateway_unavailable", key="cancel-outage")
    assert db.execute("select count(*) from operations where kind='tasks.cancel' and target_id=?", (group,)).fetchone() == (0,)
elif phase == "switchback":
    fixture = json.loads(fixture_file.read_text())
    db = sqlite3.connect("file:/home/orbit/.orbit/gateway.sqlite?mode=ro", uri=True)
    rust_id = json.loads((capture / "rust" / "identity.json").read_text())
    rust_empty = fixture["legs"]["rust"]["empty_group"]
    _, replay, _ = cancel_call(db, rust_empty, "{}", 202, key=f"cancel-empty-{rust_empty}")
    assert replay["data"]["id"] == rust_id["empty_op"]
    group = fixture["switchback_group"]
    _, sw, _ = cancel_call(db, group, "{}", 202, key="cancel-switchback")
    assert sw["data"]["status"] == "succeeded"
    assert db.execute("select status from tasks where id=?", (group,)).fetchone() == ("cancelled",)

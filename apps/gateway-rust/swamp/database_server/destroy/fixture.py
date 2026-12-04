"""Nested fixture adapter. Emit only selected public fields and effect assertions."""
import json
import re
import secrets
import shlex
import sqlite3
import subprocess
import sys
import time
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import ProxyHandler, Request, build_opener

stage_arg, stock, candidate, scenario, phase = sys.argv[1:]
pass_through = scenario.endswith("-pass-through")
scenario = {"close-pass-through": "close", "create-pass-through": "create", "destroy-pass-through": "container", "update-pass-through": "update", "connection-destroy-pass-through": "connection-destroy", "connection-create-pass-through": "connection-create"}.get(scenario, scenario)
stage = Path(stage_arg)
assert stage.parent == Path.home() and re.fullmatch(r"mdbd-[a-f0-9]{16}", stage.name)
opener = build_opener(ProxyHandler({}))
db = sqlite3.connect(Path.home() / ".orbit/gateway.sqlite", timeout=10)
db.execute("pragma foreign_keys=on")
terminal = {"succeeded", "failed", "cancelled", "interrupted"}


def api(base, method, route, payload=None, key=None):
    headers = {"Accept": "application/json", "Content-Type": "application/json"}
    if key is not None:
        headers["Idempotency-Key"] = key
    req = Request(f"{base}/api/v1/{route}", method=method, headers=headers,
                  data=None if payload is None else json.dumps(payload).encode())
    try:
        with opener.open(req, timeout=15) as result:
            return result.status, json.load(result)["data"]
    except HTTPError as error:
        with error:
            try:
                code = json.load(error).get("error", {}).get("code")
            except json.JSONDecodeError:
                raise AssertionError(f"{method} {route}: HTTP {error.code} without a Gateway envelope") from None
            return error.code, code


def mcp_start(base, tool, selector, key, selector_name="database_server", **fields):
    req = Request(f"{base}/mcp", method="POST",
                  headers={"Accept": "application/json", "Content-Type": "application/json"},
                  data=json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                   "params": {"name": tool, "arguments": {
                                       **({selector_name: selector} if selector is not None else {}), "Idempotency-Key": key, **fields}}}).encode())
    with opener.open(req, timeout=15) as result:
        response = json.load(result)["result"]
    assert not response.get("isError"), "MCP server admission failed"
    payload = json.loads(response["content"][0]["text"])
    assert payload["poll"]["tool"] == "operation-show"
    return 202, payload["operation"]


def dispatch_fixture(base, admitted, key):
    if pass_through and base == candidate:
        subprocess.run(["php", str(stage / "dispatch-native.php"), str(admitted["id"]), key],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True, timeout=15)


def operation(identifier):
    for _ in range(180):
        code, result = api(stock, "GET", f"operations/{identifier}")
        if code == 200 and result["status"] in terminal:
            return result
        time.sleep(1)
    raise RuntimeError("no terminal receipt")


def docker(*args, stdin=None):
    ssh = Path.home() / ".orbit/ssh"
    try:
        return subprocess.run(
            ["ssh", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes", "-oConnectTimeout=10",
             "-oControlMaster=auto", "-oControlPersist=10s", f"-oControlPath={stage / 'ssh.sock'}",
             f"-oUserKnownHostsFile={ssh / 'known_hosts'}", "-i", str(ssh / "id_ed25519"),
             "orbit@10.45.0.2", shlex.join(("sudo", "-n", "docker", *args))],
            input=stdin if stdin is not None else "", text=True, capture_output=True, timeout=90,
        )
    except subprocess.TimeoutExpired as error:
        raise AssertionError(f"Docker {args[0]} {args[1]} timed out") from error


def emit(data, filename):
    encoded = json.dumps(data, sort_keys=True)
    (stage / filename).write_text(encoded + "\n")
    print(encoded)


def provision(slug, driver="redis"):
    node = db.execute("select id from nodes where name='app-dev'").fetchone()[0]
    port = 35000 + secrets.randbelow(23000)
    if scenario == "record":
        with db:
            db.execute("insert into database_servers (slug,node_id,tag,port,root_password,status,driver)"
                       " values (?,?,'8.1',?,'proof-unused','active','redis')", (slug, node, port))
    else:
        status, data = api(stock, "POST", "database-servers",
                           {"slug": slug, "node_id": node, "driver": driver, "port": port})
        assert status == 202, ("provision admission", status, data if isinstance(data, str) else None)
        assert operation(data["id"])["status"] == "succeeded", "provision terminal"
    return db.execute("select id, process_id from database_servers where slug=?", (slug,)).fetchone()


def server(base, slug):
    identifier, process = provision(slug)
    target = f"orbit-process-{process}-{slug}"
    volume = f"orbit-{slug}-data"
    route = f"database-servers/{slug}"
    old_id = None
    if process is not None:
        inspection = docker("container", "inspect", "--format", "{{.Id}}", target)
        assert inspection.returncode == 0
        old_id = inspection.stdout.strip()
        assert re.fullmatch(r"[a-f0-9]{64}", old_id)
    with db:
        db.execute("insert into database_connections (slug,driver,database_server_id) values (?,'redis',?)",
                   (f"{slug}-dependent", identifier))
    assert api(base, "DELETE", route) == (409, "database.server_in_use")
    assert db.execute("select id from database_servers where id=?", (identifier,)).fetchone() is not None
    with db:
        db.execute("delete from database_connections where slug=?", (f"{slug}-dependent",))
    if pass_through:
        status, admitted = mcp_start(base, "database-server-destroy", slug, slug)
    else:
        status, admitted = api(base, "DELETE", route, key=slug)
    assert status == 202, ("destroy admission", status, admitted if isinstance(admitted, str) else None)
    if scenario == "record":
        assert admitted["status"] == "succeeded" and admitted["sequence"] == 2
        assert admitted["input"] == {"server_id": identifier, "process_id": None, "container": None}
        assert admitted["attempts"] == 0 and admitted["poll_after_seconds"] is None
    dispatch_fixture(base, admitted, slug)
    receipt = operation(admitted["id"])
    assert receipt["kind"] == "database_server.destroy" and receipt["target_id"] == identifier
    assert receipt["status"] == "succeeded", ("destroy terminal", receipt["status"], receipt["error_code"])
    assert receipt["result"] == {"backend": "absent"}
    assert api(stock, "GET", route)[0] == 404
    if pass_through:
        keyed_status, keyed = mcp_start(base, "database-server-destroy", slug, slug)
    else:
        keyed_status, keyed = api(base, "DELETE", route, key=slug)
    assert keyed_status == 202 and keyed["id"] == admitted["id"]
    conflict = api(base, "DELETE", f"{route}-different", key=slug)
    assert conflict == (409, "operation.idempotency_conflict"), ("conflict", conflict)
    found = db.execute("select input from operations where id=?", (admitted["id"],)).fetchone()
    assert json.loads(found[0]) == {"server_id": identifier, "process_id": process,
                                    "container": target if process else None}
    if process is not None:
        assert db.execute("select id from processes where id=?", (process,)).fetchone() is None
        for selector in (target, old_id):
            gone = docker("container", "inspect", selector)
            assert gone.returncode == 1 and "No such container" in gone.stderr
        assert docker("volume", "inspect", volume).returncode == 0
    return {"http": status, "kind": receipt["kind"], "status": receipt["status"], "result": receipt["result"],
            "keyed_replay": True, "key_conflict": True, "dependent_refused": True, "record_absent": True,
            "process_absent": process is not None, "container_absent": old_id is not None,
            "volume_retained": old_id is not None}, old_id


def connection(base, slug):
    with db:
        db.execute("insert into database_connections (slug,driver,path) values (?,'sqlite',?)",
                   (slug, f"/tmp/{slug}.sqlite"))
    status, data = api(base, "DELETE", f"database-connections/{slug}", key=slug)
    operations = db.execute("select id from operations where idempotency_key=?", (slug,)).fetchall()
    assert not operations
    exists = db.execute("select id from database_connections where slug=?", (slug,)).fetchone()
    if status == 200:
        assert data["slug"] == slug and data["driver"] == "sqlite" and data["server"] is None
        assert exists is None
    error_family, _, reason = data.partition(".") if isinstance(data, str) else (None, None, None)
    return {"http": status, "record_absent": exists is None,
            "error_family": error_family, "reason": reason}


def close(base, slug):
    identifier, process = provision(slug)
    target = f"orbit-process-{process}-{slug}"
    port = db.execute("select port from database_servers where id=?", (identifier,)).fetchone()[0]
    php = r'require "vendor/autoload.php"; $app = require "bootstrap/app.php"; $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap(); echo App\Models\DatabaseServer::where("slug", $argv[1])->firstOrFail()->root_password;'
    password = subprocess.run(["php", "-r", php, slug], cwd=Path.home() / "orbit/apps/gateway",
                              capture_output=True, text=True, timeout=15, check=True).stdout
    assert re.fullmatch(r"[A-Za-z0-9+/=_-]+", password)
    before = docker("exec", "-i", target, "valkey-cli", "--raw",
                    stdin=f"AUTH default {password}\nACL SETUSER default nopass\nACL SAVE\n")
    assert before.returncode == 0 and before.stdout.splitlines() == ["OK", "OK", "OK"]
    with db:
        db.execute("update database_servers set default_open=1 where id=?", (identifier,))

    def ping(commands):
        return subprocess.run(["valkey-cli", "--raw", "-h", "10.45.0.2", "-p", str(port)],
                              input=commands, capture_output=True, text=True, timeout=10,
                              check=True).stdout.splitlines()

    assert ping("PING\n") == ["PONG"]
    route = f"database-servers/{slug}"
    encrypt = r'require "vendor/autoload.php"; $app = require "bootstrap/app.php"; $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap(); echo Illuminate\Support\Facades\Crypt::encryptString(" ");'
    blank = subprocess.run(["php", "-r", encrypt], cwd=Path.home() / "orbit/apps/gateway",
                           capture_output=True, text=True, timeout=15, check=True).stdout
    dependent = f"{slug}-dependent"
    with db:
        db.execute("insert into database_connections (slug,driver,database_server_id,password) values (?,'redis',?,?)",
                   (dependent, identifier, blank))
    assert api(base, "PATCH", route, {"require_password": True}) == (409, "database.server_in_use")
    assert ping("PING\n") == ["PONG"]
    with db:
        db.execute("delete from database_connections where slug=?", (dependent,))
    status, admitted = api(base, "PATCH", route, {"require_password": True}, key=slug)
    assert status == 202, ("close admission", status, admitted if isinstance(admitted, str) else None)
    dispatch_fixture(base, admitted, slug)
    receipt = operation(admitted["id"])
    assert receipt["status"] == "succeeded", ("close receipt", receipt["status"], receipt["error_code"], receipt.get("failed_step"))
    assert receipt["kind"] == "database_server.close" and receipt["target_id"] == identifier
    assert receipt["result"] == {"default_open": False}
    assert db.execute("select default_open from database_servers where id=?", (identifier,)).fetchone() == (0,)
    assert ping("PING\n")[0].startswith("NOAUTH ")
    assert ping(f"AUTH default {password}\nPING\n") == ["OK", "PONG"]
    replay, same = api(base, "PATCH", route, {"require_password": True}, key=slug)
    assert replay == 202 and same["id"] == admitted["id"]
    owner = db.execute("select json_extract(state,'$.engine.owner') from operations where id=?",
                       (admitted["id"],)).fetchone()[0]
    result = {"http": status, "kind": receipt["kind"], "status": receipt["status"],
              "result": receipt["result"], "published_noauth": True, "authenticated_ping": True,
              "keyed_replay": True, "blank_password_refused": True}
    evidence = {"server": result, "operation_id": admitted["id"], "owner": owner or "php"}
    if pass_through:
        evidence["admission"] = "rust" if base == candidate else "php"
    if base == candidate and not pass_through:
        assert owner == "rust"
        rows = db.execute(
            "select action,status,first_order_expires_ms,output from operation_engine_steps where operation_id=? order by id",
            (admitted["id"],),
        ).fetchall()
        assert [(action, status) for action, status, _, _ in rows] == [
            ("docker.container.read", "done"), ("valkey.acl_user.ensure", "done"),
            ("valkey.endpoint.read", "done")]
        assert all(expiry and output for _, _, expiry, output in rows)
        evidence["receipted_actions"] = [action for action, _, _, _ in rows]
    else:
        assert owner is None
    ready_key = f"{slug}-ready"
    if pass_through:
        ready_http, ready = mcp_start(base, "database-server-update", slug, ready_key, require_password=True)
    else:
        ready_http, ready = api(base, "PATCH", route, {"require_password": True}, key=ready_key)
    assert ready_http == 202, ("closed server admission", ready_http)
    assert ready["id"] != admitted["id"]
    dispatch_fixture(base, ready, ready_key)
    readiness = operation(ready["id"])
    assert readiness["kind"] == "database_server.close"
    assert readiness["status"] == "succeeded", ("closed server receipt", readiness["error_code"])
    assert readiness["result"] == {"default_open": False}
    ready_owner = db.execute("select json_extract(state,'$.engine.owner') from operations where id=?",
                             (ready["id"],)).fetchone()[0]
    assert ready_owner is None
    result["already_closed"] = {"http": ready_http, "kind": readiness["kind"],
                                "status": readiness["status"], "result": readiness["result"]}
    if not pass_through:
        result["already_closed"]["owner"] = "php"
    return evidence


def create(base, slug):
    node, address = db.execute("select id,wireguard_ip from nodes where name='app-dev'").fetchone()
    port = 35000 + secrets.randbelow(23000)
    volume = f"orbit-{slug}-data"
    assert docker("volume", "ls", "-q", "--filter", f"name=^{volume}$").stdout == ""
    assert db.execute("select id from database_servers where slug=?", (slug,)).fetchone() is None
    payload = {"slug": slug, "node_id": node, "driver": "redis", "port": port}
    started = time.monotonic()
    status, admitted = api(base, "POST", "database-servers", payload, key=slug)
    assert status == 202, ("create admission", status, admitted if isinstance(admitted, str) else None)
    if pass_through:
        dispatch_fixture(base, admitted, slug)
    receipt = operation(admitted["id"])
    elapsed = round((time.monotonic() - started) * 1000)
    assert receipt["status"] == "succeeded", ("create receipt", receipt["status"], receipt["error_code"], receipt.get("failed_step"))
    assert receipt["kind"] == "database_server.create" and receipt["result"] == {"backend": "active"}
    assert admitted["kind"] == receipt["kind"] and admitted["target_type"] == "database_server"
    if pass_through:
        replay, same = mcp_start(base, "database-server-create", None, slug, **payload)
    else:
        replay, same = api(base, "POST", "database-servers", payload, key=slug)
    assert replay == 202 and same["id"] == admitted["id"]
    assert api(base, "POST", "database-servers", {**payload, "port": port + 1}, key=slug) == (409, "operation.idempotency_conflict")

    record = db.execute(
        "select s.id,p.id,s.status,p.status,s.default_open,s.private_endpoints_managed,p.runtime_config "
        "from database_servers s join processes p on p.id=s.process_id where s.slug=?", (slug,),
    ).fetchone()
    identifier, process, server_status, process_status, default_open, managed, config = record
    assert receipt["target_id"] == identifier and (server_status, process_status, default_open, managed) == ("active", "active", 0, 1)
    target = f"orbit-process-{process}-{slug}"
    inspection = docker("container", "inspect", target)
    assert inspection.returncode == 0
    run, = json.loads(inspection.stdout)
    assert run["State"]["Health"]["Status"] == "healthy"
    mount, = run["Mounts"]
    assert (mount["Name"], mount["Destination"], mount["RW"]) == (volume, "/data", True)
    assert run["HostConfig"]["RestartPolicy"]["Name"] == "unless-stopped"
    config = json.loads(config)
    assert config["environment"] == [] and run["Config"]["Cmd"] == config["command"]
    assert run["Config"]["WorkingDir"] == "/data"
    assert sorted(f"{b['HostIp']}:{b['HostPort']}:6379" for b in run["NetworkSettings"]["Ports"]["6379/tcp"]) == sorted(config["ports"])
    assert address + f":{port}:6379" in config["ports"]
    php = r'require "vendor/autoload.php"; $app = require "bootstrap/app.php"; $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap(); $server = App\Models\DatabaseServer::where("slug", $argv[1])->firstOrFail(); $process = $server->process; $target = app(App\Domain\Processes\ProcessTargetResolver::class)->forNodeAdmission($server->node); echo json_encode([$server->root_password, (new App\Infrastructure\Processes\DockerProcessRenderer)->specHash($process, $target)]);'
    password, spec = json.loads(subprocess.run(
        ["php", "-r", php, slug], cwd=Path.home() / "orbit/apps/gateway",
        capture_output=True, text=True, timeout=15, check=True,
    ).stdout)
    assert run["Config"]["Labels"]["orbit.process.spec"] == spec
    assert password and all(password not in pair for pair in run["Config"]["Env"])
    assert password not in json.dumps(admitted) and password not in json.dumps(receipt)
    acl_mode = docker("exec", target, "stat", "-c", "%a", "/data/users.acl")
    assert acl_mode.returncode == 0 and acl_mode.stdout.strip() == "600"

    def ping(commands):
        return subprocess.run(["valkey-cli", "--raw", "-h", address, "-p", str(port)],
                              input=commands, capture_output=True, text=True, timeout=10,
                              check=True).stdout.splitlines()
    assert ping("PING\n")[0].startswith("NOAUTH ")
    assert ping(f"AUTH default {password}\nPING\n") == ["OK", "PONG"]

    owner = db.execute("select json_extract(state,'$.engine.owner') from operations where id=?",
                       (admitted["id"],)).fetchone()[0]
    common = {"http": status, "kind": receipt["kind"], "status": receipt["status"],
              "result": receipt["result"], "server_active": True, "process_active": True,
              "private_publication": True, "healthy": True, "dedicated_mount": True,
              "php_spec_hash_matches": True, "private_acl": True, "credential_redacted": True,
              "published_noauth": True, "authenticated_ping": True, "keyed_replay": True}
    evidence = {"server": common, "operation_id": admitted["id"], "owner": owner or "php", "elapsed_ms": elapsed}
    if pass_through:
        assert owner is None
        evidence["admission"] = "rust" if base == candidate else "php"
    elif base == candidate:
        assert owner == "rust"
        rows = db.execute(
            "select action,status,first_order_expires_ms,output from operation_engine_steps where operation_id=? order by id",
            (admitted["id"],),
        ).fetchall()
        assert [(action, status) for action, status, _, _ in rows] == [(action, "done") for action in [
            "docker.image.ensure", "docker.volume.dedicated", "valkey.acl_file.create",
            "docker.container.configured.create", "docker.container.configured.health",
            "valkey.endpoint.read", "valkey.endpoint.authenticate",
        ]]
        assert all(expiry and output and password not in output for _, _, expiry, output in rows)
        identity = {"id": run["Id"], "started_at": run["State"]["StartedAt"]}
        assert all(json.loads(output) == identity for _, _, _, output in rows[3:])
        evidence["receipted_actions"] = [action for action, _, _, _ in rows]
    else:
        assert owner is None
    return evidence


def update(base, slug):
    server, _ = provision(slug)
    connection_slug = f"{slug}-dependent"
    node, address, port = db.execute(
        "select n.id,n.wireguard_ip,s.port from database_servers s join nodes n on n.id=s.node_id where s.id=?",
        (server,),
    ).fetchone()
    with db:
        cursor = db.execute(
            """insert into database_connections (slug,driver,database_server_id,node_id,host,port,"database")
               values (?,'redis',?,?,?,?,'0')""",
            (connection_slug, server, node, address, port),
        )
        connection_id = cursor.lastrowid
    route = f"database-connections/{connection_slug}"
    status, admitted = api(base, "PATCH", route, {"database": "2"}, key=slug)
    assert status == 202, ("managed update admission", status, admitted if isinstance(admitted, str) else None)
    dispatch_fixture(base, admitted, slug)
    receipt = operation(admitted["id"])
    assert receipt["status"] == "succeeded", ("managed update receipt", receipt["error_code"], receipt.get("failed_step"))
    assert receipt["kind"] == "database.update" and receipt["target_id"] == connection_id
    assert receipt["result"] == {"backend": "active"}
    assert api(stock, "GET", route)[1]["database"] == "2"
    replay, same = mcp_start(
        base, "database-update", connection_slug, slug, selector_name="database_connection", database="2",
    )
    assert replay == 202 and same["id"] == admitted["id"]
    return {
        "server": {"status": "succeeded", "database": "2", "keyed_mcp_replay": True},
        "operation_id": admitted["id"], "admission": "rust" if base == candidate else "php",
    }


def destroy_connection(base, slug):
    server, process = provision(slug)
    connection_slug = f"{slug}-dependent"
    username = "fixture-user"
    container = f"orbit-process-{process}-{slug}"
    php = r'require "vendor/autoload.php"; $app = require "bootstrap/app.php"; $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap(); echo App\Models\DatabaseServer::where("slug", $argv[1])->firstOrFail()->root_password;'
    password = subprocess.run(["php", "-r", php, slug], cwd=Path.home() / "orbit/apps/gateway",
                              capture_output=True, text=True, timeout=15, check=True).stdout

    def acl(*commands):
        return docker("exec", "-i", container, "valkey-cli", "--raw",
                      stdin=f"AUTH default {password}\n" + "\n".join(commands) + "\n")

    assert acl(f"ACL SETUSER {username} on nopass ~* +ping", "ACL SAVE").stdout.splitlines() == ["OK", "OK", "OK"]
    with db:
        cursor = db.execute(
            "insert into database_connections (slug,driver,database_server_id,username) values (?,'redis',?,?)",
            (connection_slug, server, username),
        )
        connection_id = cursor.lastrowid
    assert "on" in acl(f"ACL GETUSER {username}").stdout.splitlines()
    route = f"database-connections/{connection_slug}"
    status, admitted = api(base, "DELETE", route, key=slug)
    assert status == 202, ("managed destroy admission", status, admitted if isinstance(admitted, str) else None)
    dispatch_fixture(base, admitted, slug)
    receipt = operation(admitted["id"])
    assert receipt["status"] == "succeeded", ("managed destroy receipt", receipt["error_code"], receipt.get("failed_step"))
    assert receipt["kind"] == "database.destroy" and receipt["target_id"] == server
    assert receipt["result"] == {"backend": "absent"}
    assert api(stock, "GET", route)[0] == 404
    assert acl(f"ACL GETUSER {username}").stdout.strip() == "OK"
    replay, same = mcp_start(base, "database-destroy", connection_slug, slug, selector_name="database_connection")
    assert replay == 202 and same["id"] == admitted["id"]
    return {
        "server": {"status": "succeeded", "record_absent": True, "acl_absent": True, "keyed_mcp_replay": True},
        "operation_id": admitted["id"], "admission": "rust" if base == candidate else "php",
        "deleted_connection_id": connection_id,
    }


def create_connection(base, slug):
    server, process = provision(slug, driver="pgsql")
    connection_slug = f"{slug}-dependent"
    body = {"slug": connection_slug, "server": slug, "locale": "C"}
    status, admitted = api(base, "POST", "database-connections", body, key=slug)
    assert status == 202, ("managed create admission", status, admitted if isinstance(admitted, str) else None)
    dispatch_fixture(base, admitted, slug)
    receipt = operation(admitted["id"])
    assert receipt["status"] == "succeeded", ("managed create receipt", receipt["error_code"], receipt.get("failed_step"))
    assert receipt["kind"] == "database.create" and receipt["target_id"] == server
    status, record = api(stock, "GET", f"database-connections/{connection_slug}")
    assert status == 200 and record["server"] == slug and record["locale"] == "C" and record["has_password"]
    identifier = record["database"]
    assert re.fullmatch(r"[a-z0-9_]+", identifier)
    catalog = docker("exec", "--user", "postgres", f"orbit-process-{process}-{slug}",
                     "psql", "-At", "-d", "postgres", "-c",
                     f"select datname from pg_database where datname='{identifier}'")
    assert catalog.returncode == 0 and catalog.stdout.strip() == identifier
    replay, same = mcp_start(base, "database-create", None, slug, **body)
    assert replay == 202 and same["id"] == admitted["id"]
    registration, local = api(base, "POST", "database-connections",
                              {"slug": f"{slug}-direct", "driver": "sqlite", "path": f"/tmp/{slug}.sqlite"})
    assert registration == 201 and local["slug"] == f"{slug}-direct" and local["server"] is None
    return {
        "server": {"status": "succeeded", "database_present": True, "keyed_mcp_replay": True, "direct_registration": True},
        "operation_id": admitted["id"], "admission": "rust" if base == candidate else "php",
        "connection_id": record["id"],
    }


def compare_events(leg, slug, capture):
    operations = dict(db.execute(
        "select id,request_id from operations where idempotency_key in (?,?)",
        (slug, f"{slug}-ready"),
    ))
    assert len(operations) == (2 if scenario == "close" else 1)
    request_ids = {request: number for number, request in enumerate(operations.values(), 1)}
    ids = {identifier: number for number, identifier in enumerate(operations, 1)}
    record = (db.execute("select id from database_connections where slug=?", (f"{slug}-dependent",)).fetchone()[0]
              if scenario in ("update", "connection-create") else
              json.loads((stage / f"{leg}.json").read_text())["deleted_connection_id"]
              if scenario == "connection-destroy" else None)
    record_event = {"update": "database.updated", "connection-create": "database.created"}.get(scenario, "database.deleted")
    for _ in range(50):
        records = []
        if (capture / "frames.jsonl").exists():
            for line in (capture / "frames.jsonl").read_text().splitlines():
                frame = json.loads(line)
                if frame["channel"] != "private-orbit":
                    continue
                notice = json.loads(frame["data"])
                data = notice["data"]
                event = frame["event"]
                if event.startswith("operation.") and notice["id"] in ids:
                    notice["id"] = data["id"] = ids[notice["id"]]
                    data["target_id"] = "server"
                elif event.startswith("activity.") and data["request_id"] in request_ids:
                    notice["id"] = data["id"] = request_ids[data["request_id"]]
                    data["request_id"] = notice["id"]
                    data["occurred_at"] = "timestamp"
                    if data["duration_ms"] is not None:
                        data["duration_ms"] = 0
                elif event == record_event and notice["id"] == record:
                    notice["id"] = data["id"] = "connection"
                    data["slug"] = "connection"
                    if scenario in ("update", "connection-create"):
                        data["server"] = "server"
                        data["port"] = "published-port"
                    if scenario == "update":
                        assert data["database"] == "2" and not data["has_password"]
                    if scenario == "connection-create":
                        assert data["locale"] == "C" and data["has_password"]
                        data["database"] = "database"
                        data["username"] = "owner"
                else:
                    continue
                notice["at"] = "timestamp"
                records.append(notice)
        if sum(item["type"] == "operation.updated" and item["data"]["status"] == "succeeded"
               for item in records) == len(operations) and (
            record is None or any(item["type"] == record_event for item in records)
        ):
            break
        time.sleep(0.1)
    for event in ("operation.created", "activity.created", "activity.updated"):
        assert sum(item["type"] == event for item in records) == len(operations), f"{leg} {event} count"
    assert sum(item["type"] == "operation.updated" and item["data"]["status"] == "succeeded"
               for item in records) == len(operations), "terminal Reverb event"
    if record is not None:
        assert sum(item["type"] == record_event for item in records) == 1, "record Reverb event"
    records.sort(key=lambda item: (item["type"], item["id"], item["data"].get("sequence", 0)))
    for identifier, normalized in ids.items():
        changes = [item["data"] for item in records
                   if item["type"].startswith("operation.") and item["id"] == normalized]
        sequences = [change["sequence"] for change in changes]
        assert sequences == sorted(set(sequences)), "Operation event sequences must strictly increase"
        terminal_sequence, terminal_status = db.execute("select sequence,status from operations where id=?",
                                                        (identifier,)).fetchone()
        assert changes[-1]["status"] == terminal_status == "succeeded"
        assert sequences[-1] <= terminal_sequence, "Reverb cannot lead the persisted Operation"
        changes[-1]["sequence"] = "terminal"
    (stage / f"{leg}-broadcast.json").write_text(json.dumps(records) + "\n")


def with_subscriber(runtime, listener):
    if not pass_through:
        exercise(runtime, listener)
        return
    assert stock != candidate, "the two legs must use different listeners"
    capture = stage / f"{runtime}-reverb"
    capture.mkdir(mode=0o700)
    address = (stage / "reverb-address").read_text().strip()
    with (capture / "subscriber.log").open("w") as log:
        process = subprocess.Popen(
            ["php", str(stage / "subscriber.php"), str(capture), stock, address, address,
             str(Path.home() / ".orbit/ca/root.pem")],
            cwd=Path.home() / "orbit/apps/gateway", stdout=subprocess.DEVNULL, stderr=log,
        )
        try:
            for _ in range(100):
                if (capture / "subscribed-private-orbit").exists():
                    assert (capture / "unauthorized-denied").exists()
                    break
                assert process.poll() is None, "Reverb subscriber exited"
                time.sleep(0.1)
            else:
                raise AssertionError("Reverb subscription timed out")
            exercise(runtime, listener)
            compare_events(runtime, f"{stage.name}-{runtime}", capture)
        finally:
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=5)


def exercise(runtime, listener):
    if scenario == "connection-create":
        emit(create_connection(listener, f"{stage.name}-{runtime}"), f"{runtime}.json")
        return
    if scenario == "connection-destroy":
        emit(destroy_connection(listener, f"{stage.name}-{runtime}"), f"{runtime}.json")
        return
    if scenario == "update":
        emit(update(listener, f"{stage.name}-{runtime}"), f"{runtime}.json")
        return
    if scenario == "create":
        emit(create(listener, f"{stage.name}-{runtime}"), f"{runtime}.json")
        return
    if scenario == "close":
        emit(close(listener, f"{stage.name}-{runtime}"), f"{runtime}.json")
        return
    snapshot, expected_id = server(listener, f"{stage.name}-{runtime}")
    evidence = {"server": snapshot}
    if scenario == "container" and runtime == "rust" and not pass_through:
        rows = db.execute(
            "select s.action,s.status,s.output,o.state from operation_engine_steps s "
            "join operations o on o.id=s.operation_id where o.idempotency_key=? order by s.id",
            (stage.name + "-rust",),
        ).fetchall()
        assert [(action, status) for action, status, _, _ in rows] == [
            ("docker.container.read", "done"), ("docker.container.ensure", "done")]
        assert json.loads(rows[0][2])["expected_id"] == expected_id
        assert json.loads(rows[1][2]) == {"backend": "absent"}
        assert json.loads(rows[1][3])["engine"]["owner"] == "rust"
        evidence["receipted_actions"] = [action for action, _, _, _ in rows]
    if pass_through:
        evidence["native_pass_through"] = True
    if scenario == "record":
        evidence["connection"] = connection(listener, f"{stage.name}-conn-{runtime}")
    emit(evidence, f"{runtime}.json")


def compare():
    php, rust = (json.loads((stage / f"{runtime}.json").read_text()) for runtime in ("php", "rust"))
    assert php["server"] == rust["server"]
    data = {"scenario": scenario, "stock": php["server"], "candidate": rust["server"], "matched": True}
    if scenario in ("close", "create", "update", "connection-destroy", "connection-create"):
        data["operation_ids"] = {"php": php["operation_id"], "rust": rust["operation_id"]}
        if pass_through:
            data["admission"] = {"stock": php["admission"], "candidate": rust["admission"]}
        else:
            data["owners"] = {"stock": php["owner"], "candidate": rust["owner"]}
        if not pass_through:
            data["receipted_actions"] = rust["receipted_actions"]
        if scenario == "create":
            data["elapsed_ms"] = {"stock": php["elapsed_ms"], "candidate": rust["elapsed_ms"]}
    elif scenario == "container":
        if not pass_through:
            data["receipted_actions"] = rust["receipted_actions"]
    else:
        stock_connection, rust_connection = php["connection"], rust["connection"]
        assert stock_connection == {"http": 200, "record_absent": True, "error_family": None, "reason": None}
        data["database.destroy_unmanaged"] = {"stock": stock_connection, "candidate": rust_connection,
                                              "matched": stock_connection == rust_connection}
    if pass_through:
        php_events, rust_events = (json.loads((stage / f"{leg}-broadcast.json").read_text()) for leg in ("php", "rust"))
        if scenario in ("update", "connection-destroy", "connection-create"):
            # Swamp progress reaches the two Gateway writers on independent schedules.
            for index, events in enumerate((php_events, rust_events)):
                stable = [item for item in events if item["type"] != "operation.updated"
                          or item["data"]["status"] == "succeeded"]
                if index == 0:
                    php_events = stable
                else:
                    rust_events = stable
        assert php_events == rust_events, "Database Reverb payloads differed"
        data["reverb_frames_per_runtime"] = len(php_events)
    emit(data, "comparison.json")

def cleanup():
    for runtime in ("php", "rust"):
        slug = f"{stage.name}-{runtime}"
        if scenario == "connection-create" and db.execute(
            "select id from database_connections where slug=?", (f"{slug}-dependent",),
        ).fetchone() is not None:
            code, admitted = api(stock, "DELETE", f"database-connections/{slug}-dependent")
            assert code == 202 and operation(admitted["id"])["status"] == "succeeded"
        with db:
            db.execute("delete from database_connections where slug in (?,?,?)",
                       (f"{stage.name}-conn-{runtime}", f"{slug}-dependent", f"{slug}-direct"))
        row = db.execute("select id, process_id from database_servers where slug=?", (slug,)).fetchone()
        if row is not None:
            status, admitted = api(stock, "DELETE", f"database-servers/{slug}")
            assert status == 202, ("cleanup admission", status, admitted if isinstance(admitted, str) else None)
            assert operation(admitted["id"])["status"] == "succeeded"
        if scenario != "record":
            volume = f"orbit-{slug}-data"
            listed = docker("volume", "ls", "-q", "--filter", f"name=^{volume}$")
            assert listed.returncode == 0
            if listed.stdout.strip() == volume:
                assert docker("volume", "rm", volume).returncode == 0
            assert docker("volume", "ls", "-q", "--filter", f"name=^{volume}$").stdout == ""
            listed = docker("container", "ls", "-aq", "--filter", f"name={slug}$")
            assert listed.returncode == 0 and not listed.stdout.strip()
        if scenario == "create":
            assert db.execute("select id from processes where name=?", (slug,)).fetchone() is None
        assert db.execute("select id from database_servers where slug=?", (slug,)).fetchone() is None
        assert db.execute("select id from database_connections where slug=?",
                          (f"{stage.name}-conn-{runtime}",)).fetchone() is None
    emit({"leftovers": 0}, "cleanup.json")


try:
    {"stock": lambda: with_subscriber("php", stock), "candidate": lambda: with_subscriber("rust", candidate),
     "compare": compare, "cleanup": cleanup}[phase]()
except Exception as error:
    line = __import__("traceback").extract_tb(error.__traceback__)[-1].lineno
    emit({"failure": type(error).__name__, "line": line,
          "assertion": str(error) if isinstance(error, AssertionError) else None}, f"{phase}-failure.json")
    sys.exit(1)

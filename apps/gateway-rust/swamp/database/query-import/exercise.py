"""Public HTTP/MCP comparison using independent databases on the nested Node."""
import gzip
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import secrets
import sqlite3
import subprocess
import sys
import time
from uuid import uuid4

state, host, phase = sys.argv[1:]
state = Path(state)
name_file = state / "database-fixture"
node = [
    "runuser", "-u", "orbit", "--", "ssh", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes",
    "-oConnectTimeout=5", "-oUserKnownHostsFile=/home/orbit/.orbit/ssh/known_hosts",
    "-i", "/home/orbit/.orbit/ssh/id_ed25519", "orbit@10.45.0.2",
]
db = sqlite3.connect("/home/orbit/.orbit/gateway.sqlite", timeout=5)
denied = (("10.45.0.245", None, "peer.identity_unknown"),
          ("10.45.0.246", "failed", "peer.identity_unknown"),
          ("10.45.0.247", "active", "node_access.required"))


def ssh(command, data=None, check=True):
    result = subprocess.run(node + [command], input=data, capture_output=True, timeout=60)
    if check and result.returncode:
        raise RuntimeError("Node fixture command failed")
    return result


def setup():
    name = "db-proof-" + secrets.token_hex(5)
    name_file.write_text(name)
    password = secrets.token_hex(24)
    php = "/opt/orbit-runtime/current/php/8.5/bin/php"
    script = Path(__file__).with_name("setup.php")
    fixture = subprocess.run(["runuser", "-u", "orbit", "--", php, str(script), name],
                             input=password.encode(), capture_output=True, timeout=10)
    if fixture.returncode != 0:
        raise RuntimeError("Database records could not be staged")
    rows = dict(line.split() for line in fixture.stdout.decode().splitlines())
    (state / "database-containers").write_text(json.dumps(rows))
    ssh(f"mkdir -m 700 /home/orbit/{name}; sudo -n docker network create {name}")
    for driver, container in rows.items():
        pg = driver == "pgsql"
        image = "postgres:18" if pg else "mysql:8.4"
        directory = f"/home/orbit/{name}"
        env = f"POSTGRES_USER=fixture\nPOSTGRES_PASSWORD={password}\n" if pg else f"MYSQL_ROOT_PASSWORD={password}\nMYSQL_USER=fixture\nMYSQL_PASSWORD={password}\nMYSQL_DATABASE=fixture\n"
        ssh(f"umask 077; cat > {directory}/{driver}.env", env.encode())
        ssh(f"sudo -n docker run --detach --pull=never --network {name} --name {container} --env-file {directory}/{driver}.env {image}")
        ready = f"pg_isready -U fixture -h 127.0.0.1" if pg else '''sh -c 'MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysql -h127.0.0.1 -sNe "SELECT 1"' '''
        for _ in range(60):
            if ssh(f"sudo -n docker exec {container} {ready}", check=False).returncode == 0:
                break
            time.sleep(.5)
        else:
            raise RuntimeError(f"{driver} did not start")
        if pg:
            ssh(f"sudo -n docker exec {container} createdb -U fixture proof_php")
            ssh(f"sudo -n docker exec {container} createdb -U fixture proof_rust")
        else:
            sql = b"CREATE DATABASE proof_php; CREATE DATABASE proof_rust; GRANT ALL ON proof_php.* TO 'fixture'@'%'; GRANT ALL ON proof_rust.* TO 'fixture'@'%';"
            ssh(f"""sudo -n docker exec -i {container} sh -c 'MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysql'""", sql)
    for address, status, _ in denied:
        subprocess.run(["ip", "address", "add", address + "/32", "dev", "lo"], check=True, capture_output=True)
        if status is not None:
            with db:
                db.execute("insert into nodes(name,status,public_ssh_host,wireguard_ip) values(?,?,?,?)",
                           (name + "-" + status, status, address, address))
    # Large in memory and on disk as plain SQL. The gzip also expands beyond the old candidate limit.
    dump = b"CREATE TABLE sample (id integer primary key);\nINSERT INTO sample VALUES (1);\n"
    dump += b"-- bounded fixture padding\n" * 100_000
    ssh(f"cat > /home/orbit/{name}/large.sql", dump)
    ssh(f"cat > /home/orbit/{name}/large.sql.gz", gzip.compress(dump))


def clean():
    if not name_file.exists():
        return
    name = name_file.read_text()
    if (state / "database-containers").exists():
        for container in json.loads((state / "database-containers").read_text()).values():
            ssh(f"sudo -n docker rm -fv {container}", check=False)
    ssh(f"sudo -n docker network rm {name} >/dev/null 2>&1 || true; rm -rf /home/orbit/{name}")
    for address, _, _ in denied:
        subprocess.run(["ip", "address", "del", address + "/32", "dev", "lo"], capture_output=True)
    with db:
        db.execute("delete from nodes where name in (?,?)", (name + "-failed", name + "-active"))
        db.execute("delete from database_connections where slug glob ?", (name + "-*",))
        db.execute("delete from database_servers where slug glob ?", (name + "-*",))
        db.execute("delete from processes where name glob ?", (name + "-*",))


def http(path, body=None, request_id=None, key=None, peer=None):
    connection = HTTPConnection(host, 18080, timeout=15, source_address=(peer, 0) if peer else None)
    if body is None:
        headers = {"Accept": "application/json"}
    else:
        headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
    if request_id:
        headers["X-Orbit-Request-Id"] = request_id
    if key:
        headers["Idempotency-Key"] = key
    connection.request("POST" if body is not None else "GET", path,
                       json.dumps(body) if body is not None else None, headers)
    response = connection.getresponse()
    content = response.read().decode()
    connection.close()
    if content.startswith("data:"):
        content = next(line[5:] for line in content.splitlines() if line.startswith("data:"))
    try:
        return response.status, json.loads(content)
    except ValueError as error:
        raise RuntimeError(f"Expected JSON from {path}: HTTP {response.status}, {len(content)} bytes") from error


def send(slug, action, fields, *, key=None, mcp=False, expected=202, error=None, peer=None):
    request = str(uuid4())
    if mcp:
        arguments = {"database_connection": slug, **fields}
        if key:
            arguments["Idempotency-Key"] = key
        status, response = http("/mcp", {
            "jsonrpc": "2.0", "id": 13, "method": "tools/call",
            "params": {"name": f"database-{action}", "arguments": arguments},
        }, request_id=request)
        assert status == 200 and "result" in response, "MCP reply"
        result = response["result"]
        assert bool(result.get("isError")) == (error is not None), "MCP tool status"
        response = json.loads(result["content"][0]["text"])
    else:
        status, response = http(f"/api/v1/database-connections/{slug}/{action}", fields, request, key, peer)
        assert status == expected, (action, status, expected, response.get("error", {}).get("code"))
    audit = db.execute("select command,status,error_code,json_type(properties,'$.input') from activity_log where request_id=? and command=?",
                       (response.get("meta", {}).get("request_id", request), f"database:{action}")).fetchall()
    if not mcp:
        assert [row[:3] for row in audit] == [(f"database:{action}", "succeeded" if error is None else "failed", error)], (action, audit)
    if action == "query":
        assert all(row[3] == "array" for row in audit), (action, "SQL Activity input was retained")
    if error is not None:
        assert response["error"]["code"] == error, response["error"].get("code")
        return None
    data = response["operation" if mcp else "data"]
    if mcp:
        assert len(audit) == 1, (action, "MCP Activity")
    return data["id"]


def until(marker):
    for _ in range(100):
        if marker.exists():
            return
        time.sleep(.05)
    raise RuntimeError(f"Missing Reverb subscription {marker.name}")


def start(capture, slug, action, fields, **options):
    # A private Operation subscription can only be authorized once the ID exists.
    horizon = ["systemctl", "kill", "--kill-whom=all", "orbit-gateway-horizon.service"]
    subprocess.run([*horizon, "--signal=STOP"], check=True, capture_output=True)
    try:
        operation = send(slug, action, fields, **options)
        (capture / f"watch-{operation}").touch()
        until(capture / f"subscribed-private-operation.{operation}")
        with (capture / "operations").open("a") as ids:
            print(operation, file=ids)
        return operation
    finally:
        subprocess.run([*horizon, "--signal=CONT"], check=True, capture_output=True)


def wait(operation):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        status, payload = http(f"/api/v1/operations/{operation}")
        assert status == 200, status
        record = payload["data"]
        if record["status"] in {"succeeded", "failed", "cancelled", "interrupted"}:
            assert record["status"] == "succeeded", (operation, record["status"], record.get("error_code"))
            return record["result"]
        time.sleep(.25)
    raise RuntimeError(f"Operation {operation} did not settle")


def exercise(leg, capture):
    name = name_file.read_text()
    results = {}
    for peer, _, error in denied:
        send(f"{name}-pgsql-{leg}", "query", {"sql": "SELECT 1"}, expected=403, error=error, peer=peer)
    for driver in ("pgsql", "mysql"):
        slug = f"{name}-{driver}-{leg}"
        compressed = driver == os.environ.get("ORBIT_PROOF_GZIP_DRIVER", "mysql")
        file = f"/home/orbit/{name}/large.sql" + (".gz" if compressed else "")
        import_key = str(uuid4())
        imported = start(capture, slug, "import", {"file": file}, key=import_key, mcp=driver == "mysql")
        assert send(slug, "import", {"file": file}, key=import_key) == imported
        send(slug, "import", {"file": file + ".different"}, key=import_key, expected=409,
             error="operation.idempotency_conflict")
        result = wait(imported)
        assert result["tables"] == 1 and result["exit_code"] == 0
        if not compressed:
            assert result["bytes_read"] > 2 * 1024 * 1024
        send(slug, "query", {"sql": "INSERT INTO sample VALUES (2)"}, expected=422, error="database.write_required")
        send(slug, "query", {"sql": "SELECT 1; SELECT 2"}, expected=422, error="database.sql_multiple_statements")
        send(slug, "import", {"file": "relative.sql.gz"}, expected=422, error="database.import_path_invalid")
        write_key, read_key = str(uuid4()), str(uuid4())
        write_fields = {"sql": "INSERT INTO sample VALUES (2)", "write": True}
        read_fields = {"sql": "SELECT id FROM sample ORDER BY id"}
        written = start(capture, slug, "query", write_fields, key=write_key)
        assert send(slug, "query", write_fields, key=write_key, mcp=True) == written
        changed = wait(written)
        read = start(capture, slug, "query", read_fields, mcp=True, key=read_key)
        assert send(slug, "query", read_fields, key=read_key) == read
        results[driver] = [result, changed, wait(read)]
        for operation in (imported, written, read):
            owner, = db.execute("select json_extract(state,'$.swamp_start.owner') from operations where id=?",
                                (operation,)).fetchone()
            assert owner == ("swamp" if leg == "rust" else None), (operation, owner, leg)
        print(json.dumps({"runtime": leg, "driver": driver, "gzip": compressed, "import": imported,
                          "write": written, "read": read}), flush=True)
    if leg == "php":
        (state / "stock-results").write_text(json.dumps(results))
    else:
        assert results == json.loads((state / "stock-results").read_text()), "terminal projections differ"


if phase == "setup":
    setup()
elif phase == "cleanup":
    clean()
elif phase in {"php", "rust"}:
    exercise(phase, state / phase)
else:
    slug = name_file.read_text() + "-pgsql-rust"
    fields = {"sql": "SELECT id FROM sample ORDER BY id"}
    if phase == "outage":
        send(slug, "query", fields, expected=503, error="database.gateway_unavailable")
        send(slug, "import", {"file": f"/home/orbit/{name_file.read_text()}/large.sql.gz"},
             expected=503, error="database_import.gateway_unavailable")
    elif phase == "switchback":
        assert wait(send(slug, "query", fields))
        print("database-query-import=matched outage=503 switchback=php")
    else:
        raise ValueError(phase)

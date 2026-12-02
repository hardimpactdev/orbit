"""Drive stock Gateway APIs. Emit only explicitly selected proof observations."""
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import socket
import sqlite3
import ssl
import subprocess
import sys
import time
import urllib.error
import urllib.request
import uuid

case, name, port, phase = sys.argv[1:]
if case not in {"create", "destroy", "import"} or not re.fullmatch(r"mdb-[a-f0-9]{12}", name):
    sys.exit("invalid fixture")
if not 20000 <= int(port) <= 59999:
    sys.exit("invalid fixture port")

home = Path.home()
directory = Path(__file__).resolve().parents[1]
server = f"{name}-pg"
slug = f"{name}-target"
sibling = f"{name}-sibling"
target_db = slug.replace("-", "_")
sibling_db = sibling.replace("-", "_")
dump = f"/home/orbit/{name}.sql"
volume = f"orbit-{server}-data"
servers = "database-servers"
connections = "database-connections"
api = urllib.request.build_opener(
    urllib.request.ProxyHandler({}),
    urllib.request.HTTPSHandler(context=ssl.create_default_context(cafile=str(home / ".orbit/ca/root.pem"))),
)
ssh = [
    "ssh", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes", "-oConnectTimeout=5",
    f"-oUserKnownHostsFile={home}/.orbit/ssh/known_hosts",
    "-i", str(home / ".orbit/ssh/id_ed25519"), "orbit@10.45.0.2",
]
terminal = {"succeeded", "failed", "cancelled", "interrupted"}


def emit(**values):
    line = json.dumps(values)
    with (directory / f"{phase}.jsonl").open("a") as stream:
        stream.write(line + "\n")
    print(line, flush=True)


def require(condition, label):
    if not condition:
        raise RuntimeError(label)


def request(method, path, body=None, *, key=None, endpoint=None):
    data = None if body is None else json.dumps(body).encode()
    headers = {"Accept": "application/json", "Content-Type": "application/json"}
    if key is not None:
        headers["Idempotency-Key"] = key
    req = urllib.request.Request(
        f"{endpoint or 'https://10.45.0.1'}/api/v1/{path}", data=data, method=method,
        headers=headers,
    )
    try:
        with api.open(req, timeout=15) as result:
            return result.status, json.load(result)["data"]
    except urllib.error.HTTPError as error:
        return error.code, None


def operation(method, path, kind, body=None, expected="succeeded", code=None, *, key=None, endpoint=None):
    start = time.monotonic()
    status, accepted = request(method, path, body, key=key, endpoint=endpoint)
    if status != 202 or accepted["kind"] != kind:
        emit(kind=kind, http=status)
        raise RuntimeError("operation admission")
    operation_id = accepted["id"]
    emit(kind=kind, http=status, id=operation_id)
    marker = directory / "operations"
    with marker.open("a") as stream:
        stream.write(f"{operation_id}\n")
    record = wait(operation_id, limit=360 if kind == "database_server.create" else 180)
    result = record.get("result") or {}
    if endpoint:
        with sqlite3.connect(f"file:{home}/.orbit/gateway.sqlite?mode=ro", uri=True) as db:
            owner, = db.execute("select json_extract(state, '$.engine.owner') from operations where id=?", (operation_id,)).fetchone()
        require(owner != "rust", "PHP-owned operation")
        emit(owner="php", kind=kind, id=operation_id)
    emit(kind=kind, id=operation_id, status=record["status"],
         error_code=result.get("error_code") or record.get("error_code"),
         elapsed_ms=round((time.monotonic() - start) * 1000))
    require(record["status"] == expected, "operation terminal status")
    if code:
        require(code in (result.get("error_code"), record.get("error_code")), "operation error code")
    return result


def wait(operation_id, *, limit=180):
    deadline = time.monotonic() + limit
    while time.monotonic() < deadline:
        status, record = request("GET", f"operations/{operation_id}")
        require(status == 200, "operation polling")
        if record["status"] in terminal:
            return record
        time.sleep(2)
    raise RuntimeError("operation polling deadline")


def remote(command, *, data=None, limit=30):
    result = subprocess.run(ssh + [command], input=data, capture_output=True, timeout=limit)
    require(result.returncode == 0, "Node fixture command")
    return result.stdout


def container():
    status, record = request("GET", f"{servers}/{server}")
    require(status == 200 and isinstance(record["process_id"], int), "server process")
    return f'orbit-process-{record["process_id"]}-{server}'


def sql(query, database="postgres"):
    prefix = f"sudo -n docker exec -i -u postgres {container()}"
    return remote(f"{prefix} psql -XAt -v ON_ERROR_STOP=1 -d {database}",
                  data=query.encode()).decode().strip()


def create(connection, *, key=None, endpoint=None):
    result = operation("POST", connections, "database.create", {"slug": connection, "server": server}, key=key, endpoint=endpoint)
    require(result.get("backend") == "active", "created backend active")


def setup():
    require(request("GET", f"{servers}/{server}")[0] == 404, "fresh server slug")
    require(all(request("GET", f"{connections}/{item}")[0] == 404 for item in (slug, sibling)),
            "fresh connection slugs")
    require(not remote(f"sudo -n docker volume ls -q --filter name=^{volume}$").strip(),
            "fresh server volume")
    if case == "import":
        remote(f"test ! -e {dump} && test ! -L {dump}")
    # Claim the unique names before the first admission; cleanup can then handle partial setup.
    (directory / "claimed").touch(exist_ok=False)
    operation("POST", servers, "database_server.create",
              {"slug": server, "node_id": 3, "driver": "pgsql", "port": int(port)})
    create(sibling)
    sql("CREATE TABLE public.sentinel (id integer); INSERT INTO public.sentinel VALUES (19);", sibling_db)
    if case != "create":
        create(slug)
    emit(setup="ready")


def owner_login():
    # The stock tables operation opens an authenticated session as the database owner.
    operation("GET", f"{connections}/{slug}/tables", "database.read")


class CandidateConnection(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(str(directory / "rust.sock"))


def candidate_request(method, path, body, *, peer="10.45.0.1", key=None, fingerprint=None):
    request_id = str(uuid.uuid4())
    headers = {
        "Content-Type": "application/json",
        "X-Orbit-Ingress-Peer": peer,
        "X-Orbit-Request-Id": request_id,
    }
    if key is not None:
        headers.update({"Idempotency-Key": key, "X-Orbit-Ingress-Fingerprint": fingerprint})
    client = CandidateConnection("127.0.0.1", timeout=10)
    try:
        client.request(method, f"/api/v1/{path}", json.dumps(body) if body is not None else None, headers)
        response = client.getresponse()
        payload = json.loads(response.read())
        require(response.getheader("x-orbit-request-id") == request_id, "candidate response correlation")
        return response.status, payload
    finally:
        client.close()


def sqlite_state():
    # Read only non-secret identity and lifecycle columns belonging to this fixture.
    with sqlite3.connect(f"file:{home}/.orbit/gateway.sqlite?mode=ro", uri=True) as db:
        records = db.execute(
            """select id, slug, database, username, updated_at from database_connections
               where slug in (?, ?) order by id""", (slug, sibling)).fetchall()
        operations = db.execute(
            """select o.id from operations o
               where o.idempotency_key = ? or
                 (o.kind in ('database.create', 'database.destroy') and o.target_type='database_server'
                     and o.target_id in (select id from database_servers where slug=?)) or
                 (o.kind='database.import' and o.target_type='database_connection'
                     and o.target_id in (select id from database_connections where slug=?))
               order by o.id""", (name, server, slug)).fetchall()
        return records, operations


def postgres_state():
    catalog = sql(f"""SELECT oid, datdba, datallowconn FROM pg_database WHERE datname='{target_db}';
        SELECT oid, rolcanlogin FROM pg_roles WHERE rolname='{target_db}';""")
    tables = None if case == "create" else sql(
        "SELECT count(*) FROM pg_tables WHERE schemaname='public';", target_db)
    return catalog, tables, sql("SELECT id FROM public.sentinel;", sibling_db)


def prepare_dump():
    sql("CREATE TABLE public.sample (id integer); INSERT INTO public.sample VALUES (7), (11);", sibling_db)
    content = remote(f"sudo -n docker exec -u postgres {container()} pg_dump --no-owner --no-acl --table=public.sample {sibling_db}")
    remote(f"umask 077; set -C; cat > {dump}", data=content)
    return content


def candidate_target():
    return {
        "create": ("POST", connections, {"slug": slug, "server": server}, "database.slug_conflict"),
        "destroy": ("DELETE", f"{connections}/{slug}", None, "http.404"),
        "import": ("POST", f"{connections}/{slug}/import", {"file": dump}, "database.import_path_invalid"),
    }[case]


def candidate():
    method, path, payload, bad_code = candidate_target()
    if case == "import":
        prepare_dump()
    before = sqlite_state()
    catalog_before = postgres_state()
    dump_before = remote(f"sha256sum {dump}") if case == "import" else None
    status, response = candidate_request(method, path, payload, peer="192.0.2.1")
    require((status, response["error"]["code"]) == (403, "peer.identity_unknown"), "candidate denied unknown peer")
    bad_path = f"{connections}/{name}-missing" if case == "destroy" else path
    invalid_body = {"slug": sibling, "server": server} if case == "create" else payload
    if case == "import":
        invalid_body = {"file": "../dump.sql"}
    status, response = candidate_request(method, bad_path, invalid_body)
    expected_status = {"create": 409, "destroy": 404, "import": 422}[case]
    require((status, response["error"]["code"]) == (expected_status, bad_code), "candidate validates before executor gate")

    # The same refused key must never acquire an Operation row.
    for _ in range(2):
        status, response = candidate_request(method, path, payload, key=name, fingerprint="a" * 64)
        if status != 409 or response.get("error", {}).get("code") != "database.executor_unavailable":
            emit(candidate_http=status, candidate_code=response.get("error", {}).get("code"))
            raise RuntimeError("candidate executor gate")
    require(sqlite_state() == before, "candidate SQLite state unchanged")
    require(postgres_state() == catalog_before, "candidate PostgreSQL state unchanged")
    if case == "import":
        require(remote(f"sha256sum {dump}") == dump_before, "candidate dump unchanged")
    emit(executor_refused=True, validation=True, peer_denied=True, refused_key_repeat=True,
         sqlite_unchanged=True, postgres_unchanged=True, php_vs_rust_parity=False)


def prove_replay(key):
    with sqlite3.connect(f"file:{home}/.orbit/gateway.sqlite?mode=ro", uri=True) as db:
        row = db.execute(
            "select id, idempotency_fingerprint from operations where kind=? and idempotency_key=?",
            (f"database.{case}", key),
        ).fetchone()
    require(row is not None and row[1] is not None, "PHP operation fingerprint stored")
    operation_id, fingerprint = row
    method, path, body, _ = candidate_target()
    status, response = candidate_request(method, path, body, key=key, fingerprint=fingerprint)
    require(status == 202 and response["data"]["id"] == operation_id
            and response["data"]["status"] == "succeeded", "candidate replays stock intent")
    different = ("0" if fingerprint[0] != "0" else "1") + fingerprint[1:]
    status, response = candidate_request(method, path, body, key=key, fingerprint=different)
    require((status, response["error"]["code"]) == (409, "operation.idempotency_conflict"),
            "candidate refuses changed stock identity")
    emit(stock_intent_replayed=True, idempotency_conflict=True)


def exercise():
    endpoint = os.environ.get("MDB_PUBLIC_ENDPOINT")
    key = f"{name}-stock" if (directory / "rust.sock").is_socket() else None
    if case == "create":
        create(slug, key=key, endpoint=endpoint)
        require(sql(f"""SELECT pg_get_userbyid(datdba) = '{target_db}'
          AND NOT EXISTS (SELECT FROM aclexplode(datacl) WHERE grantee = 0)
          FROM pg_database WHERE datname = '{target_db}';""") == "t", "database owner and PUBLIC ACL")
        require(sql(f"""SELECT has_schema_privilege('{target_db}', 'public', 'USAGE')
          AND has_schema_privilege('{target_db}', 'public', 'CREATE')
          AND NOT EXISTS (SELECT FROM aclexplode(nspacl) WHERE grantee = 0 AND privilege_type = 'CREATE')
          FROM pg_namespace WHERE nspname = 'public';""", target_db) == "t", "public schema ACL")
        require(sql(f"""SELECT rolcanlogin AND NOT (rolsuper OR rolcreatedb OR rolcreaterole OR rolreplication)
          FROM pg_roles WHERE rolname = '{target_db}';""") == "t", "unprivileged owner role")
        owner_login()
        emit(backend="active", owner_login=True, owner_and_acls=True)
    elif case == "destroy":
        command = f"sudo -n docker exec -i -u postgres {container()} psql -XAt -d {target_db}"
        with subprocess.Popen(ssh + [command], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL) as session:
            try:
                session.stdin.write(b"SELECT pg_sleep(210);\n")
                session.stdin.flush()
                for _ in range(10):
                    count = sql(f"SELECT count(*) FROM pg_stat_activity WHERE datname = '{target_db}';")
                    if count == "1":
                        break
                    time.sleep(1)
                require(count == "1", "blocking session exists")
                operation("DELETE", f"{connections}/{slug}", "database.destroy",
                          expected="failed", code="database.in_use")
                require(request("GET", f"{connections}/{slug}")[0] == 200, "blocked record retained")
                require(sql(f"SELECT datallowconn FROM pg_database WHERE datname = '{target_db}';") == "t",
                        "connections restored")
                emit(blocker="database.in_use", retained_record=True, connections_restored=True)
            finally:
                sql(f"SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{target_db}';")
                session.stdin.close()
                session.wait(timeout=10)
        result = operation("DELETE", f"{connections}/{slug}", "database.destroy", key=key)
        require(result.get("backend") == "absent", "destroy backend absent")
        require(request("GET", f"{connections}/{slug}")[0] == 404, "record deleted")
        require(sql(f"""SELECT NOT EXISTS (SELECT FROM pg_database WHERE datname = '{target_db}')
            AND NOT EXISTS (SELECT FROM pg_roles WHERE rolname = '{target_db}');""") == "t", "database and role absent")
        emit(backend="absent", database_and_role_absent=True)
    else:
        if key is not None:
            content = remote(f"cat {dump}")
        else:
            content = prepare_dump()
        result = operation("POST", f"{connections}/{slug}/import", "database.import", {"file": dump}, key=key, endpoint=endpoint)
        require(result.get("tables") == 1 and result.get("bytes_read") == len(content)
                and result.get("exit_code") == 0 and "database_state" not in result, "import result")
        require(sql("SELECT id FROM public.sample ORDER BY id;", target_db) == "7\n11", "restored rows")
        checksum = remote(f"sha256sum {dump}").decode().split()[0]
        require(checksum == hashlib.sha256(content).hexdigest(), "dump unchanged")
        emit(tables=1, bytes_read=len(content), exit_code=0, rows=2, dump_unchanged=True)
    require(sql("SELECT id FROM public.sentinel;", sibling_db) == "19", "sibling unchanged")
    emit(sibling_unchanged=True)
    if key is not None:
        prove_replay(key)


def cleanup():
    if not (directory / "claimed").exists():
        emit(left=0, claimed=False)
        return
    marker = directory / "operations"
    if marker.exists():
        for operation_id in marker.read_text().splitlines():
            wait(int(operation_id))
    for item in (slug, sibling):
        status, _ = request("GET", f"{connections}/{item}")
        if status == 200:
            operation("DELETE", f"{connections}/{item}", "database.destroy")
        require(request("GET", f"{connections}/{item}")[0] == 404, "cleanup connection absent")
    status, record = request("GET", f"{servers}/{server}")
    if status == 200:
        process_id = record["process_id"]
        operation("DELETE", f"{servers}/{server}", "database_server.destroy")
        if process_id is not None:
            output = remote(f"sudo -n docker ps -aq --filter name=^/orbit-process-{process_id}-{server}$")
            require(not output.strip(), "cleanup container absent")
    require(request("GET", f"{servers}/{server}")[0] == 404, "cleanup server absent")
    if remote(f"sudo -n docker volume ls -q --filter name=^{volume}$").strip():
        remote(f"sudo -n docker volume rm {volume}")
    require(not remote(f"sudo -n docker volume ls -q --filter name=^{volume}$").strip(),
            "cleanup volume absent")
    if case == "import":
        remote(f"rm -f -- {dump}; test ! -e {dump} && test ! -L {dump}")
    marker.unlink(missing_ok=True)
    (directory / "claimed").unlink()
    emit(left=0, claimed=True)


if __name__ == "__main__":
    try:
        {"setup": setup, "candidate": candidate, "exercise": exercise, "cleanup": cleanup}[phase]()
    except RuntimeError as error:
        emit(failed_check=str(error))
        sys.exit(1)
    except Exception as error:
        emit(failed_check=type(error).__name__)
        sys.exit(1)

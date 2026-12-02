"""Private nested fleet adapter. Only emit selected, non-secret observations."""
import json
import os
import re
import secrets
import shlex
import sqlite3
import ssl
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

case, name, phase = sys.argv[1:]
if not re.fullmatch(r"mddb-[a-f0-9]{16}", name):
    raise SystemExit("invalid fixture name")
home = Path.home()
gateway = "https://10.45.0.1/api/v1/"
tls = ssl.create_default_context(cafile=str(home / ".orbit/ca/root.pem"))
volume = f"orbit-{name}-data"
db = sqlite3.connect(home / ".orbit/gateway.sqlite", timeout=10)
server = f"database-servers/{name}"
connection = f"database-connections/{name}"
username = "reader_" + name[5:]
terminal = {"succeeded", "failed", "cancelled", "interrupted"}
paired = os.environ.get("MDB_PUBLIC_PAIR") == "1"
claim = Path(__file__).parent / f"{name}.claimed"
marker = Path(__file__).parent / f"{name}.operations"


def api(method, route, payload=None, *, endpoint=None):
    req = urllib.request.Request((endpoint + "/api/v1/" if endpoint else gateway) + route, method=method,
        headers={"Accept": "application/json", "Content-Type": "application/json"},
        data=None if payload is None else json.dumps(payload).encode())
    try:
        with urllib.request.urlopen(req, context=tls, timeout=15) as result:
            return result.status, json.load(result).get("data")
    except urllib.error.HTTPError as error:
        return error.code, None


def operation(method, route, payload=None, *, endpoint=None):
    started = time.monotonic()
    code, received = api(method, route, payload, endpoint=endpoint)
    if code != 202:
        print(json.dumps({"admission_http": code}))
        raise RuntimeError("admission")
    op = received["id"]
    if paired and phase == "exercise":
        with marker.open("a") as stream:
            stream.write(f"{op}\n")
    for _ in range(150):
        code, result = api("GET", f"operations/{op}")
        if code == 200 and result["status"] in terminal:
            fact = {"operation_id": op, "kind": result["kind"], "status": result["status"],
                    "admission_http": 202, "elapsed_ms": round((time.monotonic() - started) * 1000),
                    "result": {key: value for key, value in (result.get("result") or {}).items()
                               if key in {"backend", "default_open", "error_code"}}}
            if endpoint:
                owner, = db.execute("select json_extract(state, '$.engine.owner') from operations where id=?", (op,)).fetchone()
                assert owner != "rust"
                fact["owner"] = "php"
            print(json.dumps(fact, sort_keys=True))
            if result["status"] != "succeeded":
                raise RuntimeError("terminal failure")
            return fact
        time.sleep(2)
    raise RuntimeError("operation timeout")


def docker(*args, stdin=None):
    ssh = home / ".orbit/ssh"
    return subprocess.run(
        ["ssh", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes", "-oConnectTimeout=5",
         f"-oUserKnownHostsFile={ssh / 'known_hosts'}", "-i", str(ssh / "id_ed25519"),
         "orbit@10.45.0.2", shlex.join(("sudo", "-n", "docker", *args))],
        input=stdin, text=True, capture_output=True, timeout=25)


def current():
    code, data = api("GET", server)
    if code not in (200, 404):
        raise RuntimeError("server lookup")
    return data


def container(data):
    return f"orbit-process-{data['process_id']}-{name}"


def valkey(target, commands):
    return docker("exec", "-i", target, "valkey-cli", "--raw", stdin=commands).stdout.splitlines()


def published_valkey(port, commands):
    result = subprocess.run(
        ["valkey-cli", "--raw", "-h", "10.45.0.2", "-p", str(port)],
        input=commands, capture_output=True, text=True, timeout=15, check=True,
    )
    return result.stdout.splitlines()


def root_password():
    code = r'require "vendor/autoload.php"; $app = require "bootstrap/app.php"; $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap(); echo App\Models\DatabaseServer::where("slug", $argv[1])->firstOrFail()->root_password;'
    result = subprocess.run(["php", "-r", code, name], cwd=home / "orbit/apps/gateway",
                            capture_output=True, text=True, timeout=15, check=True)
    return result.stdout.strip()


def provision(*, endpoint=None):
    assert not current() and docker("volume", "ls", "-q", "--filter", f"name=^{volume}$").stdout == ""
    nodes = api("GET", "nodes")[1]
    node = next(row["id"] for row in nodes if row["name"] == "app-dev")
    reserved_port = os.environ.get("MDB_PUBLIC_PORT")
    port = int(reserved_port) if reserved_port else 35000 + secrets.randbelow(24000)
    driver = "pgsql" if case == "user-create" else "redis"
    if paired:
        assert api("GET", connection)[0] == 404
        claim.touch(exist_ok=False)
    fact = operation("POST", "database-servers",
                     {"slug": name, "node_id": node, "driver": driver, "port": port}, endpoint=endpoint)
    assert fact["kind"] == "database_server.create" and fact["result"] == {"backend": "active"}
    data = current()
    assert data["status"] == "active" and data["port"] == port and data["driver"] == driver
    return data


def sql(target, database, statement, *, user="postgres", password=None):
    args = ["exec", "-i", "--user", "postgres", target, "psql", "-XAtq", "-v", "ON_ERROR_STOP=1"]
    if password is not None:
        # A shell reads the fixture password from stdin, leaving the remaining stdin for psql.
        args = ["exec", "-i", target, "sh", "-ec",
                'IFS= read -r PGPASSWORD; export PGPASSWORD; exec psql -XAtq -v ON_ERROR_STOP=1 -h 127.0.0.1 -U "$1" -d "$2"',
                "proof", user, database]
        statement = password + "\n" + statement
    else:
        args += ["-U", user, "-d", database]
    return docker(*args, stdin=statement + "\n")


def exercise():
    endpoint = os.environ.get("MDB_PUBLIC_ENDPOINT")
    data = provision(endpoint=endpoint if case == "server-create" else None)
    target = container(data)
    if case == "server-create":
        inspect = docker("inspect", "--format", "{{.State.Health.Status}}|{{range .Mounts}}{{.Name}}:{{.Destination}}{{end}}",
                         target)
        assert inspect.returncode == 0 and inspect.stdout.strip() == f"healthy|{volume}:/data"
        bindings = docker("port", target, "6379/tcp")
        assert bindings.returncode == 0
        addresses = {entry.rsplit(":", 1)[0] for entry in bindings.stdout.splitlines()}
        assert "10.45.0.2" in addresses and addresses <= {"10.45.0.2", "10.253.1.1"}
        acl = docker("exec", target, "stat", "-c", "%u:%g:%a", "/data/users.acl")
        assert acl.returncode == 0 and re.fullmatch(r"[0-9]+:[0-9]+:600", acl.stdout.strip())
        # Docker starts from root:root; the image entrypoint can transfer file ownership to Valkey.
        valkey_uid = docker("exec", target, "id", "-u", "valkey")
        assert valkey_uid.returncode == 0
        uid, gid, _ = acl.stdout.strip().split(":")
        assert uid in {"0", valkey_uid.stdout.strip()} and gid == "0"
        print(json.dumps({"acl_after_start": acl.stdout.strip(), "docker_health": "healthy",
                          "private_bindings": sorted(addresses), "named_data_volume": True}))
        assert published_valkey(data["port"], "PING\n")[0].startswith("NOAUTH")
        assert published_valkey(data["port"], f"AUTH default {root_password()}\nPING\n") == ["OK", "PONG"]
        print(json.dumps({"published_noauth": True, "published_authenticated_ping": True}))
    if case == "server-destroy":
        fact = operation("DELETE", server)
        assert fact["kind"] == "database_server.destroy" and fact["result"] == {"backend": "absent"}
        assert current() is None
        assert docker("inspect", target).returncode == 1
        assert docker("volume", "inspect", volume).returncode == 0
        assert db.execute("select count(*) from processes where id = ?", (data["process_id"],)).fetchone() == (0,)
    if case == "server-close":
        password = root_password()
        assert valkey(target, f"AUTH default {password}\nACL SETUSER default nopass\nACL SAVE\n") == ["OK", "OK", "OK"]
        with db:
            changed = db.execute("update database_servers set default_open = 1 where id = ? and slug = ?",
                                 (data["id"], name)).rowcount
        assert changed == 1 and current()["default_open"] is True and valkey(target, "PING\n") == ["PONG"]
        fact = operation("PATCH", server, {"require_password": True}, endpoint=endpoint)
        assert fact["kind"] == "database_server.close" and fact["result"] == {"default_open": False}
        assert current()["default_open"] is False
        assert published_valkey(data["port"], "PING\n")[0].startswith("NOAUTH")
        assert published_valkey(data["port"], f"AUTH default {password}\nPING\n") == ["OK", "PONG"]
        assert docker("restart", target).returncode == 0
        for _ in range(20):
            try:
                if published_valkey(data["port"], "PING\n")[0].startswith("NOAUTH"):
                    break
            except (subprocess.CalledProcessError, IndexError):
                pass
            time.sleep(1)
        else:
            raise RuntimeError("closure did not persist")
        print(json.dumps({"published_noauth": True, "published_authenticated_ping": True, "closure_persisted": True}))
    if case == "user-create":
        operation("POST", "database-connections", {"slug": name, "server": name})
        code, conn = api("GET", connection)
        assert code == 200
        database, owner = conn["database"], conn["username"]
        assert all(re.fullmatch(r"[a-z0-9_]+", item) for item in (database, owner))
        assert sql(target, database, f'SET ROLE "{owner}"; CREATE TABLE existing (id int); INSERT INTO existing VALUES (7);').returncode == 0
        password = secrets.token_hex(24)
        fact = operation("POST", connection + "/users", {"username": username, "password": password, "read_only": True}, endpoint=endpoint)
        assert fact["kind"] == "database_user.create" and fact["result"] == {"backend": "active"}
        code, users = api("GET", connection + "/users")
        assert code == 200 and any(entry["username"] == username for entry in users)
        assert sql(target, database, "SELECT id FROM existing;", user=username, password=password).stdout.strip() == "7"
        rejected = sql(target, database, "INSERT INTO existing VALUES (8);", user=username, password=password)
        assert rejected.returncode != 0 and "permission denied" in rejected.stderr
        assert sql(target, database, f'SET ROLE "{owner}"; CREATE TABLE future (id int); INSERT INTO future VALUES (9);').returncode == 0
        assert sql(target, database, "SELECT id FROM future;", user=username, password=password).stdout.strip() == "9"
        print(json.dumps({"reader_login": True, "existing_table_read": True, "future_table_read": True, "write_denied": True}))
    print(json.dumps({"case": case, "effect_verified": True}))


def cleanup():
    if paired and not claim.exists():
        print(json.dumps({"case": case, "leftovers": 0, "claimed": False}))
        return
    # If an earlier request timed out, settle its own operations before deleting fixture resources.
    tracked = tuple(map(int, marker.read_text().splitlines())) if marker.exists() else ()
    for _ in range(155):
        pending = sum(
            db.execute("select status from operations where id=?", (op,)).fetchone()[0] not in terminal
            for op in tracked
        )
        pending += db.execute(
            "select count(*) from operations where target_type = 'database_server' and target_id in "
            "(select id from database_servers where slug = ?) and status not in ('succeeded','failed','cancelled','interrupted')",
            (name,)).fetchone()[0]
        if not pending:
            break
        time.sleep(2)
    else:
        raise RuntimeError("fixture still has an operation in flight")
    code, _ = api("GET", connection)
    if code == 200:
        operation("DELETE", connection)
    else:
        assert code == 404
    if current() is not None:
        operation("DELETE", server)
    volumes = docker("volume", "ls", "-q", "--filter", f"name=^{volume}$")
    assert volumes.returncode == 0
    if volumes.stdout.strip():
        assert volumes.stdout.strip() == volume
        assert docker("volume", "rm", volume).returncode == 0
    assert api("GET", connection)[0] == 404 and current() is None
    containers = docker("ps", "-aq", "--filter", f"name=^/orbit-process-[0-9]+-{name}$")
    volumes = docker("volume", "ls", "-q", "--filter", f"name=^{volume}$")
    assert containers.returncode == volumes.returncode == 0 and not containers.stdout and not volumes.stdout
    assert db.execute("select count(*) from processes where name = ?", (name,)).fetchone() == (0,)
    if paired:
        marker.unlink(missing_ok=True)
        claim.unlink()
    print(json.dumps({"case": case, "leftovers": 0}))


if __name__ == "__main__":
    try:
        if phase == "exercise":
            exercise()
        elif phase == "cleanup":
            cleanup()
        else:
            raise RuntimeError("unknown phase")
    except Exception as error:
        print(json.dumps({"case": case, "phase": phase, "failure": type(error).__name__,
                          "line": __import__("traceback").extract_tb(error.__traceback__)[-1].lineno}))
        sys.exit(1)

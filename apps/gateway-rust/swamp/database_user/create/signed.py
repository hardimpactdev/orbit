"""Paired signed PostgreSQL reader proof. Emit only sanitized outcomes."""
import importlib.util
import json
from pathlib import Path
import re
import secrets
import shlex
import sqlite3
import subprocess
import sys
import time
import traceback

stage_arg, stock, candidate, scenario, phase = sys.argv[1:]
stage = Path(stage_arg)
assert stage.parent == Path.home() and re.fullmatch(r"mdbd-[a-f0-9]{16}", stage.name)
assert scenario in ("user", "user-pass-through")
pass_through = scenario == "user-pass-through"

node = (stage / "node").read_text().strip()
db_path = f"file:{Path.home()}/.orbit/gateway.sqlite?mode=ro"
reader = "reader_" + stage.name[5:]
actions = [
    "docker.container.read",
    "postgres.role.read",
    "postgres.schema_acl.read",
    "postgres.role.create",
    "postgres.role.credential.ensure",
    *["postgres.acl.ensure"] * 6,
    "postgres.schema_acl.read",
    "postgres.login.read",
]


def emit(filename, result):
    data = json.dumps(result, sort_keys=True)
    (stage / filename).write_text(data + "\n")
    print(data, flush=True)


def fixture(runtime, action):
    suffix = "01" if runtime == "php" else "02"
    name = f"mdb-{stage.name[5:15]}{suffix}"
    root = stage / runtime
    module = root / "create" / "stock.py"
    if not module.exists():
        module.parent.mkdir(parents=True)
        module.write_bytes((stage / "stock.py").read_bytes())
        (root / "port").write_text(str(35000 + secrets.randbelow(20000)))
    sys.argv = [str(module), "destroy", name, (root / "port").read_text(), action]
    spec = importlib.util.spec_from_file_location("stock_fixture", module)
    loaded = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(loaded)
    return loaded


def reader_sql(f, password, database, query, expected=None):
    command = (
        f"sudo -n docker exec -i {f.container()} sh -ec "
        + shlex.quote('IFS= read -r PGPASSWORD; export PGPASSWORD; exec psql -w -XAt -v ON_ERROR_STOP=1 -h 127.0.0.1 "$@"')
        + f" sh -U {reader} -d {database} -c " + shlex.quote(query)
    )
    result = subprocess.run(f.ssh + [command], input=(password + "\n").encode(),
                            capture_output=True, timeout=45, check=False)
    if expected is None:
        assert result.returncode != 0 and b"permission denied" in result.stderr, "expected refusal"
    else:
        assert result.returncode == 0 and result.stdout.decode().strip() == expected, "reader query"


def exercise(runtime, endpoint):
    f = fixture(runtime, "setup")
    f.setup()
    f.sql(f"""SET ROLE "{f.target_db}";
       CREATE TABLE public.reader_rows (id integer);
       INSERT INTO public.reader_rows VALUES (7), (11);
       CREATE SEQUENCE public.reader_sequence;""", f.target_db)
    password = secrets.token_urlsafe(27) + " '[]"
    if runtime == "rust":
        f.sql("ALTER SYSTEM SET log_statement = 'all';")
        f.sql("SELECT pg_reload_conf();")
    key = f"{f.name}-reader"
    route = f"{f.connections}/{f.slug}/users"
    start = time.monotonic()
    status, admitted = f.request("POST", route,
                                 {"username": reader, "password": password, "read_only": True},
                                 key=key, endpoint=endpoint)
    assert status == 202, f"reader admission HTTP {status}"
    identifier = admitted["id"]
    with (f.directory / "operations").open("a") as out:
        print(identifier, file=out)
    if runtime == "rust" and pass_through:
        assert isinstance(identifier, int)
        subprocess.run(["php", str(stage / "dispatch-native.php"), str(identifier), key],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True, timeout=15)
    receipt = f.wait(identifier, limit=120)
    assert receipt["status"] == "succeeded", (receipt["status"], receipt["error_code"], receipt["failed_step"])
    assert receipt["result"] == {"backend": "active"}
    with sqlite3.connect(db_path, uri=True) as db:
        owner, lock = db.execute(
            "select json_extract(state,'$.engine.owner'),lock_key from operations where id=?", (identifier,)
        ).fetchone()
        assert lock is None
        row = db.execute(
            """select u.username,u.privileges,u.replication,u.created_by
               from database_users u join database_connections c on c.id=u.database_connection_id
               where c.slug=? and u.username=?""", (f.slug, reader),
        ).fetchone()
        assert row and row[:3] == (reader, f'CONNECT, USAGE, SELECT ON "{f.target_db}"', 0) and row[3]
        if runtime == "rust" and pass_through:
            intent, request_id = db.execute("select input,request_id from operations where id=?", (identifier,)).fetchone()
            assert "intent_id" in json.loads(intent) and password not in intent
            rows = db.execute("select status,properties from activity_log where command='database:user:create' and request_id=?",
                              (request_id,)).fetchall()
            assert len(rows) == 1 and rows[0][0] == "succeeded" and password not in rows[0][1]
        elif runtime == "rust":
            assert owner == "rust"
            steps = db.execute(
                """select action,status,first_order_expires_ms,output from operation_engine_steps
                   where operation_id=? order by id""", (identifier,),
            ).fetchall()
            assert [step[0] for step in steps] == actions
            assert all(step[1] == "done" and step[2] is not None for step in steps)
            assert json.loads(steps[-1][3])["authenticated"] is True
            assert all(password not in (step[3] or "") and "SCRAM-SHA-256$" not in (step[3] or "") for step in steps)
            verifier = f.sql(f"SELECT rolpassword FROM pg_authid WHERE rolname='{reader}';")
            log = f.remote(f"sudo -n docker logs {f.container()} 2>&1")
            assert verifier.startswith("SCRAM-SHA-256$") and verifier.encode() not in log and password.encode() not in log
        else:
            assert owner != "rust"
    reader_sql(f, password, f.target_db, "SELECT id FROM public.reader_rows ORDER BY id", "7\n11")
    reader_sql(f, password, f.target_db, "INSERT INTO public.reader_rows VALUES (99)")
    reader_sql(f, password, f.target_db, "SELECT last_value FROM public.reader_sequence", "1")
    reader_sql(f, password, f.target_db, "SELECT nextval('public.reader_sequence')")
    f.sql(f"""SET ROLE "{f.target_db}";
        CREATE TABLE public.reader_later (id integer);
        INSERT INTO public.reader_later VALUES (29);
        CREATE SEQUENCE public.sequence_later;""", f.target_db)
    reader_sql(f, password, f.target_db, "SELECT id FROM public.reader_later", "29")
    reader_sql(f, password, f.target_db, "SELECT last_value FROM public.sequence_later", "1")
    reader_sql(f, password, f.sibling_db, "SELECT 1")
    assert f.sql("SELECT id FROM public.sentinel;", f.sibling_db) == "19"
    emit(f"{runtime}.json", {"operation": identifier, "elapsed_ms": round((time.monotonic() - start) * 1000),
                             "observed": {"http": status, "result": receipt["result"], "reader_projected": True,
                                          "read": True, "insert_refused": True, "sequence_select_only": True,
                                          "default_table_and_sequence_select": True, "sibling_unchanged": True}})


def compare():
    php = json.loads((stage / "php.json").read_text())
    rust = json.loads((stage / "rust.json").read_text())
    assert php["observed"] == rust["observed"]
    result = {"matched": True, "php": php, "rust": rust, "rust_credential_redaction": True}
    if not pass_through:
        result["signed_rust_actions"] = actions
    emit("comparison.json", result)


def cleanup():
    failures = []
    for runtime in ("php", "rust"):
        if (stage / runtime / "claimed").exists():
            try:
                fixture(runtime, "cleanup").cleanup()
            except Exception:
                failures.append(runtime)
    assert not failures, "fixture cleanup failed for " + ", ".join(failures)
    with sqlite3.connect(db_path, uri=True) as db:
        assert db.execute("select count(*) from database_users where username=?", (reader,)).fetchone() == (0,)
    emit("cleanup.json", {"leftovers": 0})


try:
    if phase == "recipient":
        print(json.dumps({node: (stage / "recipient.pub").read_text().strip()}))
    else:
        {"stock": lambda: exercise("php", stock), "candidate": lambda: exercise("rust", candidate),
         "compare": compare, "cleanup": cleanup}[phase]()
except Exception as error:
    frames = traceback.extract_tb(error.__traceback__)
    line = next(frame.lineno for frame in reversed(frames) if frame.filename == __file__)
    emit(f"{phase}-failure.json", {"failure": type(error).__name__, "line": line,
                                   "assertion": str(error) if isinstance(error, AssertionError) else None})
    sys.exit(1)

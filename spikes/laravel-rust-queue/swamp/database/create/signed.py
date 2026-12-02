"""Compare the stock and signed workers against independent PostgreSQL fixtures."""
import importlib.util
import json
from pathlib import Path
import re
import secrets
import sqlite3
import sys
import time
import traceback

stage_arg, stock, candidate, phase = sys.argv[1:]
stage = Path(stage_arg)
assert stage.parent == Path.home() and re.fullmatch(r"database-create\.[a-zA-Z0-9]{8}", stage.name)
db_path = f"file:{Path.home()}/.orbit/gateway.sqlite?mode=ro"
actions = [
    "docker.container.read",
    "postgres.role.read",
    "postgres.database.read",
    "postgres.role.create",
    "postgres.role.credential.ensure",
    "postgres.database.create",
    "postgres.acl.restrict",
    "postgres.acl.restrict",
    "postgres.acl.restrict",
    "postgres.login.read",
]


def emit(filename, result):
    data = json.dumps(result, sort_keys=True)
    (stage / filename).write_text(data + "\n")
    print(data, flush=True)


def fixture(runtime, action):
    nonce = (stage / "gateway" / "nonce").read_text()
    assert re.fullmatch(r"[a-f0-9]{10}", nonce)
    name = f"mdb-{nonce}{'01' if runtime == 'php' else '02'}"
    root = stage / runtime
    module = root / "create" / "stock.py"
    if not module.exists():
        module.parent.mkdir(parents=True)
        module.write_bytes((stage / "stock.py").read_bytes())
        (root / "port").write_text(str(35000 + secrets.randbelow(20000)))
    sys.argv = [str(module), "create", name, (root / "port").read_text(), action]
    spec = importlib.util.spec_from_file_location("stock_fixture", module)
    loaded = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(loaded)
    return loaded


def exercise(runtime, endpoint):
    f = fixture(runtime, "setup")
    f.setup()
    key = f"{f.name}-create"
    payload = {"slug": f.slug, "server": f.server}
    start = time.monotonic()
    status, admitted = f.request("POST", f.connections, payload, key=key, endpoint=endpoint)
    assert status == 202 and admitted["kind"] == "database.create", f"admission HTTP {status}"
    identifier = admitted["id"]
    with (f.directory / "operations").open("a") as out:
        print(identifier, file=out)
    receipt = f.wait(identifier, limit=120)
    assert receipt["status"] == "succeeded", (receipt["status"], receipt["error_code"], receipt["failed_step"])
    assert receipt["result"] == {"backend": "active"}
    status, replay = f.request("POST", f.connections, payload, key=key, endpoint=endpoint)
    assert status == 202 and replay["id"] == identifier, "idempotent replay"
    assert f.request("POST", f.connections, {**payload, "slug": f.name + "-conflict"},
                     key=key, endpoint=endpoint)[0] == 409, "idempotency conflict"
    with sqlite3.connect(db_path, uri=True) as db:
        owner, lock = db.execute(
            "select json_extract(state,'$.engine.owner'),lock_key from operations where id=?", (identifier,)
        ).fetchone()
        assert lock is None and (owner == "rust") == (runtime == "rust"), "worker owner and lock release"
        assert db.execute("select count(*) from operations where idempotency_key=?", (key,)).fetchone() == (1,)
        if runtime == "rust":
            steps = db.execute(
                """select action,status,first_order_expires_ms,output from operation_engine_steps
                   where operation_id=? order by id""", (identifier,),
            ).fetchall()
            assert [step[0] for step in steps] == actions, "signed action sequence"
            assert all(step[1] == "done" and step[2] is not None for step in steps), "signed actions settled"
            assert json.loads(steps[-1][3])["authenticated"] is True, "signed owner login"
            assert all("SCRAM-SHA-256$" not in (step[3] or "") for step in steps)

    assert f.sql(f"""SELECT pg_get_userbyid(datdba) = '{f.target_db}'
      AND NOT EXISTS (SELECT FROM aclexplode(datacl) WHERE grantee = 0)
      FROM pg_database WHERE datname = '{f.target_db}';""") == "t", "database owner and PUBLIC ACL"
    assert f.sql(f"""SELECT has_schema_privilege('{f.target_db}', 'public', 'USAGE')
      AND has_schema_privilege('{f.target_db}', 'public', 'CREATE')
      AND NOT EXISTS (SELECT FROM aclexplode(nspacl) WHERE grantee = 0 AND privilege_type = 'CREATE')
      FROM pg_namespace WHERE nspname = 'public';""", f.target_db) == "t", "public schema ACL"
    assert f.sql(f"""SELECT rolcanlogin AND NOT (rolsuper OR rolcreatedb OR rolcreaterole OR rolreplication)
      AND rolpassword LIKE 'SCRAM-SHA-256$%' FROM pg_authid WHERE rolname = '{f.target_db}';""") == "t", "unprivileged SCRAM login"
    f.owner_login()
    assert f.sql("SELECT id FROM public.sentinel;", f.sibling_db) == "19", "sibling database unchanged"
    emit(f"{runtime}.json", {"operation": identifier, "elapsed_ms": round((time.monotonic() - start) * 1000),
                             "observed": {"http": 202, "result": receipt["result"], "owner_login": True,
                                          "owner_and_acls": True, "idempotent": True, "sibling_unchanged": True}})


def compare():
    php = json.loads((stage / "php.json").read_text())
    rust = json.loads((stage / "rust.json").read_text())
    assert php["observed"] == rust["observed"], "public result and independent PostgreSQL observations"
    emit("comparison.json", {"matched": True, "php": php, "rust": rust, "signed_rust_actions": actions})


def cleanup():
    failures = []
    for runtime in ("php", "rust"):
        if (stage / runtime / "claimed").exists():
            try:
                fixture(runtime, "cleanup").cleanup()
            except Exception:
                failures.append(runtime)
    assert not failures, "fixture cleanup failed for " + ", ".join(failures)
    emit("cleanup.json", {"leftovers": 0})


def evidence():
    run = json.load(sys.stdin)
    observations = {}
    for name in ("comparison", "cleanup", "stock-failure", "candidate-failure", "compare-failure", "cleanup-failure"):
        path = stage / f"{name}.json"
        if path.exists():
            observations[name] = json.loads(path.read_text())
    print(json.dumps({
        "case_id": run["workflowName"], "run_id": run["id"], "status": run["status"],
        "duration_ms": run["duration"], "fixture": stage.name,
        "binaries_sha256": dict(zip(("worker", "executor", "nats"),
                                    (stage / "binary-hashes").read_text().splitlines(), strict=True)),
        "jobs": [{"name": job["name"], "status": job["status"], "steps": [
            {"name": step["name"], "status": step["status"]} for step in job["steps"]
        ]} for job in run["jobs"]],
        "observations": observations,
    }, indent=2))


try:
    {"stock": lambda: exercise("php", stock), "candidate": lambda: exercise("rust", candidate),
     "compare": compare, "cleanup": cleanup, "evidence": evidence}[phase]()
except Exception as error:
    line = next(frame.lineno for frame in reversed(traceback.extract_tb(error.__traceback__))
                if frame.filename == __file__)
    known_stock_checks = {
        "fresh server slug", "fresh connection slugs", "fresh server volume", "operation admission",
        "operation polling", "operation polling deadline", "operation terminal status",
        "Node fixture command", "server process", "created backend active",
    }
    check = str(error) if isinstance(error, AssertionError) or str(error) in known_stock_checks else None
    setup_path = stage / ("php" if phase == "stock" else "rust") / "setup.jsonl"
    setup = [json.loads(row) for row in setup_path.read_text().splitlines()] if setup_path.exists() else []
    emit(f"{phase}-failure.json", {"failure": type(error).__name__, "line": line,
                                   "check": check, "setup": setup})
    sys.exit(1)

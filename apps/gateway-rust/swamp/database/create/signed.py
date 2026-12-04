"""Compare the stock and signed workers against independent PostgreSQL fixtures."""
from contextlib import contextmanager, nullcontext
import importlib.util
import json
from pathlib import Path
import re
import secrets
import sqlite3
import subprocess
import sys
from threading import Thread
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


def request_operation(f, method, path, key, endpoint, body=None):
    status, admitted = f.request(method, path, body, key=f"{f.name}-{key}", endpoint=endpoint)
    assert status == 202, f"public {key} admission"
    identifier = admitted["id"]
    with (f.directory / "operations").open("a") as out:
        print(identifier, file=out)
    return identifier, f.wait(identifier, limit=120)


@contextmanager
def block_role_create(f):
    label = f"{f.name}-role-lock"
    def hold():
        try:
            f.sql(f"SET application_name='{label}'; BEGIN; "
                  "LOCK TABLE pg_authid IN SHARE MODE; SELECT pg_sleep(30); ROLLBACK;")
        except RuntimeError as error:
            if str(error) != "Node fixture command":
                raise
    lock = Thread(target=hold, daemon=True)
    lock.start()
    try:
        until = time.monotonic() + 10
        while f.sql(f"SELECT EXISTS (SELECT FROM pg_locks l JOIN pg_stat_activity a USING(pid) "
                    f"WHERE a.application_name='{label}' AND l.relation='pg_authid'::regclass "
                    "AND l.mode='ShareLock' AND l.granted);") != "t":
            assert time.monotonic() < until, "fixture role lock acquired"
            time.sleep(.2)
        yield
    finally:
        f.sql(f"SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name='{label}';")
        lock.join(5)
        assert not lock.is_alive(), "fixture role lock removed"


def before_database_failure(f, endpoint, before_role):
    label = "before-role" if before_role else "before-database"
    if not before_role:
        f.sql("ALTER ROLE postgres IN DATABASE postgres SET session_preload_libraries='auto_explain';")
    try:
        with block_role_create(f) if before_role else nullcontext():
            create, receipt = request_operation(f, "POST", f.connections, label, endpoint,
                                                 {"slug": f.slug, "server": f.server})
            assert receipt["status"] == "failed" and receipt["error_code"] == "database.server_admin_failed", f"{label} failure"
    finally:
        if not before_role:
            f.sql("ALTER ROLE postgres IN DATABASE postgres RESET session_preload_libraries;")
    with sqlite3.connect(db_path, uri=True) as db:
        attempt, lock = db.execute("select json_extract(input,'$.create_attempt'),lock_key from operations where id=?",
                                   (create,)).fetchone()
        assert lock is None and re.fullmatch(r"[a-f0-9]{32}", attempt), "definitive create attempt released"
        boundary = {name: (status, output) for name, status, output in db.execute(
            "select name,status,output from operation_engine_steps where operation_id=?", (create,))}
    assert boundary["create-role"][0] == ("failed" if before_role else "done"), "role commit boundary"
    assert boundary["create-database"][0] == "pending", "no database create dispatched"
    assert f.sql(f"SELECT count(*) FROM pg_database WHERE datname='{f.target_db}';") == "0", "database absent before recovery"
    if not before_role:
        assert boundary["set-credential"][0] == "failed", "credential fence refused before database creation"
        role_oid = json.loads(boundary["create-role"][1])["role_oid"]
        assert f.sql(f"SELECT oid FROM pg_roles WHERE rolname='{f.target_db}';") == str(role_oid), "issued role exists"
        f.sql(f"""COMMENT ON ROLE "{f.target_db}" IS 'different_fixture_attempt';""")
        try:
            refused, rejected = request_operation(f, "DELETE", f"{f.connections}/{f.slug}", "mismatched-role", endpoint)
            assert rejected["status"] == "failed" and rejected["error_code"] == "database.ownership_unproven", "foreign marker refused"
            assert f.sql(f"SELECT oid FROM pg_roles WHERE rolname='{f.target_db}';") == str(role_oid), "unqualified role preserved"
        finally:
            f.sql(f"""COMMENT ON ROLE "{f.target_db}" IS '{attempt}';""")
    else:
        role_oid = None
        refused = None
        assert f.sql(f"SELECT count(*) FROM pg_roles WHERE rolname='{f.target_db}';") == "0", "role absent before recovery"
    removed, result = request_operation(f, "DELETE", f"{f.connections}/{f.slug}", f"remove-{label}", endpoint)
    assert result["status"] == "succeeded" and result["result"] == {"backend": "absent"}, "public Rust removal settled absent"
    with sqlite3.connect(db_path, uri=True) as db:
        steps = db.execute("select action,status,first_order_expires_ms,output from operation_engine_steps "
                           "where operation_id=? order by id", (removed,)).fetchall()
        assert [step[0] for step in steps] == ["docker.container.read", "postgres.role.drop"], "signed role-only recovery"
        assert all(step[1] == "done" and step[2] is not None for step in steps), "signed recovery completed"
        seen = json.loads(steps[-1][3])["create_binding"]
        assert seen["attempt"] == attempt and seen["role_oid"] == role_oid, "recovery returned exact attempt and OID"
    assert f.request("GET", f"{f.connections}/{f.slug}")[0] == 404, "failed reservation removed"
    assert f.sql(f"SELECT count(*) FROM pg_roles WHERE rolname='{f.target_db}';") == "0", "role absent after recovery"
    assert f.sql("SELECT id FROM public.sentinel;", f.sibling_db) == "19", "sibling unchanged after recovery"
    emit(f"{label}.json", {"create": create, "removal": removed, "mismatched_role_removal": refused,
                           "database_absent_before_recovery": True, "exact_attempt_and_oid": True,
                           "role_absent": True, "reservation_removed": True, "sibling_unchanged": True})


def definitive_failure(f, endpoint):
    # A new database inherits template1's schema. This makes the first ACL step
    # fail its exact owner check after the managed role and database were created.
    f.sql("ALTER SCHEMA public OWNER TO postgres;", "template1")
    try:
        status, admitted = f.request("POST", f.connections, {"slug": f.slug, "server": f.server},
                                     key=f"{f.name}-acl-failure", endpoint=endpoint)
        assert status == 202, "ACL failure admission"
        identifier = admitted["id"]
        with (f.directory / "operations").open("a") as out:
            print(identifier, file=out)
        receipt = f.wait(identifier, limit=120)
        assert receipt["status"] == "failed" and receipt["error_code"] == "database.server_admin_failed", "ACL failure result"
        with sqlite3.connect(db_path, uri=True) as db:
            assert db.execute("select lock_key from operations where id=?", (identifier,)).fetchone() == (None,), "failed create releases server"
            boundary = dict(db.execute("select name,status from operation_engine_steps where operation_id=?", (identifier,)))
            assert boundary["create-role"] == "done" and boundary["create-database"] == "done", "partial creation is known"
            assert boundary["revoke-database-public"] == "failed", "definitive ACL failure"
    finally:
        f.sql("ALTER SCHEMA public OWNER TO pg_database_owner;", "template1")
    removal, absent = request_operation(f, "DELETE", f"{f.connections}/{f.slug}", "remove-after-acl", endpoint)
    assert absent["status"] == "succeeded" and absent["result"] == {"backend":"absent"}, "public Rust removal of partial database"
    with sqlite3.connect(db_path, uri=True) as db:
        assert db.execute("select json_extract(state,'$.engine.owner') from operations where id=?",
                          (removal,)).fetchone() == ("rust",), "partial database removal used Rust"
    assert f.request("GET", f"{f.connections}/{f.slug}")[0] == 404, "failed connection can be removed"
    assert f.sql("SELECT id FROM public.sentinel;", f.sibling_db) == "19", "failed create leaves sibling unchanged"
    emit("definitive-failure.json", {"operation": identifier, "error_code": receipt["error_code"],
                                     "fence_released": True, "failed_connection_removed": True,
                                     "sibling_unchanged": True})


def fault_fixture_names(f):
    suffix = f.name.removeprefix("mdb-")
    assert re.fullmatch(r"[a-f0-9]{12}", suffix)
    audit = f"db_create_proof_{suffix}"
    return audit, f"{audit}_role"


def remove_fault_fixture(f):
    audit, trigger = fault_fixture_names(f)
    with sqlite3.connect(Path.home() / ".orbit" / "gateway.sqlite", timeout=10) as db:
        db.execute("BEGIN IMMEDIATE")
        db.execute(f"DROP TRIGGER IF EXISTS {trigger}")
        db.execute(f"DROP TABLE IF EXISTS {audit}")
    with sqlite3.connect(db_path, uri=True) as db:
        assert db.execute("SELECT COUNT(*) FROM sqlite_master WHERE name IN (?,?)",
                          (audit, trigger)).fetchone() == (0,), "recovery fault fixture removed"


@contextmanager
def missing_role_receipt(f, key):
    # Fault injection for this fixture and idempotency key only. Discard the
    # persisted result after the real role-create receipt, then age replay.
    audit, trigger = fault_fixture_names(f)
    assert key == f"{f.name}-create"
    path = Path.home() / ".orbit" / "gateway.sqlite"
    with sqlite3.connect(path, timeout=10) as db:
        db.execute("BEGIN IMMEDIATE")
        db.execute(f"CREATE TABLE {audit} (operation_id integer NOT NULL, role_oid integer NOT NULL)")
        db.execute(f"""CREATE TRIGGER {trigger} AFTER UPDATE OF status ON operation_engine_steps
            WHEN OLD.name='create-role' AND OLD.status='sent' AND NEW.status='done'
                AND EXISTS (SELECT 1 FROM operations
                    WHERE id=OLD.operation_id AND kind='database.create' AND idempotency_key='{key}')
            BEGIN
                INSERT INTO {audit} VALUES (NEW.operation_id, json_extract(NEW.output, '$.role_oid'));
                UPDATE operation_engine_steps SET status='sent', first_order_expires_ms=1,
                    resend_at_ms=0, done_ms=null, output=null WHERE id=NEW.id;
            END""")
    try:
        yield audit
    finally:
        remove_fault_fixture(f)


@contextmanager
def subscribed_records(runtime):
    directory = stage / f"{runtime}-reverb"
    directory.mkdir(mode=0o700)
    address = "10.45.0.1"
    with (directory / "subscriber.log").open("w") as log:
        process = subprocess.Popen(
            ["php", str(stage / "subscriber.php"), str(directory), stock, address, address,
             str(Path.home() / ".orbit/ca/root.pem")],
            cwd=stage / "gateway", stdout=subprocess.DEVNULL, stderr=log,
        )
        try:
            for _ in range(100):
                if (directory / "subscribed-private-orbit").exists():
                    assert (directory / "unauthorized-denied").exists()
                    break
                assert process.poll() is None, "Reverb subscriber exited"
                time.sleep(0.1)
            else:
                raise AssertionError("Reverb subscription timed out")
            yield directory / "frames.jsonl"
        finally:
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=5)


def verify_created_frame(frames, f, endpoint):
    status, records = f.request("GET", f.connections, endpoint=endpoint)
    assert status == 200
    record, = (row for row in records if row["slug"] == f.slug)
    for _ in range(50):
        matches = []
        if frames.exists():
            for line in frames.read_text().splitlines():
                frame = json.loads(line)
                if (frame["channel"], frame["event"]) == ("private-orbit", "database.created"):
                    notice = json.loads(frame["data"])
                    if notice["id"] == record["id"]:
                        matches.append(notice)
        if matches:
            break
        time.sleep(0.1)
    assert len(matches) == 1, "expected exactly one database.created event"
    assert matches[0]["data"] == record, "database.created must match the redacted public record"


def exercise(runtime, endpoint):
    with subscribed_records(runtime) as frames:
        exercise_and_compare(runtime, endpoint, frames)


def exercise_and_compare(runtime, endpoint, frames):
    f = fixture(runtime, "setup")
    f.setup()
    if runtime == "rust":
        before_database_failure(f, endpoint, True)
        before_database_failure(f, endpoint, False)
        definitive_failure(f, endpoint)
    key = f"{f.name}-create"
    payload = {"slug": f.slug, "server": f.server}
    start = time.monotonic()
    fault = missing_role_receipt(f, key) if runtime == "rust" else nullcontext()
    with fault as audit:
        status, admitted = f.request("POST", f.connections, payload, key=key, endpoint=endpoint)
        assert status == 202 and admitted["kind"] == "database.create", f"admission HTTP {status}"
        identifier = admitted["id"]
        with (f.directory / "operations").open("a") as out:
            print(identifier, file=out)
        receipt = f.wait(identifier, limit=120)
        assert receipt["status"] == "succeeded", (receipt["status"], receipt["error_code"], receipt["failed_step"])
        assert receipt["result"] == {"backend": "active"}
        if runtime == "rust":
            with sqlite3.connect(db_path, uri=True) as db:
                original_oid, = db.execute(f"select role_oid from {audit} where operation_id=?", (identifier,)).fetchone()
                recovered, = db.execute(
                    "select output from operation_engine_steps where operation_id=? and name='resume-create-role'",
                    (identifier,)).fetchone()
                attempt, = db.execute("select json_extract(input,'$.create_attempt') from operations where id=?",
                                      (identifier,)).fetchone()
            assert json.loads(recovered)["role_oid"] == original_oid, "the real executor recovered the same role OID"
            observed = f.sql(f"SELECT oid::text || ':' || shobj_description(oid, 'pg_authid') "
                             f"FROM pg_roles WHERE rolname='{f.target_db}';")
            assert observed == f"{original_oid}:{attempt}", "live role belongs to the admitted attempt"
            emit("receipt-recovery.json", {"operation": identifier, "same_role_oid": True,
                                           "same_attempt": True, "fault_injection": "discard_persisted_role_receipt_and_age_replay"})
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
                   where operation_id=? and name!='create-role' order by first_sent_ms,id""", (identifier,)
            ).fetchall()
            assert all(step[1] == "done" and step[2] is not None for step in steps), "signed actions settled"
            assert [step[0] for step in steps] == actions, "signed resume action sequence"
            assert db.execute("select status,error_code from operation_engine_steps "
                              "where operation_id=? and name='create-role'", (identifier,)).fetchone() == (
                                  "skipped", "postgres.write_outcome_unknown")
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
    verify_created_frame(frames, f, endpoint)
    assert f.sql("SELECT id FROM public.sentinel;", f.sibling_db) == "19", "sibling database unchanged"
    emit(f"{runtime}.json", {"operation": identifier, "elapsed_ms": round((time.monotonic() - start) * 1000),
                             "observed": {"http": 202, "result": receipt["result"], "owner_login": True,
                                          "owner_and_acls": True, "database_created_reverb": True, "idempotent": True, "sibling_unchanged": True}})


def compare():
    php = json.loads((stage / "php.json").read_text())
    rust = json.loads((stage / "rust.json").read_text())
    assert php["observed"] == rust["observed"], "public result and independent PostgreSQL observations"
    emit("comparison.json", {"matched": True, "php": php, "rust": rust, "signed_rust_actions": actions[:4] + [actions[3]] + actions[4:]})


def cleanup():
    failures = []
    for runtime in ("php", "rust"):
        if (stage / runtime / "claimed").exists():
            try:
                f = fixture(runtime, "cleanup")
                if runtime == "rust":
                    remove_fault_fixture(f)
                f.cleanup()
            except Exception:
                failures.append(runtime)
    assert not failures, "fixture cleanup failed for " + ", ".join(failures)
    emit("cleanup.json", {"leftovers": 0})


def evidence():
    run = json.load(sys.stdin)
    observations = {}
    for name in ("comparison", "before-role", "before-database", "definitive-failure", "receipt-recovery", "cleanup", "stock-failure", "candidate-failure", "compare-failure", "cleanup-failure"):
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

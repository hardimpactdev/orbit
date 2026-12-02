"""Paired managed destroy proof. Secret values never enter the evidence."""
import importlib.util
import json
from pathlib import Path
import re
import secrets
import sqlite3
import subprocess
import sys
import time

stage_arg, stock, candidate, scenario, phase = sys.argv[1:]
stage = Path(stage_arg)
assert stage.parent == Path.home() and re.fullmatch(r"mdbd-[a-f0-9]{16}", stage.name)
assert scenario == "managed"
if phase == "recipient":
    print(json.dumps({(stage / "node").read_text().strip(): (stage / "recipient.pub").read_text().strip()}))
    sys.exit(0)

actions = [
    "docker.container.read",
    "postgres.database.guard",
    "postgres.database.drop",
    "postgres.role.drop",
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


def destroy(db, f, endpoint, runtime, blocked=False):
    key = f"{f.name}-{'blocked' if blocked else 'remove'}"
    route = f"{f.connections}/{f.slug}"
    start = time.monotonic()
    status, admitted = f.request("DELETE", route, key=key, endpoint=endpoint)
    assert status == 202, f"destroy HTTP {status}"
    identifier = admitted["id"]
    with (f.directory / "operations").open("a") as out:
        print(identifier, file=out)
    receipt = f.wait(identifier, limit=90)
    owner, lock = db.execute(
        "select json_extract(state,'$.engine.owner'),lock_key from operations where id=?", (identifier,)
    ).fetchone()
    assert lock is None
    expected_status = "failed" if blocked else "succeeded"
    expected_result = {"error_code": "database.in_use"} if blocked else {"backend": "absent"}
    assert receipt["status"] == expected_status, (receipt["status"], receipt["error_code"])
    assert receipt["result"] == expected_result
    if runtime == "rust":
        assert owner == "rust"
        rows = db.execute(
            "select action,status,first_order_expires_ms,output from operation_engine_steps where operation_id=? order by id",
            (identifier,),
        ).fetchall()
        assert [row[0] for row in rows] == actions
        assert [row[1] for row in rows] == (["done", "failed", "pending", "pending"] if blocked else ["done"] * 4)
        assert all(row[2] is not None for row in rows[:2 if blocked else 4])
        if not blocked:
            inspected, guarded, removed, role = [json.loads(row[3]) for row in rows]
            assert inspected["run"] == guarded["run"] == removed["run"] == role["run"]
            assert guarded["identity"] == removed["identity"] == role["identity"]
    else:
        assert owner != "rust"
    replay, same = f.request("DELETE", route, key=key, endpoint=endpoint)
    assert replay == 202 and same["id"] == identifier
    status, _ = f.request("DELETE", f"{route}-different", key=key, endpoint=endpoint)
    assert status == 409
    return {"http": 202, "status": expected_status, "result": expected_result, "replay": True}, identifier, round((time.monotonic() - start) * 1000)


def exercise(runtime, endpoint):
    f = fixture(runtime, "setup")
    f.setup()
    with sqlite3.connect(f"file:{Path.home()}/.orbit/gateway.sqlite?mode=ro", uri=True) as db:
        command = f"sudo -n docker exec -i -u postgres {f.container()} psql -XAt -d {f.target_db}"
        with subprocess.Popen(f.ssh + [command], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL) as session:
            try:
                session.stdin.write(b"SELECT pg_sleep(120);\n")
                session.stdin.flush()
                for _ in range(10):
                    count = f.sql(f"SELECT count(*) FROM pg_stat_activity WHERE datname='{f.target_db}';")
                    if count == "1":
                        break
                    time.sleep(1)
                assert count == "1"
                refused, refusal_id, refusal_ms = destroy(db, f, endpoint, runtime, blocked=True)
                assert f.request("GET", f"{f.connections}/{f.slug}")[0] == 200
                assert f.sql(f"SELECT datallowconn FROM pg_database WHERE datname='{f.target_db}';") == "t"
            finally:
                f.sql(f"SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname='{f.target_db}';")
                session.stdin.close()
                session.wait(timeout=10)
        removed, removal_id, removal_ms = destroy(db, f, endpoint, runtime)
        assert f.request("GET", f"{f.connections}/{f.slug}")[0] == 404
        assert f.sql(f"""SELECT NOT EXISTS (SELECT FROM pg_database WHERE datname='{f.target_db}')
            AND NOT EXISTS (SELECT FROM pg_roles WHERE rolname='{f.target_db}');""") == "t"
        assert f.sql("SELECT id FROM public.sentinel;", f.sibling_db) == "19"
    emit(f"{runtime}.json", {"observed": {"blocked": refused, "removed": removed, "sibling_unchanged": True},
                            "operations": [refusal_id, removal_id], "elapsed_ms": [refusal_ms, removal_ms]})


def compare():
    php = json.loads((stage / "php.json").read_text())
    rust = json.loads((stage / "rust.json").read_text())
    assert php["observed"] == rust["observed"]
    emit("comparison.json", {"matched": True, "php": php, "rust": rust, "signed_rust_actions": actions})


def cleanup():
    for runtime in ("php", "rust"):
        if (stage / runtime / "claimed").exists():
            fixture(runtime, "cleanup").cleanup()
    emit("cleanup.json", {"leftovers": 0})


try:
    {"stock": lambda: exercise("php", stock), "candidate": lambda: exercise("rust", candidate),
     "compare": compare, "cleanup": cleanup}[phase]()
except Exception as error:
    line = __import__("traceback").extract_tb(error.__traceback__)[-1].lineno
    emit(f"{phase}-failure.json", {"failure": type(error).__name__, "line": line,
                                   "assertion": str(error) if isinstance(error, AssertionError) else None})
    sys.exit(1)

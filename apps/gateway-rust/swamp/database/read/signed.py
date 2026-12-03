"""Public HTTP and signed executor parity for managed database connections."""
import json
import os
import sqlite3
import sys
from pathlib import Path
from urllib.parse import urlsplit

from stock import Proof, require

stage_arg, stock, candidate, case, phase = sys.argv[1:]
stage = Path(stage_arg)
os.environ["LEASE"] = stage_arg
db = sqlite3.connect(Path.home() / ".orbit/gateway.sqlite", timeout=10)
node = db.execute("select id from nodes where name='app-dev'").fetchone()[0]
action = {"read": "postgres.catalog.read", "write": "postgres.row.update", "update": "valkey.config.read"}[case]


def emit(data, file):
    encoded = json.dumps(data, sort_keys=True)
    (stage / (file + ".json")).write_text(encoded + "\n")
    print(encoded)


def fixture(runtime, allocate=False):
    key = stage / f"{runtime}.port"
    if allocate:
        key.write_text(str(urlsplit({"stock": stock, "candidate": candidate}[runtime]).port - 10000))
    port = key.read_text()
    label = "p1db-" + case[0] + "-" + stage.name[5:15] + {"stock": "10", "candidate": "20"}[runtime]
    return Proof("https://10.45.0.1", str(Path.home() / ".orbit/ca/root.pem"), node,
                 "nested-app-dev", label, port)


def stock_scope(proof, listener, connection):
    original = proof.base
    proof.base = listener + "/api/v1/"
    try:
        count = proof.operation_count(connection["id"])
        listed = proof.request("GET", "database-connections")
        require(any(row["slug"] == proof.fixture for row in listed), "stock list contains the fixture")
        detail = proof.request("GET", proof.connection)
        require(detail == connection and "password" not in detail, "stock detail and redaction")
        require(proof.operation_count(connection["id"]) == count, "list and detail leave Operation count unchanged")
        output = {"list_status": 200, "detail_status": 200, "read_only_operation_delta": 0}
        for label, method, suffix, kind, body in (
            ("schema", "GET", "/schema", "database.read", None),
            ("describe", "GET", "/describe/alpha", "database.read", None),
            ("query_read", "POST", "/query", "database.read", {"sql": "SELECT 1 AS one"}),
            ("query_outside_write_shape", "POST", "/query", "database.write",
             {"sql": "UPDATE public.alpha SET id = 1", "write": True}),
        ):
            result, operation = proof.operation(method, proof.connection + suffix, kind, body)
            owner = db.execute("select json_extract(state,'$.engine.owner') from operations where id=?",
                               (operation,)).fetchone()[0]
            require(owner is None, f"{label} keeps PHP ownership")
            output[label] = {"owner": "php", "result": result}
        return output
    finally:
        proof.base = original


def exercise(runtime):
    proof = fixture(runtime, allocate=True)
    proof.setup(case)
    before = proof.request("GET", proof.connection)
    identity = proof.run_identity()
    target = {"read": ("GET", "/tables", None),
              "write": ("POST", "/query", {"sql": "UPDATE public.items SET qty = 7 WHERE id = 1", "write": True}),
              "update": ("PATCH", "", {"database": "1"})}[case]
    method, suffix, payload = target
    kind = f"database.{case}"
    listen = {"stock": stock, "candidate": candidate}[runtime]
    key = proof.fixture + ":public"

    def selected(body, expected_failure=None, request_key=None):
        saved = proof.base
        try:
            proof.base = listen + "/api/v1/"
            return proof.operation(method, proof.connection + suffix, kind, body,
                                   failure=expected_failure, key=request_key)
        finally:
            proof.base = saved

    result, op = selected(payload, request_key=key)
    require(selected(payload, request_key=key) == (result, op), "keyed replay")
    observation = {"result": result, "keyed_replay": True}
    if case == "read":
        require(result == {"tables": ["alpha", "zebra"]}, "only ordered current-schema tables")
        observation["php_scope"] = stock_scope(proof, listen, before)
    elif case == "write":
        require(result == {"backend": "active", "row_count": 1, "truncated": False}, "affected row parity")
        same, _ = selected(payload)
        missing, _ = selected({**payload, "sql": "UPDATE public.items SET qty = 7 WHERE id = 9"})
        require(same == result and missing == {**result, "row_count": 0}, "unchanged and missing row parity")
        query, _ = proof.query("SELECT id, qty FROM public.items ORDER BY id")
        require(query["rows"] == [{"id": "1", "qty": "7"}, {"id": "2", "qty": "3"}], "selective host effect")
        observation.update(same_count=1, missing_count=0, selective_effect=True)
    else:
        require(result == {"backend": "active"}, "index update result")
        refused, _ = selected({"database": "999"}, expected_failure="database.index_invalid")
        require(refused == {"error_code": "database.index_invalid"}, "live index bound")
        before["database"] = "1"
        observation.update(index=1, range_refusal="database.index_invalid")
    current = proof.request("GET", proof.connection)
    before.pop("updated_at", None)
    current.pop("updated_at", None)
    require(current == before and proof.run_identity() == identity, "connection and exact Docker run")
    owner = db.execute("select json_extract(state,'$.engine.owner') from operations where id=?", (op,)).fetchone()[0]
    evidence = {"observation": observation, "operation_id": op, "owner": owner or "php"}
    if runtime == "candidate":
        require(owner == "rust", "selected request reached Rust admission and worker")
        steps = db.execute("select action,status,first_order_expires_ms from operation_engine_steps where operation_id=? order by id",
                           (op,)).fetchall()
        require([(a, s) for a, s, _ in steps] == [("docker.container.read", "done"), (action, "done")]
                and all(expiry for _, _, expiry in steps), "signed orders and bound receipts")
        evidence["receipted_actions"] = [step[0] for step in steps]
    else:
        require(owner is None, "stock worker ownership")
    emit(evidence, runtime)


def compare():
    php, rust = (json.loads((stage / f"{name}.json").read_text()) for name in ("stock", "candidate"))
    require(php["observation"] == rust["observation"], "public result and host parity")
    emit({"matched": True, "scenario": case, "stock": php, "candidate": rust}, "comparison")


def cleanup():
    for runtime in ("stock", "candidate"):
        if (stage / f"{runtime}.port").exists():
            proof = fixture(runtime)
            if proof.lease.exists():
                proof.wait_for_active_operations()
                proof.cleanup()
    emit({"leftovers": 0}, "cleanup")


try:
    if phase in ("stock", "candidate"):
        exercise(phase)
    else:
        {"compare": compare, "cleanup": cleanup}[phase]()
except Exception as error:
    line = __import__("traceback").extract_tb(error.__traceback__)[-1].lineno
    emit({"failure": type(error).__name__, "line": line,
          "detail": str(error) if isinstance(error, RuntimeError) else None}, f"{phase}-failure")
    sys.exit(1)

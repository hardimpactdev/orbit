#!/usr/bin/env python3
"""Check two exact ordinary writes, then the separate stock List, for each isolated backend."""
import json
import re
import sys
import uuid
from collections import Counter
from pathlib import Path


ACTION = sys.argv[1]
ROOT = Path(sys.argv[2])
KEY = "extension.documents.enabled"
PREFIX = "/api/v1/extensions"
ENABLED = ACTION == "enable"
PUBLIC = {"name": "documents", "enabled": ENABLED}
CLOCKS = ["2026-01-01 00:00:00", "2026-01-01 00:01:00"]


def load(path):
    return json.loads(path.read_text())


def lines(path):
    return path.read_text().splitlines() if path.exists() else []


def jsonl(path):
    return [json.loads(line) for line in lines(path)]


def documents(snapshot):
    rows = [row for row in snapshot["settings"] if row["key"] == KEY]
    assert len(rows) <= 1
    return next(iter(rows), None)


def others(snapshot):
    return [row for row in snapshot["settings"] if row["key"] != KEY]


def compare_owner(owner):
    directory = ROOT / owner
    assert lines(directory / "cleanup") == ["listener_gone=yes"]
    before, first, repeat, final = [
        load(directory / f"{phase}.json") for phase in ("before", "first", "repeat", "after-list")
    ]
    snapshots = [before, first, repeat, final]
    assert all(s["database"] == before["database"] for s in snapshots)
    assert all(others(s) == others(before) for s in snapshots)
    assert all(s["operations"] == s["jobs"] == 0 for s in snapshots)
    assert all(documents(s) == documents(first) for s in (repeat, final))
    if ENABLED:
        assert documents(before) is None
        row = documents(first)
        assert row == {
            "id": before["sequence"] + 1, "scope_type": "gateway", "scope_id": 0,
            "key": KEY, "value": "1", "is_secret": 0, "storage_type": "text",
            "created_at": CLOCKS[0], "updated_at": CLOCKS[0],
        }
        assert all(s["sequence"] == row["id"] for s in (first, repeat, final))
    else:
        assert documents(before)["value"] == "1"
        assert documents(first) is None
        assert all(s["sequence"] == before["sequence"] for s in snapshots)

    opened = jsonl(directory / "opened-php.jsonl")
    assert opened and all(entry == {**before["database"], "php_clock": CLOCKS[0]} for entry in opened)
    ingress = jsonl(directory / "ingress.jsonl")
    assert [(entry["method"], entry["path"]) for entry in ingress] == [
        ("POST", f"{PREFIX}/documents/{ACTION}"), ("POST", f"{PREFIX}/documents/{ACTION}"), ("GET", PREFIX),
    ]
    assert all(entry["remote_addr"] == "10.45.0.2" for entry in ingress)
    responses = jsonl(directory / "response.jsonl")
    assert len(responses) == 3
    ids = []
    for response in responses:
        assert response["status"] == 200
        req_id = response["body"]["meta"]["request_id"]
        uuid.UUID(req_id)
        assert response["request_id_header"] == req_id
        ids.append(req_id)
    assert len(set(ids)) == 3
    assert [r["php_clock"] for r in responses] == [*CLOCKS, CLOCKS[1]]
    assert [r["body"]["data"] for r in responses[:2]] == [PUBLIC, PUBLIC]
    for phase in ("first", "repeat"):
        assert load(directory / f"{phase}.cli.json") == PUBLIC
        assert lines(directory / f"{phase}.cli.exit") == ["0"]
    list_data = responses[2]["body"]["data"]
    assert list(list_data) == ["tasks", "ai-router", "documents", "vault", "conn"]
    assert list_data == dict.fromkeys(list_data, False) | {"documents": ENABLED}
    list_http = (directory / "list.http").read_text()
    headers, body = list_http.split("\n\n", 1)
    assert headers.startswith("HTTP/1.1 200")
    assert re.search(rf"(?im)^x-orbit-request-id: {re.escape(ids[2])}$", headers)
    assert json.loads(body) == responses[2]["body"]

    public = [r for r in jsonl(directory / "public.jsonl") if r["request"]["uri"].startswith(PREFIX)]
    assert len(public) == 3
    for sent, expected_id in zip(public, ids, strict=True):
        assert sent["status"] == 200 and sent["request"]["remote_ip"] == "10.45.0.2"
        headers = {k.lower(): v for k, v in sent["resp_headers"].items()}
        assert headers["x-orbit-request-id"] == [expected_id]

    activities = [a for a in final["activity"] if a["request_id"] in ids[:2]]
    assert [a["request_id"] for a in activities] == ids[:2]
    assert all(a["command"] == f"extension:{ACTION}" and a["status"] == "succeeded"
               and a["caller_node_id"] == 2 and a["target_node_id"] is None and a["error_code"] is None
               for a in activities)
    notices = jsonl(directory / "notices.jsonl")
    for req_id in ids[:2]:
        assert [(n["type"], n["status"]) for n in notices if n["request_id"] == req_id] == [
            ("activity.created", "running"), ("activity.updated", "succeeded"),
        ]
    assert not lines(directory / "forbidden-effects.jsonl")

    queries = jsonl(directory / "queries.jsonl")
    counts = [dict(Counter(f"{q['scope']}/{q['kind']}" for q in queries if q["request_id"] == i)) for i in ids]
    for entry in counts[:2]:
        assert entry["activity/insert"] == entry["activity/update"] == 1
    assert counts[2]["settings/select"] == 5
    stock_kinds = [["select", "insert"], ["select"]] if ENABLED else [["delete"], ["delete"]]
    for i, expected in zip(ids[:2], stock_kinds if owner == "stock" else [[], []], strict=True):
        assert [q["kind"] for q in queries if q["request_id"] == i and q["scope"] == "settings"] == expected
    pdo = [lines(directory / f"{phase}.pdo") for phase in ("first", "repeat")]
    assert pdo == ([["identity"], ["identity"]] if owner == "rust" else
                   ([[], []] if ENABLED else [["settings_delete_affected 1"], ["settings_delete_affected 0"]]))

    effects = jsonl(directory / "outbound.jsonl")
    rust_queries = []
    rust_outcomes = []
    if owner == "rust":
        assert effects == [{"method": "POST", "path": f"/api/v1/private/extensions/documents/{ACTION}", "request_id": i} for i in ids[:2]]
        log = lines(directory / "rust.log")
        assert f"gateway-writer-ready {before['database']['device']} {before['database']['inode']}" in log
        rust_queries = [e.split()[1:] for e in log if e.startswith("gateway-writer-sql ")]
        rust_outcomes = [e.split()[1:] for e in log if e.startswith("extension-writer-response ")]
        sql = [["1", "1", "0", "0", "1", "1", "0"], ["1", "0", "0", "0", "1", "1", "0"]] if ENABLED else [
            ["0", "0", "0", "1", "0", "0", "0"], ["0", "0", "0", "1", "0", "0", "0"],
        ]
        outcomes = ["inserted", "already_enabled"] if ENABLED else ["deleted", "already_absent"]
        assert rust_queries == [[i, *row] for i, row in zip(ids, sql)]
        assert rust_outcomes == [[i, "200", outcome] for i, outcome in zip(ids, outcomes)]
    else:
        assert not effects
    return {
        "opened_database": before["database"], "write_request_ids": ids[:2], "readback_request_id": ids[2],
        "php_query_counts": counts, "pdo_by_write": pdo, "private_exchanges": len(effects),
        "writer_sql_columns": ["SELECT", "INSERT", "UPDATE", "DELETE", "BEGIN", "COMMIT", "ROLLBACK"],
        "writer_queries": rust_queries, "writer_outcomes": rust_outcomes,
        "documents_before": documents(before), "documents_after": documents(final),
        "sequence": [s["sequence"] for s in snapshots], "unrelated_settings": others(final), "list": list_data,
    }


assert ACTION in {"enable", "disable"}
stock = compare_owner("stock")
rust = compare_owner("rust")
for key in ("documents_before", "documents_after", "sequence", "unrelated_settings", "list"):
    assert stock[key] == rust[key], key
assert stock["opened_database"] != rust["opened_database"]
print(json.dumps({"action": ACTION, "stock": stock, "candidate": rust,
                  "durable_operations": 0, "queued_jobs": 0, "orders": 0, "product_swamp": 0}, indent=2))

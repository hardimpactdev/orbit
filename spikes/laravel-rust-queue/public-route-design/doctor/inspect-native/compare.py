"""Check the one ordinary role-only Doctor request on each matched backend."""

import json
import sys
from collections import Counter
from pathlib import Path
from uuid import UUID


evidence = Path(sys.argv[1])


def load(path):
    return json.loads(path.read_text())


def rows(path):
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


before = load(evidence / "before.json")
assert len(before["facts"]) == 3 and len(before["problems"]) == 1 and not before["activities"]
unchanged = ("database", "facts", "problems", "problem_state", "operations", "jobs")
scoped = ("controller_node", "action_node", "report_node", "facts", "ordered_roles")
expected_issues = [
    ("role.lifecycle_not_active", "drift", 11, "app-dev", "Role lifecycle is not active.", "active", "failed"),
    ("role.inspection_failed", "unverifiable", "node:3", "fixture-observed",
     "One or more checks have no usable fact from the Node agent.", "verifiable", "unverifiable"),
    ("role.services_inactive", "drift", 13, "app-prod", "A role service is not active.", "active",
     "caddy.service: not-found/not-found"),
]
facts_sql = 'select * from "node_facts" where "node_id" = ? and "kind" in (?, ?, ?)'
roles_sql = 'select * from "node_roles" where "node_roles"."node_id" = ? and "node_roles"."node_id" is not null order by "id" asc'
output = {"sources": load(evidence / "sources.json"), "database": before["database"], "legs": {}}
reports = []
prior_activities = []
for owner, exchange_count in (("stock", 0), ("rust", 1)):
    directory = evidence / owner
    [ingress] = rows(directory / "ingress.jsonl")
    assert (ingress["method"], ingress["path"], ingress["remote_addr"]) == ("POST", "/api/v1/doctor", "10.45.0.2")
    [response] = rows(directory / "response.jsonl")
    request_id = response["request_id_header"]
    assert str(UUID(request_id)) == request_id
    assert response["status"] == 200 and response["body"]["meta"] == {"request_id": request_id}
    assert list(response["body"]) == ["data", "meta"]
    [public] = [row for row in rows(directory / "public.jsonl") if row["request"]["uri"] == "/api/v1/doctor"]
    assert public["status"] == 200 and public["request"]["method"] == "POST" and public["request"]["remote_ip"] == "10.45.0.2"
    headers = {key.lower(): value for key, value in public["resp_headers"].items()}
    assert headers["x-orbit-request-id"] == [request_id]

    report = response["body"]["data"]
    reports.append(report)
    assert report["healthy"] is False
    assert report["summary"] == {"nodes": 1, "families": 1, "checks": 4, "drift": 2, "unverifiable": 1, "informational": 0}
    [node] = report["nodes"]
    assert (node["node_id"], node["node_name"], node["healthy"]) == (3, "fixture-observed", False)
    assert node["agent"] == {"state": "offline", "since": "2026-01-01T00:00:00Z"}
    [family] = node["families"]
    assert set(family) == {"family", "status", "checked", "issues"}
    assert (family["family"], family["status"], family["checked"]) == ("role", "unverifiable", 4)
    keys = ("code", "kind", "resource_id", "resource_name", "summary", "expected", "observed")
    assert [tuple(issue[key] for key in keys) for issue in family["issues"]] == expected_issues
    assert all(issue["resource_type"] == "role" for issue in family["issues"])
    assert (directory / "cli.exit").read_text().strip() == "1"
    assert load(directory / "cli.json") == {**report, "request_id": request_id}

    after = load(directory / "after.json")
    assert all(after[key] == before[key] for key in unchanged)
    assert after["operations"] == after["jobs"] == 0
    assert after["activities"][:-1] == prior_activities
    activity = after["activities"][-1]
    prior_activities = after["activities"]
    assert (activity["command"], activity["status"], activity["request_id"], activity["caller_node_id"],
            activity["target_node_id"], activity["error_code"]) == ("doctor", "succeeded", request_id, 2, 3, None)
    assert [(notice["type"], notice["status"], notice["request_id"], notice["activity_id"])
            for notice in rows(directory / "notices.jsonl")] == [
        ("activity.created", "running", request_id, activity["id"]),
        ("activity.updated", "succeeded", request_id, activity["id"]),
    ]

    queries = rows(directory / "queries.jsonl")
    scopes = Counter(query["scope"] for query in queries)
    doctor_queries = [query for query in queries if query["scope"] in scoped]
    assert [query["scope"] for query in doctor_queries] == list(scoped), doctor_queries
    assert all(query["kind"] == "select" for query in doctor_queries)
    assert [query["sql"] for query in doctor_queries[-2:]] == [facts_sql, roles_sql]
    assert scopes["activity_caller"] == scopes["activity_target"] == 1
    activity_sql = [query["kind"] for query in queries if '"activity_log"' in query["sql"]]
    assert activity_sql == ["insert", "update"], activity_sql
    assert not rows(directory / "forbidden-effects.jsonl")
    private = rows(directory / "outbound.jsonl")
    assert private == [{"method": "POST", "path": "/api/v1/private/doctor/role", "request_id": request_id}] * exchange_count
    if owner == "rust":
        rust_responses = [line for line in (directory / "rust.log").read_text().splitlines()
                          if line.startswith("doctor-private-response ")]
        assert rust_responses == [f"doctor-private-response {request_id} 200"]
        assert ".sqlite" not in (directory / "reader-fds").read_text()

    output["legs"][owner] = {
        "public_http_status": public["status"], "request_id": request_id, "cli_exit": 1,
        "scoped_selects": len(doctor_queries), "scoped_select_sequence": list(scoped),
        "activity_caller_selects": scopes["activity_caller"], "activity_target_selects": scopes["activity_target"],
        "other_sql_statements": scopes["other"] - len(activity_sql), "activity_writes": activity_sql,
        "activity_id": activity["id"], "activity_notice_events": 2, "reverb_configured": False,
        "private_exchanges": exchange_count, "operations": 0, "jobs": 0, "node_clock_reads": 0,
        "signed_orders": 0, "product_swamp_calls": 0, "facts_and_problems_unchanged": True,
        "public_server_duration_ms": round(public["duration"] * 1000, 3),
    }

assert reports[0] == reports[1]
output["public_report"] = reports[0]
output["rust_database_descriptors"] = 0
print(json.dumps(output, indent=2))

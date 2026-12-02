"""Compare the one admitted public GET for each matched CI runner backend."""

import json
import sys
from collections import Counter
from hashlib import sha1
from pathlib import Path
from uuid import UUID


root = Path(sys.argv[1])


def load(path):
    return json.loads(path.read_text())


def rows(path):
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def wire(path):
    header, body = path.read_bytes().split(b"\r\n\r\n", 1)
    status, *fields = header.decode().split("\r\n")
    headers = dict((key.lower(), value.strip()) for key, value in (field.split(":", 1) for field in fields))
    return int(status.split()[1]), headers, body


def report_contract(report):
    assert report["generated_at"] == "2026-11-16T12:00:00Z" and report["window_hours"] == 48
    assert report["github_error_code"] is None
    assert report["repositories"] == [
        {"repository": "acme/alpha", "error_code": None, "truncated": False},
        {"repository": "acme/beta", "error_code": None, "truncated": True},
    ]
    assert [job["job_id"] for job in report["jobs"]] == [905, 904, 906, 903, 801, 802]
    node, = report["nodes"]
    assert (node["node_id"], node["node_name"]) == (3, "ci-a")
    assert node["places"] == {"total": 3, "proof_only": False, "runner_jobs": 1, "proof_copies": 1, "free": 1}
    assert node["proof_copies"] == [{"instance_id": 31, "instance_name": "fixture-warm-copy", "task_group_id": 21}]
    assert node["runner_state"] == {"observed_at": "2026-11-16T11:58:59Z", "stale": True, "error_code": None}
    assert node["resources"] == {"observed_at": "2026-11-16T11:59:30Z", "possibly_outdated": True,
                                 "cpu_pressure": 12.5, "memory_pressure": 0.5,
                                 "memory": {"used_bytes": 4000, "total_bytes": 16000},
                                 "disk": {"used_bytes": 300, "total_bytes": 1000}}
    first, second = node["runners"]
    assert [first["name"], second["name"]] == ["ci-a-1", "ci-a-2"]
    assert (first["state"], first["service"], first["version"], first["busy"]) == ("running", "active", "2.330.0", False)
    assert (second["state"], second["service"], second["version"], second["busy"]) == ("running", "active", None, True)
    assert first["current_job"]["job_id"] == 905 and second["current_job"] is None
    assert first["stats"] == {"jobs": 2, "failed": 1, "queue_wait_seconds_median": 12, "run_seconds_median": 45, "busy_seconds": 91}
    assert second["stats"] == {"jobs": 0, "failed": 0, "queue_wait_seconds_median": None, "run_seconds_median": None, "busy_seconds": 0}


result = {"sources": load(root / "sources.json"), "legs": {}}
report_bytes = []
public_headers = []
adapter_calls = []
cache_outcomes = []
scope_counts = []
request_ids = []
keys = {
    "beta_workflows": "orbit:ci-runners:workflows:acme/beta",
    "alpha_jobs": "orbit:ci-runners:run-jobs:acme/alpha:80:2",
    "jobs": "orbit:ci-runners:jobs",
    "states": "orbit:ci-runners:states",
    "next": "orbit:ci-runners:next",
    "alpha_workflows": "orbit:ci-runners:workflows:acme/alpha",
    "verdict": "orbit:ci-runners:workflows:acme/alpha:11",
    "hint": "orbit:ci-runners:workflows:acme/alpha:11:once",
    "activity_sample": "orbit:activity:read:" + sha1(b"ci:runners|10.45.0.2|api/v1/ci/runners").hexdigest(),
}
for leg, exchange in (("stock", 0), ("rust", 1)):
    path = root / leg
    assert "gateway_ready=yes\ncurl_exit=0" in (path / "stage").read_text()
    assert (path / "cleanup").read_text() == "leg_removed=yes listener_gone=yes\n"
    status, headers, body = wire(path / "response.http")
    request_id = (path / "request-id").read_text().strip()
    request_ids.append(request_id)
    assert str(UUID(request_id)) == request_id
    assert status == 200 and headers["x-orbit-request-id"] == request_id, (status, body)
    assert headers["cache-control"] == "no-store, private" and headers["content-type"] == "application/json"
    response = json.loads(body)
    assert list(response) == ["data", "meta"] and response["meta"] == {"request_id": request_id}
    [ingress] = rows(path / "ingress.jsonl")
    assert (ingress["method"], ingress["path"], ingress["remote_addr"]) == ("GET", "/api/v1/ci/runners", "10.45.0.2")
    [gateway] = rows(path / "response.jsonl")
    assert gateway == {"status": status, "request_id": request_id, "body": response}
    report_contract(response["data"])
    report_bytes.append(body.replace(request_id.encode(), b"<request-id>"))
    public_headers.append({key: value for key, value in headers.items() if key not in ("date", "x-orbit-request-id")})

    before, after = load(path / "before.json"), load(path / "after.json")
    assert before["durable"] == after["durable"] and not before["activity"]
    assert all(after["durable"][key]["count"] == 0 for key in ("operations", "jobs", "problem_fingerprints"))
    assert after["durable"]["proof_warm_copies"]["count"] == 1
    assert after["activity"] == [{"command": "ci:runners", "status": "succeeded", "request_id": request_id,
                                  "caller_node_id": 2, "error_code": None}]
    assert rows(path / "notices.jsonl") == [{"type": "activity.created", "status": "succeeded", "request_id": request_id}]
    assert not rows(path / "forbidden-effects.jsonl")
    assert before["cache"][keys["beta_workflows"]] == [22]
    assert [job["job_id"] for job in before["cache"][keys["alpha_jobs"]]] == [801, 802]
    for label, key in keys.items():
        if label in ("beta_workflows", "alpha_jobs"):
            assert before["cache"][key] == after["cache"][key]
        else:
            assert before["cache"][key] is None
    assert after["cache"][keys["jobs"]] == {key: response["data"][key] for key in ("repositories", "jobs", "github_error_code")}
    assert len(after["cache"][keys["states"]]) == 6 and after["cache"][keys["next"]] == "acme/beta"
    assert after["cache"][keys["alpha_workflows"]] == [11]
    assert all(after["cache"][keys[label]] is True for label in ("verdict", "hint", "activity_sample"))
    cache = rows(path / "cache.jsonl")
    cache_outcomes.append(cache)
    for label in ("beta_workflows", "alpha_jobs"):
        assert {"event": "hit", "key": keys[label]} in cache
    for label in ("jobs", "states", "next", "alpha_workflows", "verdict"):
        assert {"event": "miss", "key": keys[label]} in cache and {"event": "write", "key": keys[label]} in cache
    assert {"event": "write", "key": keys["hint"]} in cache

    external = rows(path / "adapters.jsonl")
    adapter_calls.append(external)
    assert len(external) == 14
    github = [item for item in external if item["call"][1].startswith("https://api.github.com/")]
    grafana = [item for item in external if item["call"][1].startswith("http://10.45.0.193:3000/")]
    assert (len(github), len(grafana)) == (12, 2)

    sql = rows(path / "sql.jsonl")
    counts = dict(Counter(item["scope"] for item in sql))
    scope_counts.append(counts)
    bulk = [item for item in sql if item["scope"].startswith("bulk_")]
    assert [item["scope"] for item in bulk] == ["bulk_nodes", "bulk_copies", "bulk_facts"]
    assert all(item["kind"] == "select" for item in bulk)
    assert all("exists(" in item["sql"] and item["kind"] == "select" for item in sql if item["scope"] == "places_eligibility")
    assert [item["kind"] for item in sql if item["scope"] == "activity_row"] == ["insert"]

    private = rows(path / "private.jsonl")
    visits = rows(path / "stock-visits.jsonl")
    assert len(private) == exchange
    if leg == "stock":
        assert visits == [{"name": name, "records": 6, "visits": 6} for name in ("ci-a-1", "ci-a-2")]
        visit_count = sum(item["visits"] for item in visits)
    else:
        assert not visits
        [request] = private
        assert request == {"method": "POST", "request_id": request_id, "peer": "10.45.0.2", "jobs": 6, "runners": 2, "names": ["ci-a-1", "ci-a-2"]}
        [trace] = [line for line in (path / "rust.log").read_text().splitlines() if line.startswith("ci-private-response ")]
        assert trace == f"ci-private-response {request_id} 200 6 2 6"
        visit_count = int(trace.split()[-1])
        assert ".sqlite" not in (path / "reader-fds").read_text()

    result["legs"][leg] = {
        "public_status": status, "request_id": request_id, "stock_cache_control": headers["cache-control"],
        "jobs": len(response["data"]["jobs"]), "runners": len(response["data"]["nodes"][0]["runners"]),
        "distinct_runner_names": len({runner["name"] for runner in response["data"]["nodes"][0]["runners"]}),
        "local_job_visits": visit_count, "private_exchanges": len(private),
        "github_http": len(github), "grafana_http": len(grafana), "sql_by_scope": counts,
        "sql_total": len(sql), "duration_seconds": float((path / "duration").read_text().strip()),
        "activity_rows": len(after["activity"]), "activity_notice_events": 1, "reverb_configured": False,
        "durable_state_unchanged": True, "operations": 0, "jobs_dispatched": 0, "signed_orders": 0,
        "runtime_swamp_calls": 0, "leg_removed": True,
    }

assert len(set(request_ids)) == 2
assert report_bytes[0] == report_bytes[1]
assert public_headers[0] == public_headers[1]
assert adapter_calls[0] == adapter_calls[1]
assert cache_outcomes[0] == cache_outcomes[1]
assert scope_counts[0] == scope_counts[1]
result["cache_events"] = cache_outcomes[0]
result["ordered_wire_data"] = json.loads(report_bytes[0])["data"]
print(json.dumps(result, indent=2))

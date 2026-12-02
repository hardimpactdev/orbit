#!/usr/bin/env python3
"""Read-audit helpers for the activity:show probe.

    audit.py compare <php.sqlite> <rust.sqlite> <response-ids.json> <first-id>
        compare the audit rows each side wrote after <first-id>, in order: every column except id, duration_ms and
        the timestamps must match; request ids must be ones that side answered with; created_at <= updated_at
    audit.py count <sqlite> <first-id> <caller-ip> <path> <status>
        audit rows after <first-id> for one caller, path and status
    audit.py burst <port> <peer> <activity> <n>
        n concurrent GETs with distinct valid request ids; prints the statuses seen
"""
import http.client
import json
import sqlite3
import sys
import threading
import uuid

COLUMNS = ["log_name", "description", "subject_type", "subject_id", "causer_type", "causer_id", "event", "properties",
           "attribute_changes", "batch_uuid", "request_id", "command", "caller_node_id", "target_node_id", "caller_ip",
           "status", "exit_code", "error_code"]


def rows(path, first):
    db = sqlite3.connect(path)
    db.row_factory = sqlite3.Row
    return [dict(r) for r in db.execute("select * from activity_log where id > ? order by id", (first,))]


def compare(php, rust, ids_file, first):
    ids = json.load(open(ids_file))
    sides = {"php": rows(php, first), "rust": rows(rust, first)}
    problems = []
    if len(sides["php"]) != len(sides["rust"]):
        problems.append(f"row count php {len(sides['php'])} rust {len(sides['rust'])}")
    for side, side_rows in sides.items():
        for r in side_rows:
            if r["request_id"] not in ids[side]:
                problems.append(f"{side} row {r['id']} request_id {r['request_id']} was not a response id")
            if not (r["created_at"] and r["updated_at"] and r["created_at"] <= r["updated_at"]):
                problems.append(f"{side} row {r['id']} timestamps {r['created_at']} / {r['updated_at']}")
            if not isinstance(r["duration_ms"], int) or r["duration_ms"] < 0:
                problems.append(f"{side} row {r['id']} duration_ms {r['duration_ms']!r}")
    for i, (p, r) in enumerate(zip(sides["php"], sides["rust"])):
        # A generated request id differs per side by design; both were checked against the response ids above.
        generated = p["request_id"] != r["request_id"] and ids["php"].index(p["request_id"]) == ids["rust"].index(r["request_id"])
        for c in COLUMNS:
            if c == "request_id" and generated:
                continue
            pv, rv = p[c], r[c]
            if c == "properties":
                pv, rv = json.loads(pv), json.loads(rv)
            if pv != rv:
                problems.append(f"row {i + 1} {c}: php {p[c]!r} rust {r[c]!r}")
    for line in problems:
        print("  FAIL", line)
    print(f"  {'ok  ' if not problems else 'FAIL'} audit rows: {len(sides['php'])} php, {len(sides['rust'])} rust, "
          f"statuses {[r['status'] for r in sides['php']].count('failed')} failed / "
          f"{[r['status'] for r in sides['php']].count('succeeded')} sampled successes per side")
    if sides["php"]:
        sample = sides["php"][-1]
        print(f"  last php row: {json.dumps({k: sample[k] for k in ('command', 'status', 'error_code', 'caller_node_id', 'caller_ip', 'properties')})}")
    return 1 if problems else 0


def count(path, first, ip, req_path, status):
    db = sqlite3.connect(path)
    n = 0
    for (props,) in db.execute("select properties from activity_log where id > ? and caller_ip = ? and status = ? and command = 'activity:show'",
                               (first, ip, status)):
        if json.loads(props).get("path") == req_path:
            n += 1
    print(n)
    return 0


def burst(port, peer, activity, n):
    statuses = []
    barrier = threading.Barrier(n)

    def one():
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=15, source_address=(peer, 0))
        barrier.wait()
        conn.request("GET", f"/api/v1/activities/{activity}", headers={"X-Orbit-Request-Id": str(uuid.uuid4())})
        r = conn.getresponse()
        r.read()
        statuses.append(r.status)

    threads = [threading.Thread(target=one) for _ in range(n)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    print(",".join(str(s) for s in sorted(set(statuses))), len(statuses))
    return 0


cmd = sys.argv[1]
if cmd == "compare":
    sys.exit(compare(sys.argv[2], sys.argv[3], sys.argv[4], int(sys.argv[5])))
if cmd == "count":
    sys.exit(count(sys.argv[2], int(sys.argv[3]), sys.argv[4], sys.argv[5], sys.argv[6]))
if cmd == "burst":
    sys.exit(burst(int(sys.argv[2]), sys.argv[3], sys.argv[4], int(sys.argv[5])))
sys.exit(2)

#!/usr/bin/env python3
"""End-to-end driver: commit overdue alerts in PHP, discover each one's attempts by its originating request id through
MCP activity-list, fetch those attempts through MCP activity-show on PHP and Rust, and correlate them with the signed
delivery and the durable Activity rows.

    e2e.py <root> <php-port> <rust-port> <alerts-per-path>

Expects bin/e2e.sh's environment: the PHP harness path in SPIKE_HARNESS, SPIKE_COMMIT_LOG, SPIKE_PRODUCER_LOG, the
webhook log at <root>/hook.log, and DB_DATABASE.

The same two observers serve both pipelines, so their numbers compare. Per alert, one thread per runtime starts before
the PHP command and runs independently: it waits for the commit marker, then polls its runtime's MCP
`activity-list {request_id: <origin>}` as the serving host (127.0.10.5) every 2 ms. Each records its first poll after
the marker, its first observed attempt and its first observed `succeeded`; these include the observer's own call
latency, so they are first-observed times, not exact visibility. The show calls (as 127.0.10.2, on each runtime, with
the attempt ids that runtime's list returned) are timed on their own. Latencies are raw wall-clock times.
Exits 1 on any failed check.
"""
import http.client
import json
import os
import re
import sqlite3
import statistics
import subprocess
import sys
import threading
import time

root, php_port, rust_port, per_path = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
harness, commit_log, db_path = os.environ["SPIKE_HARNESS"], os.environ["SPIKE_COMMIT_LOG"], os.environ["DB_DATABASE"]
producer_log = os.environ["SPIKE_PRODUCER_LOG"]
hook_log = f"{root}/hook.log"
PORTS = {"php": php_port, "rust": rust_port}
SHOW_CALLER = "127.0.10.2"   # fetches the discovered attempts through activity-show
OBSERVER = "127.0.10.5"      # the serving host: discovers through activity-list, for both pipelines alike
fails = 0


def check(label, ok, detail=""):
    global fails
    print(f"  {'ok  ' if ok else 'FAIL'} {label}{(': ' + detail) if detail else ''}")
    fails += 0 if ok else 1


def lines(path):
    try:
        return [json.loads(line) for line in open(path) if line.strip()]
    except FileNotFoundError:
        return []


def db():
    return sqlite3.connect(db_path, timeout=5)


def harness_run(*args):
    out = subprocess.run(["php", harness, *args], capture_output=True, text=True, timeout=60)
    if out.returncode != 0:
        raise SystemExit(f"harness {args} failed: {out.stderr.strip()[:300]}")
    return out.stdout


def tool(side, peer, name, args, conn=None):
    """POST /mcp tools/call; returns (conn, isError, parsed tool text)."""
    conn = conn or http.client.HTTPConnection("127.0.0.1", PORTS[side], timeout=10, source_address=(peer, 0))
    conn.request("POST", "/mcp", body=json.dumps({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": name, "arguments": args}}),
                 headers={"Content-Type": "application/json", "Accept": "application/json, text/event-stream"})
    result = json.loads(conn.getresponse().read())["result"]
    return conn, result["isError"], json.loads(result["content"][0]["text"])


def attempts_in_db(rid):
    return [r[0] for r in db().execute(
        "select id from activity_log where command = 'operation:overdue-alert' and request_id = ? order by id desc", (rid,))]


def one(command, label):
    """Commits one alert. Two observers, one per runtime, start before the PHP command and run independently: each
    tails the commit log for the marker, then polls its runtime's MCP `activity-list {request_id}` every 2 ms. Neither
    waits on the PHP command's exit or on the other observer."""
    before = len(lines(commit_log))
    seen = {side: {} for side in PORTS}

    def observe(side):
        mine = seen[side]
        end = time.time() + 20
        rid = None
        conn = None
        while time.time() < end and "succeeded_at" not in mine:
            if rid is None:
                marks = lines(commit_log)
                if len(marks) <= before:
                    time.sleep(0.002)
                    continue
                rid = marks[before]["request_id"]
                mine["first_poll_at"] = time.time()
            conn, is_error, body = tool(side, OBSERVER, "activity-list", {"request_id": rid}, conn)
            if not is_error and body["data"]:
                now = time.time()
                mine.setdefault("discovered_at", now)
                mine["attempts"] = [(a["id"], a["status"]) for a in body["data"]]
                if any(a["status"] == "succeeded" for a in body["data"]):
                    mine["succeeded_at"] = now
                    break
            time.sleep(0.002)

    observers = [threading.Thread(target=observe, args=(side,)) for side in PORTS]
    for o in observers:
        o.start()
    harness_run(*command)
    mark = lines(commit_log)[before]
    for o in observers:
        o.join()
    rid, committed = mark["request_id"], mark["committed_at"]
    end = time.time() + 10
    delivered = None
    while time.time() < end and delivered is None:
        delivered = next((h for h in lines(hook_log) if h.get("request_id") == rid), None)
        time.sleep(0.002)
    # Show uses the attempt ids each runtime's own list returned.
    shows = {}
    for side in PORTS:
        for attempt, _ in seen[side].get("attempts", []):
            t = time.perf_counter()
            _, is_error, body = tool(side, SHOW_CALLER, "activity-show", {"activity": attempt})
            shows.setdefault(side, []).append(((time.perf_counter() - t) * 1000, is_error, body))
    return {"path": label, "request_id": rid, "committed_at": committed, "hook": delivered, "seen": seen, "shows": shows,
            "attempts": [a for a, _ in seen["rust"].get("attempts", [])]}


def verify(result):
    """Per alert, from the MCP results first: both observers discovered the same attempts; both runtimes show the same
    rows, carrying the origin request id and the webhook receipt; each show answers under its own inner request id.
    Then, only to corroborate: the attempt ids are the alert's durable rows in SQL, and each show wrote its audit row."""
    rid, label = result["request_id"], result["path"]
    found = {side: [a for a, _ in result["seen"][side].get("attempts", [])] for side in PORTS}
    ok = bool(found["rust"]) and found["php"] == found["rust"]
    hook = result["hook"] or {}
    ok = ok and hook.get("request_id") == rid and hook.get("sig_ok") is True
    inner_ids = []
    ok = ok and len(result["shows"].get("php", [])) == len(found["php"]) and len(result["shows"].get("rust", [])) == len(found["rust"])
    for side in PORTS:  # each show answers for exactly the attempt id it was given
        ok = ok and [b["data"]["id"] for _, _, b in result["shows"].get(side, [])] == found[side]
    for (_, pe, pb), (_, re_, rb) in zip(result["shows"].get("php", []), result["shows"].get("rust", [])):
        ok = ok and pe is False and re_ is False and pb["data"] == rb["data"] and pb["data"]["request_id"] == rid
        ok = ok and pb["data"]["properties"].get("request_id") == rid
        inner_ids += [pb["meta"]["request_id"], rb["meta"]["request_id"]]
    succeeded = [r for _, _, r in result["shows"].get("rust", []) if r["data"]["status"] == "succeeded"]
    ok = ok and len(succeeded) == 1 and succeeded[0]["data"]["properties"].get("webhook") == {"outcome": "done"}
    ok = ok and len(set(inner_ids)) == len(inner_ids) and rid not in inner_ids
    # SQL afterwards, for corroboration only.
    ok = ok and found["rust"] == attempts_in_db(rid)
    audited = {r[0] for r in db().execute(
        f"select request_id from activity_log where command = 'activity:show' and request_id in ({','.join('?' * len(inner_ids))})", inner_ids)}
    return ok and audited == set(inner_ids)


def ms(a, b):
    return None if a is None or b is None else round((b - a) * 1000, 1)


def stat(values):
    v = [x for x in values if x is not None]
    return f"median {round(statistics.median(v), 2)} ms, max {round(max(v), 2)} ms" + ("" if len(v) == len(values) else f" ({len(values) - len(v)} missing)") if v else "n/a"


def summary(label, results):
    hooks = [h for h in lines(hook_log) if h.get("request_id") in {r["request_id"] for r in results}]
    ids = [h["request_id"] for h in hooks]
    check(f"{label}: every alert delivered exactly once with a valid signature",
          len(ids) == len(set(ids)) == len(results) and all(h["sig_ok"] is True for h in hooks),
          f"{len(ids)} deliveries, {len(set(ids))} distinct, {len(results)} alerts")
    check(f"{label}: every alert discovered by its origin request id, and its attempts are its durable rows "
          "(same ids through PHP MCP activity-list); both runtimes show the same attempts with the origin id and webhook receipt; "
          "every show has its own inner id and audit row", all(verify(r) for r in results))
    attempts = sorted({len(r["attempts"]) for r in results})
    print(f"  {label}: attempts per alert {attempts}")
    deliv = [ms(r["committed_at"], (r["hook"] or {}).get("at")) for r in results]
    print(f"  {label}: commit → signed delivery {stat(deliv)}")
    observed = {}
    complete = all(all(k in r["seen"][side] for k in ("first_poll_at", "discovered_at", "succeeded_at")) for r in results for side in PORTS)
    check(f"{label}: both observers recorded a first poll, a discovery and a `succeeded` for every alert", complete)
    for side in PORTS:
        lag = [ms(r["committed_at"], r["seen"][side].get("first_poll_at")) for r in results]
        disc = [ms(r["committed_at"], r["seen"][side].get("discovered_at")) for r in results]
        succ = [ms(r["committed_at"], r["seen"][side].get("succeeded_at")) for r in results]
        observed[side] = {"first_poll_lag_ms": lag, "first_observed_ms": disc, "first_observed_succeeded_ms": succ}
        print(f"  {label}: {side} MCP observer: first poll after the commit marker {stat(lag)}; "
              f"commit → first observed attempt {stat(disc)}; commit → first observed `succeeded` {stat(succ)}")
    show = {side: [round(t, 3) for r in results for t, _, _ in r["shows"].get(side, [])] for side in PORTS}
    print(f"  {label}: activity-show of a discovered attempt: php {stat(show['php'])}; rust {stat(show['rust'])}")
    return {"delivery_ms": deliv, "observers": observed, "show_ms": show}


print("== negative: rollbacks commit nothing, so nothing is produced, delivered, written or discovered")
rows_before = db().execute("select count(*) from activity_log where command = 'operation:overdue-alert'").fetchone()[0]
hooks_before, producer_before, commits_before = len(lines(hook_log)), len(lines(producer_log)), len(lines(commit_log))
rolled = [harness_run("native-rollback").split()[-1], harness_run("rollback", "tasks").split()[-1]]
uuid_re = re.compile(r"\A[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\Z")
check("rollback: the two rolled-back origin ids are distinct UUIDs", len(set(rolled)) == 2 and all(uuid_re.match(r) for r in rolled), " ".join(rolled))
time.sleep(2)
check("rollback: no commit mark", len(lines(commit_log)) == commits_before)
check("rollback: no producer call", len(lines(producer_log)) == producer_before)
check("rollback: no delivery", len(lines(hook_log)) == hooks_before and not any(h.get("request_id") in rolled for h in lines(hook_log)))
check("rollback: no Activity row", db().execute("select count(*) from activity_log where command = 'operation:overdue-alert'").fetchone()[0] == rows_before)
for side in PORTS:
    found = [tool(side, OBSERVER, "activity-list", {"request_id": r})[2]["data"] for r in rolled]
    check(f"rollback: {side} MCP activity-list discovers no attempt for the rolled-back origin ids", found == [[], []], " ".join(rolled))

report = {}
for label, command in (("native (socket producer → laravel-rust worker)", ["native-dispatch", "1"]),
                       ("PHP reference (Laravel job → horizon:work)", ["dispatch", "1", "tasks"])):
    print(f"== {label}: {per_path} alerts, one at a time")
    results = [one(command, label) for _ in range(per_path)]
    report[label] = summary(label, results)
    # The attempt ids are durable: rediscovered at the end, through PHP's list, they are unchanged.
    again = [[a["id"] for a in tool("php", SHOW_CALLER, "activity-list", {"request_id": r["request_id"]})[2]["data"]] for r in results]
    check(f"{label}: attempt ids rediscovered unchanged after the run", again == [r["attempts"] for r in results])
json.dump(report, open(f"{root}/e2e.json", "w"), indent=1)
print(f"== e2e: {fails} failed check(s)")
sys.exit(1 if fails else 0)

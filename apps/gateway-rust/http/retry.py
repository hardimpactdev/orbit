#!/usr/bin/env python3
"""Retry discovery: a controlled rejected delivery per worker, followed through MCP activity-list/show by its origin.

    retry.py <root> <php-port> <rust-port> <redis-port>

PHP's semantics are the reference: SendOperationOverdueAlert has tries=1 and no backoff, and
OperationOverdueAlerts::send() never throws. A rejected webhook (HttpReleaseAlertWebhook → ReleaseAlertStep::failed
('rejected', status)) ends as one `failed` Activity row with `operation.alert_webhook_failed` and the receipt, and the
job itself completes: no retry, no failed job. The receiver (webhook.py --fail-operation 7001) would accept a second
delivery of the same origin, so a retry would show. A separate alert (operation 7002) then succeeds; it is a new
origin, not a retry. Exits 1 on any failed check.
"""
import http.client
import json
import os
import sqlite3
import subprocess
import sys
import threading
import time

root, php_port, rust_port, redis_port = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
harness, commit_log, db_path = os.environ["SPIKE_HARNESS"], os.environ["SPIKE_COMMIT_LOG"], os.environ["DB_DATABASE"]
native_db = os.environ["SPIKE_NATIVE_DB"]
hook_log = f"{root}/hook.log"
PORTS = {"php": php_port, "rust": rust_port}
OBSERVER, SHOW_CALLER = "127.0.10.5", "127.0.10.2"
RETRY_WAIT = 8.0   # past both workers' 5 s blocking pop; tries=1 has no backoff, so a retry would come at once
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


def tool(side, peer, name, args):
    conn = http.client.HTTPConnection("127.0.0.1", PORTS[side], timeout=10, source_address=(peer, 0))
    conn.request("POST", "/mcp", body=json.dumps({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": name, "arguments": args}}),
                 headers={"Content-Type": "application/json", "Accept": "application/json, text/event-stream"})
    result = json.loads(conn.getresponse().read())["result"]
    return result["isError"], json.loads(result["content"][0]["text"])


def commit(command, operation):
    before = len(lines(commit_log))
    env = dict(os.environ, SPIKE_OPERATION_ID=str(operation))
    out = subprocess.run(["php", harness, *command], capture_output=True, text=True, timeout=60, env=env)
    if out.returncode != 0:
        raise SystemExit(f"harness failed: {out.stderr.strip()[:300]}")
    return lines(commit_log)[before]


def discover(rid):
    """Both runtimes' lists, concurrently, until an attempt is terminal (failed or succeeded)."""
    seen = {}

    def observe(side):
        end = time.time() + 20
        while time.time() < end:
            is_error, body = tool(side, OBSERVER, "activity-list", {"request_id": rid})
            if not is_error and any(a["status"] in ("failed", "succeeded") for a in body["data"]):
                seen[side] = [(a["id"], a["status"]) for a in body["data"]]
                return
            time.sleep(0.005)

    threads = [threading.Thread(target=observe, args=(s,)) for s in PORTS]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    return seen


def redis_len(db, *keys):
    """Sum of LLEN/ZCARD; a valkey-cli error or a reply that is not an integer is a failure, never a zero. The keys and
    logical DBs were confirmed by bin/retry.sh with a known job on each queue before the workers started."""
    total = 0
    for key, kind in keys:
        cmd = ["valkey-cli", "-p", redis_port, "-n", db, "llen" if kind == "list" else "zcard", key]
        out = subprocess.run(cmd, capture_output=True, text=True)
        reply = out.stdout.strip()
        if out.returncode != 0 or not reply.isdigit():
            raise SystemExit(f"valkey-cli {' '.join(cmd[3:])} failed: rc {out.returncode}, reply {reply!r}, {out.stderr.strip()[:200]}")
        total += int(reply)
    return total


def failed_jobs():
    return (sqlite3.connect(db_path).execute("select count(*) from failed_jobs").fetchone()[0],
            sqlite3.connect(native_db).execute("select count(*) from rust_failed_jobs").fetchone()[0])


def follow(label, command, operation, want):
    """Commits one alert and checks its whole attempt history by origin, after giving any retry time to happen."""
    mark = commit(command, operation)
    rid = mark["request_id"]
    first = discover(rid)
    check(f"{label}: both runtimes discovered a terminal attempt for origin {rid}", set(first) == {"php", "rust"} and first["php"] == first["rust"],
          json.dumps(first))
    time.sleep(RETRY_WAIT)
    history = {side: [(a["id"], a["status"]) for a in tool(side, OBSERVER, "activity-list", {"request_id": rid})[1]["data"]] for side in PORTS}
    check(f"{label}: attempt history after {RETRY_WAIT:.0f} s is one attempt, unchanged, on both runtimes",
          history["php"] == history["rust"] == first.get("rust") and len(history["rust"]) == 1, json.dumps(history["rust"]))
    attempt = history["rust"][0][0] if history["rust"] else None
    shown = {side: tool(side, SHOW_CALLER, "activity-show", {"activity": attempt}) for side in PORTS}
    data = shown["rust"][1].get("data", {})
    check(f"{label}: activity-show of attempt {attempt} is the same row on both runtimes", all(not e for e, _ in shown.values())
          and shown["php"][1]["data"] == shown["rust"][1]["data"] and data.get("id") == attempt and data.get("request_id") == rid)
    check(f"{label}: attempt status, error code and webhook receipt",
          (data.get("status"), data.get("error_code"), data.get("properties", {}).get("webhook")) == want,
          json.dumps([data.get("status"), data.get("error_code"), data.get("properties", {}).get("webhook")]))
    deliveries = [h for h in lines(hook_log) if h.get("request_id") == rid]
    want_served = 503 if want[0] == "failed" else 200
    check(f"{label}: the receiver saw exactly one signed delivery, served {want_served}",
          len(deliveries) == 1 and deliveries[0]["sig_ok"] is True and deliveries[0]["served"] == want_served,
          json.dumps([(d["served"], d["sig_ok"]) for d in deliveries]))
    return data


print(f"== PHP's semantics: tries=1, no backoff, send() never throws; receiver rejects the first delivery of operation 7001")
before_failed = failed_jobs()
rows = {}
for label, command in (("native (socket producer → laravel-rust worker)", ["native-dispatch", "1"]),
                       ("PHP reference (Laravel job → horizon:work)", ["dispatch", "1", "tasks"])):
    print(f"== {label}")
    rows[label] = follow(f"{label}, rejected delivery", command, 7001,
                         ("failed", "operation.alert_webhook_failed", {"outcome": "failed", "reason": "rejected", "http_status": 503}))
    follow(f"{label}, next alert (a new origin, not a retry)", command, 7002, ("succeeded", None, {"outcome": "done"}))

print("== after both workers")
check("no failed job on either worker (the job completed; the delivery failure lives in the Activity row)", failed_jobs() == before_failed,
      f"php failed_jobs, rust_failed_jobs: {failed_jobs()}")
check("nothing waiting, reserved or delayed on either queue",
      redis_len("1", ("orbit-gateway:queues:tasks", "list"), ("orbit-gateway:queues:tasks:reserved", "z"), ("orbit-gateway:queues:tasks:delayed", "z")) == 0
      and redis_len("2", ("queues:{orbit-alerts}", "list"), ("queues:{orbit-alerts}:reserved", "z"), ("queues:{orbit-alerts}:delayed", "z")) == 0)
native, php = rows.values()
same_shape = {k: v for k, v in native["properties"].items() if k not in ("request_id", "occurred_at", "overdue_since")} == \
             {k: v for k, v in php["properties"].items() if k not in ("request_id", "occurred_at", "overdue_since")}
check("the rejected attempt's row has the same shape from both workers (ignoring its own request id and times)",
      same_shape and (native["status"], native["error_code"], native["command"]) == (php["status"], php["error_code"], php["command"]))
print(f"== retry: {fails} failed check(s)")
sys.exit(1 if fails else 0)

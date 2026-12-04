#!/usr/bin/env python3
"""The unmodified PHP entry point, OperationOverdueAlerts::raise(), on a persisted Operation, through the spike's
opt-in queue adapter into the native laravel-rust worker, with the ordinary PHP connection and horizon:work as control.

    raise.py <root> <php-port> <rust-port> <redis-port> <alerts-per-path>

Per path: a rolled-back raise() must produce, deliver, write and expose nothing; a raise() held 1 s inside its
transaction must deliver only after the commit; then <alerts-per-path> committed raise() calls are timed commit →
signed delivery, and each alert is followed through MCP activity-list → activity-show → operation-show on PHP and Rust
to persisted Operation 10. Exits 1 on any failed check.
"""
import http.client
import json
import os
import re
import sqlite3
import statistics
import subprocess
import sys
import time

root, php_port, rust_port, redis_port, per_path = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), sys.argv[4], int(sys.argv[5])
harness, commit_log, db_path, producer_log = os.environ["SPIKE_HARNESS"], os.environ["SPIKE_COMMIT_LOG"], os.environ["DB_DATABASE"], os.environ["SPIKE_PRODUCER_LOG"]
socket = os.environ["SPIKE_PRODUCER_SOCKET"]
hook_log = f"{root}/hook.log"
PORTS = {"php": php_port, "rust": rust_port}
OPERATION = 10
CALLER = "127.0.10.2"   # a Gateway-edge caller: may read the Activity and node 6's Operation
UUID = re.compile(r"\A[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\Z")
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


def harness(env_extra, *args):
    env = dict(os.environ, **env_extra)
    out = subprocess.run(["php", harness_path, *args], capture_output=True, text=True, timeout=60, env=env)
    if out.returncode != 0:
        raise SystemExit(f"harness {args} failed: {out.stderr.strip()[:300]}")
    return out.stdout.strip()


harness_path = harness_file = os.environ["SPIKE_HARNESS"]


def tool(side, name, args):
    conn = http.client.HTTPConnection("127.0.0.1", PORTS[side], timeout=10, source_address=(CALLER, 0))
    conn.request("POST", "/mcp", body=json.dumps({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": name, "arguments": args}}),
                 headers={"Content-Type": "application/json", "Accept": "application/json, text/event-stream"})
    result = json.loads(conn.getresponse().read())["result"]
    return result["isError"], json.loads(result["content"][0]["text"])


def qlen(db, key, kind="list"):
    out = subprocess.run(["valkey-cli", "-p", redis_port, "-n", db, "llen" if kind == "list" else "zcard", key], capture_output=True, text=True)
    reply = out.stdout.strip()
    if out.returncode != 0 or not reply.isdigit():
        raise SystemExit(f"valkey-cli {key}: rc {out.returncode} {reply!r}")
    return int(reply)


def queues_empty():
    return (qlen("1", "orbit-gateway:queues:tasks") + qlen("1", "orbit-gateway:queues:tasks:reserved", "z")
            + qlen("2", "queues:{orbit-alerts}") + qlen("2", "queues:{orbit-alerts}:reserved", "z")) == 0


def alert_rows():
    return sqlite3.connect(db_path).execute("select count(*) from activity_log where command = 'operation:overdue-alert'").fetchone()[0]


def wait_delivery(rid, timeout=10):
    end = time.time() + timeout
    while time.time() < end:
        hits = [h for h in lines(hook_log) if h.get("request_id") == rid]
        if hits:
            time.sleep(0.3)   # a duplicate would arrive right behind the first
            return [h for h in lines(hook_log) if h.get("request_id") == rid]
        time.sleep(0.002)
    return []


def follow(rid, label):
    """Through MCP on both runtimes: the alert's attempts by origin, the attempt, and the Operation it names."""
    ok = True
    attempts = {}
    for side in PORTS:
        end = time.time() + 10
        while time.time() < end:
            is_error, body = tool(side, "activity-list", {"request_id": rid})
            if not is_error and any(a["status"] == "succeeded" for a in body["data"]):
                attempts[side] = [a["id"] for a in body["data"]]
                break
            time.sleep(0.01)
    ok = ok and attempts.get("php") == attempts.get("rust") and len(attempts.get("rust", [])) == 1
    if not ok:
        return False, f"attempts {attempts}"
    shown = {side: tool(side, "activity-show", {"activity": attempts["rust"][0]}) for side in PORTS}
    ops = {}
    for side, (is_error, body) in shown.items():
        props = body.get("data", {}).get("properties", {})
        ok = ok and not is_error and body["data"]["request_id"] == rid and props.get("operation_id") == OPERATION \
            and props.get("kind") == "tasks.check" and props.get("run_budget_seconds") == 900 and props.get("webhook") == {"outcome": "done"}
        ops[side] = tool(side, "operation-show", {"operation": props.get("operation_id")})
    ok = ok and shown["php"][1]["data"] == shown["rust"][1]["data"]
    ok = ok and all(not e and b["data"]["id"] == OPERATION and b["data"]["kind"] == "tasks.check" for e, b in ops.values())
    ok = ok and ops["php"][1]["data"] == ops["rust"][1]["data"]
    return ok, f"attempt {attempts['rust'][0]} → operation {OPERATION}"


print("== delegation: an unrelated harmless job through the opted-in `gateway` connection")
producer_before = len(lines(producer_log))
worker_log = f"{root}/php-worker.log"
def done_count():
    return sum("RunScheduledCommand" in line and "DONE" in line for line in open(worker_log).read().splitlines()) if os.path.exists(worker_log) else 0


def wait_done(target):
    end = time.time() + 15   # bounded
    while time.time() < end and done_count() < target:
        time.sleep(0.1)
    return done_count()


done_before = done_count()
seen = json.loads(harness({"SPIKE_RUST_ALERTS_SOCKET": socket}, "delegate-probe"))
check("with the adapter: the connection resolves to SpikeRustAlertQueue and the job is queued by the real connection",
      seen["adapter"] is True and seen["resolved"] == "SpikeRustAlertQueue" and len(seen["queued"]) == 1
      and seen["queued"][0]["connection"] == "spike-gateway-inner" and seen["queued"][0]["job"] == "App\\Jobs\\RunScheduledCommand",
      json.dumps(seen["queued"]))
check("horizon:work ran the delegated job to DONE (its unique lock is then released)", wait_done(done_before + 1) == done_before + 1)
control = json.loads(harness({}, "delegate-probe"))
check("control: the ordinary connection queues the same job as `gateway`", control["adapter"] is False and len(control["queued"]) == 1
      and control["queued"][0]["connection"] == "gateway" and control["queued"][0]["id"] != seen["queued"][0]["id"],
      f"{control['resolved']} {json.dumps(control['queued'])}")
check("horizon:work ran the control job to DONE", wait_done(done_before + 2) == done_before + 2)
check("the producer never saw the unrelated job", len(lines(producer_log)) == producer_before)
check("nothing left on either queue", queues_empty())

PATHS = (("native: raise() → spike adapter → alert:serve → laravel-rust worker", {"SPIKE_RUST_ALERTS_SOCKET": socket}, "raise:native-adapter"),
         ("control: raise() → ordinary gateway connection → horizon:work", {}, "raise:laravel"))
report = {}
for label, env_extra, path in PATHS:
    print(f"== {label}")
    before = {"hooks": len(lines(hook_log)), "producer": len(lines(producer_log)), "commits": len(lines(commit_log)), "rows": alert_rows()}
    out = harness(env_extra, "raise-rollback", str(OPERATION))
    pushed = out.split()[2]
    time.sleep(1.5)
    detail = f"adapter saw push {pushed}" if pushed != "-" else "ordinary connection pushes only after commit"
    check(f"{label}: rollback — no commit mark, producer send, delivery or Activity row", before == {
        "hooks": len(lines(hook_log)), "producer": len(lines(producer_log)), "commits": len(lines(commit_log)), "rows": alert_rows()}, detail)
    check(f"{label}: rollback — nothing queued on either queue", queues_empty())
    if pushed != "-":
        check(f"{label}: rollback — the pushed origin is a UUID that neither runtime's MCP list discovers",
              bool(UUID.match(pushed)) and all(tool(side, "activity-list", {"request_id": pushed})[1]["data"] == [] for side in PORTS))

    rid = harness(env_extra, "raise", str(OPERATION), "1000")
    mark = next(m for m in lines(commit_log) if m["request_id"] == rid)
    hits = wait_delivery(rid)
    sends = [p for p in lines(producer_log) if p.get("request_id") == rid]
    check(f"{label}: held 1 s in its transaction, delivered only after the commit",
          len(hits) == 1 and hits[0]["at"] >= mark["committed_at"] >= mark["hold_ended_at"]
          and (path == "raise:laravel" or (len(sends) == 1 and sends[0]["at"] >= mark["committed_at"])),
          f"commit {mark['committed_at'] - mark['hold_ended_at']:.4f} s after the hold ended; delivery +{(hits[0]['at'] - mark['committed_at']) * 1000:.1f} ms"
          if hits else "no delivery")

    samples, followed = [], True
    for i in range(per_path):
        rid = harness(env_extra, "raise", str(OPERATION))
        mark = next(m for m in lines(commit_log) if m["request_id"] == rid)
        hits = wait_delivery(rid)
        if len(hits) != 1 or not hits[0]["sig_ok"] or hits[0]["served"] != 200 or mark["path"] != path:
            check(f"{label}: alert {i + 1} delivered exactly once, signed", False, json.dumps(hits))
            continue
        samples.append(round((hits[0]["at"] - mark["committed_at"]) * 1000, 2))
        ok, detail = follow(rid, label)
        followed = followed and ok
        if not ok:
            check(f"{label}: alert {i + 1} resolves to Operation {OPERATION} through MCP", False, detail)
    check(f"{label}: {per_path} alerts, each delivered exactly once with a valid signature", len(samples) == per_path)
    check(f"{label}: each alert's Activity, found by origin through MCP on PHP and Rust, names Operation {OPERATION}, "
          "which both runtimes show identically", followed)
    print(f"  {label}: commit → signed delivery median {statistics.median(samples)} ms, p95 {sorted(samples)[int(len(samples) * 0.95)]} ms, "
          f"max {max(samples)} ms" if samples else "  no samples")
    report[path] = samples
check("both queues empty at the end", queues_empty())

print("== reconciliation after the workers drain")
time.sleep(6)   # past both workers' 5 s blocking pop, so a late duplicate or stray job would have been delivered
check("both queues still empty", queues_empty())
committed = [m["request_id"] for m in lines(commit_log) if m.get("path", "").startswith("raise:")]
hooks = lines(hook_log)
per_origin = {rid: [h for h in hooks if h.get("request_id") == rid] for rid in committed}
check(f"every committed origin ({len(committed)}, both paths, held commits included) has exactly one signed delivery, served 200",
      len(set(committed)) == len(committed) and all(len(v) == 1 and v[0]["sig_ok"] and v[0]["served"] == 200 for v in per_origin.values()),
      f"{sum(len(v) for v in per_origin.values())} deliveries for {len(committed)} origins")
strays = [h for h in hooks if h.get("request_id") not in set(committed) and h.get("operation_id") == OPERATION]
check("no delivery for any origin that was not committed (the rolled-back ones included)", strays == [], json.dumps(strays)[:200])
json.dump(report, open(f"{root}/raise.json", "w"), indent=1)
print(f"== raise: {fails} failed check(s)")
sys.exit(1 if fails else 0)

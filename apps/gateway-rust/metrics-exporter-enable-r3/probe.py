"""Observe the ordinary Gateway and its owned fixture from a native workflow step."""

from collections import Counter
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import time
import urllib.error
import urllib.request
import uuid

root = Path(sys.argv[1])
owner, action = sys.argv[2:]
kind = "metrics.exporter_enable"
workflow = "operation-metrics-exporter-enable"
target = "/api/v1/metrics/exporters/2"
terminal_states = {"succeeded", "failed", "cancelled"}
success = {"node_id": 2, "status": "enabled", "preference_only": True}


def save(name, value):
    (root / name).write_text(json.dumps(value, indent=2) + "\n")


def load(name):
    return json.loads((root / name).read_text())


def rows(name):
    path = root / name
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def require(condition, detail):
    if not condition:
        raise AssertionError(detail)


def request(method, path, key=None):
    headers = {"Accept": "application/json"}
    if key is not None:
        headers["Idempotency-Key"] = key
    query = urllib.request.Request("http://127.0.0.1:18443" + path, headers=headers, method=method)
    started = time.monotonic_ns()
    try:
        response = urllib.request.urlopen(query, timeout=5)
    except urllib.error.HTTPError as error:
        response = error
    with response:
        payload = json.load(response)
        return {"method": method, "path": path, "http": response.status, "body": payload,
                "received_ns": time.monotonic_ns(), "duration_ms": round((time.monotonic_ns() - started) / 1e6, 3)}


def full_input():
    key = (root / "target.pub").read_text().split()
    wait = 'until body=$(curl -fs "$1") && printf %s "$body" | grep -qF -- "$2"; do sleep 1; done; printf %s "$body"'
    return {
        "exporter_node_id": 2, "enabled": True, "exporter_address": "127.0.0.2",
        "metrics_address": None, "runtime": None, "service": None,
        "ssh_execution": {
            "control_node_id": 1, "identity_file": "/etc/orbit/swamp-role-worker/ssh-identity",
            "public_key": (root / "ssh.pub").read_text().strip(),
            "target": {"name": "target", "node_id": 2, "host": "127.0.0.2", "user": "root",
                       "port": 22, "host_keys": [" ".join(key[:2])]},
        },
        "scrape_wait": ["timeout", "60", "sh", "-c", wait, "scrape-wait",
                        "http://127.0.0.1:9090/api/v1/targets?state=active", '"127.0.0.2:9100"'],
    }


def check_identity(receipt, operation_id):
    require((receipt["id"], receipt["kind"], receipt["target_type"], receipt["target_id"]) ==
            (operation_id, kind, "metrics", 2), receipt)
    require(receipt["attempts"] == 0 and not receipt["cancel_requested"], receipt)


def before_after():
    setting = load(action + ".json")
    require(setting["managed"] and setting["metrics_assignments"] == 0, setting)
    host = (root / f"host-{action}").read_text()
    require(host.startswith("Linux\n") and "target/state" in host and "node_exporter.service" in host, host)
    if action == "before":
        require(setting["preference"] == "disabled" and setting["kind_counts"] == [], setting)
        print("preference=disabled managed=yes metrics_assignments=0 role_transitions=0 host_read=yes")
    else:
        require(setting["preference"] == "enabled" and setting["roles"] == load("before.json")["roles"], setting)
        require(setting["kind_counts"] == [{"kind": kind, "count": 1}], setting)
        require(host == (root / "host-before").read_text(), host)
        print("preference=enabled metrics_assignments=0 role_transitions=0 host_unchanged=yes")


def act():
    key = root.name + "-exporter-enable"
    fresh = request("PUT", target, key)
    save("accepted.json", fresh)
    require(fresh["http"] == 202, fresh)
    receipt = fresh["body"]["data"]
    operation_id = receipt["id"]
    check_identity(receipt, operation_id)
    expected = full_input()
    require(receipt["status"] == "queued" and receipt["sequence"] == 1, receipt)
    require(receipt["input"] == expected and "steps" not in receipt, receipt)
    require(receipt["result"] is None and receipt["started_at"] is None and receipt["finished_at"] is None, receipt)
    compact = {key: value for key, value in expected.items() if not isinstance(value, (dict, list))}
    polls = []
    deadline = time.monotonic() + 40
    cadence_ms = 250
    while time.monotonic() < deadline:
        poll = request("GET", f"/api/v1/operations/{operation_id}")
        polls.append(poll)
        save("polls.json", {"cadence_ms": cadence_ms, "reads": polls})
        require(poll["http"] == 200, poll)
        current = poll["body"]["data"]
        check_identity(current, operation_id)
        require(current["input"] == compact and isinstance(current["steps"], list), current)
        if current["status"] in terminal_states:
            break
        time.sleep(cadence_ms / 1000)
    else:
        raise AssertionError("Operation did not settle within 40 seconds.")
    require(current["status"] == "succeeded" and current["result"] == success, current)
    require(current["started_at"] is not None and current["finished_at"] is not None, current)
    replay = request("PUT", target, key)
    save("replay.json", replay)
    require(replay["http"] == 202, replay)
    repeated = replay["body"]["data"]
    check_identity(repeated, operation_id)
    require(repeated["input"] == expected and repeated["result"] == success
            and repeated["sequence"] == current["sequence"], repeated)
    print("fresh_202=queued full_input=yes authorized_compact=yes terminal=enabled preference_only=yes stable_target=yes keyed_replay=yes")


def validate_notices(notices, operation_id, terminal):
    envelope_keys = {"type", "id", "at", "data"}
    data_keys = {"id", "kind", "target_type", "target_id", "status", "sequence", "current_step"}
    channels = {f"private-operation.{operation_id}", "private-orbit"}
    if not notices:
        raise AssertionError("No Gateway notices were captured.")
    terminal_sequence = min(row["envelope"]["data"]["sequence"] for row in notices
                            if row["envelope"]["data"]["status"] == "succeeded")
    per_channel = Counter()
    created = []
    committed = {}
    for row in notices:
        envelope = row["envelope"]
        data = envelope["data"]
        require(set(envelope) == envelope_keys and set(data) == data_keys, row)
        require((data["kind"], data["id"], envelope["id"], data["target_type"], data["target_id"]) ==
                (kind, operation_id, operation_id, "metrics", 2), row)
        require(row["channel"] in channels and isinstance(envelope["at"], str), row)
        sequence = data["sequence"]
        require(committed.setdefault(sequence, data) == data, row)
        if envelope["type"] == "operation.created":
            created.append(row["channel"])
            require(sequence == 1 and data["status"] == "queued", row)
        else:
            require(envelope["type"] == "operation.updated", row)
            require(1 < sequence <= terminal["sequence"], row)
            if sequence >= terminal_sequence:
                require(data["status"] == "succeeded" and data["current_step"] == terminal["current_step"], row)
            if sequence == terminal_sequence:
                per_channel[row["channel"]] += 1
    require(created == ["private-orbit"] and per_channel == Counter({channel: 1 for channel in channels}), notices)
    require(max(committed) == terminal["sequence"], notices)
    return dict(Counter(row["channel"] for row in notices)), terminal_sequence, committed


def product_history(run):
    def swamp(*args):
        return json.loads(subprocess.check_output(
            ["/usr/local/bin/swamp", "workflow", "history", *args, "--json"],
            cwd=root / "product-repo", timeout=12))
    history = swamp("get", run)
    index = swamp("list")
    save("native-history.json", history)
    save("native-list.json", index)
    return history, index


def operation_row(operation_id):
    with sqlite3.connect(root / "gateway.sqlite") as db:
        db.row_factory = sqlite3.Row
        operation = dict(db.execute("select * from operations where id=?", (operation_id,)).fetchone())
        operation["state"] = json.loads(operation["state"])
        operation["input"] = json.loads(operation["input"])
        save("gateway-row.json", operation)
        require(db.execute("select count(*) from operations").fetchone()[0] == 1, operation)
        require(db.execute("select count(*) from failed_jobs").fetchone()[0] == 0, "A Gateway job failed.")
        return operation


def collect():
    fresh = load("accepted.json")
    polls = load("polls.json")["reads"]
    terminal = polls[-1]["body"]["data"]
    operation_id = terminal["id"]
    retained = action == "retained-stock"
    operation = load("gateway-row.json") if retained else operation_row(operation_id)
    require((operation["node_id"], operation["target_id"], operation["sequence"]) ==
            (2, 2, terminal["sequence"]), operation)
    require(operation["input"] == fresh["body"]["data"]["input"], operation)
    notices = rows("notices.jsonl")
    notice_counts, terminal_notice_sequence, committed = validate_notices(notices, operation_id, terminal)
    for poll in polls:
        seen = poll["body"]["data"]
        event = committed[seen["sequence"]]
        for field in ("status", "target_id", "target_type", "current_step"):
            require(seen[field] == event[field], (seen, event))
    ingress = rows("ingress.jsonl")
    case_ingress = [line for line in ingress if line["path"] != "/up"]
    require([(line["method"], line["path"], line["remote_addr"]) for line in case_ingress] ==
            [(r["method"], r["path"], "127.0.0.1") for r in [fresh, *polls, load("replay.json")]], ingress)
    bus = rows("bus.jsonl")
    subjects = Counter(line["subject"] for line in bus)
    orders = [line for line in bus if re.fullmatch(r"orbit\.node\.[^.]+\.(orders|reads)", line["subject"])]
    receipts = [line for line in bus if line["subject"].startswith("orbit.receipts.") or line["subject"] == "orbit.gw.receipts"]
    require(not orders and not receipts, bus)
    wire = rows("swamp-wire.jsonl")
    sends = Counter(line["type"] for line in wire if line["direction"] == "send")
    record = {"operation_id": operation_id, "owner": owner, "notice_channels": notice_counts,
              "poll_count": len(polls), "put_to_first_terminal_ms": round((polls[-1]["received_ns"] - fresh["received_ns"]) / 1e6, 3),
              "public_states": [[p["body"]["data"]["status"], p["body"]["data"]["sequence"]] for p in polls],
              "timestamps": {key: operation[key] for key in ("created_at", "started_at", "dispatched_at", "finished_at")},
              "nats_subject_counts": dict(subjects), "stock_wire_sends": dict(sends), "signed_orders": 0, "receipts": 0}
    record["terminal_notice_sequence"] = terminal_notice_sequence
    record["final_public_sequence"] = terminal["sequence"]
    ssh_log = root / ("target-sshd.log" if retained else "target/sshd.log")
    if ssh_log.exists():
        sessions = [line for line in ssh_log.read_text().splitlines() if line.startswith("Accepted publickey")]
        require(len(sessions) == 2, sessions)
        record["host_ssh_sessions"] = len(sessions)
    if owner == "stock":
        run = operation["state"]["swamp_run_id"]
        require(str(uuid.UUID(run)) == run and operation["dispatched_at"] is not None, operation)
        starts = [line for line in wire if line["direction"] == "send" and line["type"] == "workflow.run"]
        require(len(starts) == 1 and starts[0]["workflow"] == workflow
                and starts[0]["start_key"] == f"operation:{operation_id}", wire)
        histories = [line for line in wire if line["direction"] == "send" and line["type"] == "workflow.history.get"]
        require(len(histories) == 1 and histories[0]["workflow"] == run, wire)
        run_reply = [line for line in wire if line["direction"] == "receive" and line["type"] == "workflow.history.get"
                     and line["id"] == histories[0]["id"] and line["code"] is None]
        require(len(run_reply) == 1 and sends["workflow.run.search"] == 1, wire)
        native = operation["state"]["native_progress"]
        require(native["run"] == run and native["active"] == [], native)
        statuses = {step["name"]: step["status"] for step in native["steps"].values() if step["job"] == "exporter"}
        require(statuses == {"Install the exporters": "skipped", "Allow the Metrics Node": "skipped",
                             "Check the endpoints": "skipped", "Publish the config": "skipped",
                             "Prove the exporter state": "succeeded"}, native)
        require({step["name"]: step["status"] for step in terminal["steps"]} == statuses, terminal)
        if retained:
            require((root / "cleanup").read_text().strip() ==
                    "fixture_disposed=yes scope_absent=yes namespace_absent=yes preference_restore=disabled", "Stock cleanup evidence")
            before, after = load("before.json"), load("after.json")
            require(before["managed"] and before["metrics_assignments"] == after["metrics_assignments"] == 0
                    and before["roles"] == after["roles"] and before["kind_counts"] == []
                    and after["kind_counts"] == [{"kind": kind, "count": 1}]
                    and before["preference"] == "disabled" and after["preference"] == "enabled", (before, after))
            require((root / "host-before").read_text() == (root / "host-after").read_text(), "Stock host state changed")
            replay = load("replay.json")
            require(replay["http"] == 202 and replay["body"]["data"]["id"] == operation_id, replay)
        else:
            history, index = product_history(run)
            require(history["workflowName"] == workflow and history["id"] == run and history["status"] == "succeeded", history)
            require(history["inputs"]["intent"] == operation["input"] and history["inputs"]["operation_id"] == operation_id, history)
            require(len(index["results"]) == 1, index)
        require(not bus and not (root / "worker.log").exists(), bus)
        record.update(native_run=run, native_workflow=workflow, native_assertion="exporter/Prove the exporter state",
                      native_step_statuses=statuses, raw_product_history_exported=not retained,
                      native_host_steps=0, native_starts=1, engine_starts=0, private_deliveries=0)
        print("native_starts=1 native_terminal_assert=yes native_host_steps=0 engine_starts=0 private_deliveries=0")
    else:
        require(not wire and not sends and operation["dispatched_at"] is None, operation)
        engine = operation["state"]["engine"]
        require(operation["state"]["swamp_run_id"] == f"engine-{operation_id}"
                and "swamp_start" not in operation["state"]
                and engine["owner"] == "rust" and engine["observed_preference"] == "enabled"
                and engine["budget_seconds"] == 600 and engine["start_pending"] is False, operation)
        require(terminal_notice_sequence == terminal["sequence"] == 2 and terminal["steps"] == []
                and terminal["current_step"] is None and terminal["current_step_started_at"] is None
                and terminal["current_step_observed_at"] is None, terminal)
        starts = [line for line in bus if line["subject"] == "orbit.engine.start" and line["reply"] is None]
        deliveries = [line for line in bus if line["reply"]]
        require(len(starts) == 1 and starts[0]["body"] == {"operation": operation_id}
                and f"start-{operation_id}" in starts[0]["header"], bus)
        require(len(deliveries) == 1 and deliveries[0]["body"] == {"operation": operation_id}
                and deliveries[0]["reply"].rsplit(".", 5)[1] == "1", bus)
        require(len(bus) == 2, bus)
        private = [json.loads(line.split(" ", 1)[1]) for line in (root / "worker.log").read_text().splitlines()
                   if line.startswith("engine-delivery ")]
        require(private == [["orbit.engine.start", operation_id, 204]], private)
        outbound = rows("gateway-outbound.jsonl")
        require([(row["method"], row["path"], row["http"]) for row in outbound] ==
                [("GET", "/engine/local-plans", 200), ("POST", "/engine/event", 204)], outbound)
        require(outbound[0]["worker"]["store"] == outbound[0]["gateway_store"]
                and outbound[0]["worker"]["plans"] == ["metrics.exporter_preference"], outbound[0])
        engine_stream = next(stream for item in load("nats-jsz.json")["account_details"] for stream in item.get("stream_detail", [])
                             if stream["name"] == "ENGINE")
        [durable] = engine_stream["consumer_detail"]
        require(durable["name"] == "gateway-engine" and durable["delivered"]["consumer_seq"] == 1
                and durable["ack_floor"]["consumer_seq"] == 1 and durable["num_redelivered"] == 0
                and durable["num_ack_pending"] == 0, durable)
        record.update(native_calls=0, engine_starts=1, engine_publications=1, jetstream_redeliveries=0,
                      jetstream_consumer_ack=durable["ack_floor"], private_deliveries=private, private_status=204,
                      local_plans_preflight=outbound[0], private_event_post=outbound[1])
        print("native_calls=0 engine_starts=1 private_deliveries=1 private_status=204")
    if retained:
        print(json.dumps(record))
    else:
        save("comparison.json", record)
    print("notice_channels=2 notices_redacted=yes signed_orders=0 receipts=0")


def compare():
    stock = root.parent / "me3-stock02"
    with (stock / "accepted.json").open() as stream:
        stock_accepted = json.load(stream)["body"]["data"]
    rust_accepted = load("accepted.json")["body"]["data"]
    for field in ("id", "kind", "target_id", "target_type", "status", "sequence", "attempts", "result"):
        require(stock_accepted[field] == rust_accepted[field], field)
    for recipe in (stock_accepted["input"], rust_accepted["input"]):
        recipe["ssh_execution"].pop("public_key")
        recipe["ssh_execution"]["target"].pop("host_keys")
    require(stock_accepted["input"] == rust_accepted["input"], "Canonical input differs after excluding fixture SSH enrollment material.")
    with (stock / "polls.json").open() as stream:
        stock_terminal = json.load(stream)["reads"][-1]["body"]["data"]
    rust_terminal = load("polls.json")["reads"][-1]["body"]["data"]
    require(stock_terminal["input"] == rust_terminal["input"], "Compact public input differs.")
    require(stock_terminal["result"] == rust_terminal["result"] == success, "Preference-only result differs.")
    require((stock / "namespace").read_text() != (root / "namespace").read_text(), "Namespace was reused.")
    for leg in (stock, root):
        sessions = [line for line in (leg / "target-sshd.log").read_text().splitlines() if line.startswith("Accepted publickey")]
        require(len(sessions) == 2, sessions)
        require((leg / "host-before").read_text() == (leg / "host-after").read_text(), str(leg))
        require((leg / "cleanup").read_text().strip() ==
                "fixture_disposed=yes scope_absent=yes namespace_absent=yes preference_restore=disabled", str(leg))
    print("full_input_matched=yes compact_get_matched=yes terminal_result_matched=yes separate_clean_namespaces=yes")


if action in {"before", "after"}:
    before_after()
elif action == "act":
    act()
elif action in {"collect", "retained-stock"}:
    collect()
elif action == "paired":
    compare()
elif action == "namespace-gone":
    namespace = (root / "namespace").read_text().strip()
    if any((path / "ns/net").is_symlink() and os.path.realpath(path / "ns/net").endswith("/" + namespace)
           for path in Path("/proc").iterdir() if path.name.isdigit()):
        raise RuntimeError(f"Fixture network namespace {namespace} is still active.")
else:
    raise SystemExit(2)

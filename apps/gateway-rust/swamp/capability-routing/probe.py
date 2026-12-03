"""Public Gateway client and read-only queue, native-history and bus observers inside the fixture."""
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import sqlite3
import subprocess
import sys
import time
import uuid

d, b = map(Path, sys.argv[1:3])
timing, phase = sys.argv[3:5]
candidate = b.name == "candidate"
db = sqlite3.connect(d/"gateway.sqlite", timeout=10)
db.row_factory = sqlite3.Row
file = d/"case.json"
case = json.loads(file.read_text()) if file.exists() else {"release": b.name, "timing": timing, "posts": []}
peer = "10.231.0.1"
body = {"port": "8443", "source": "any", "protocol": "tcp"}


def check(condition, detail):
    if not condition:
        raise AssertionError(str(detail))


def until(read, accepts, label, timeout=45):
    end = time.monotonic() + timeout
    while True:
        value = read()
        if accepts(value):
            return value
        if time.monotonic() >= end:
            raise TimeoutError(f"{label}: {value!r}")
        time.sleep(.15)


def gate(*args):
    return [b/"gateway", d, b, *args]


def signal_queue(sig):
    pid = int((d/"queue.pid").read_text())
    os.kill(pid, sig)
    if sig == signal.SIGSTOP:
        until(lambda: Path(f"/proc/{pid}/status").read_text(), lambda s: "State:\tT" in s, "queue pause")


def api(path, action=None):
    cmd = ["curl", "-sS", "--noproxy", "*", "--max-time", "12", "--interface", peer,
           "--cacert", d/"routing/cert", "-H", "Accept: application/json", "-w", "\n%{http_code}"]
    if action:
        cmd += ["-H", "Content-Type: application/json", "-H", "Idempotency-Key: "+d.name+"-"+action, "-d", json.dumps(body)]
    raw, status = subprocess.check_output([*cmd, "https://127.0.0.1:18443/api/v1"+path], text=True).rsplit("\n", 1)
    reply = json.loads(raw)
    check(int(status) == (202 if action else 200), (status, reply))
    data = reply["data"]
    if action:
        case["posts"].append({"path": path, "http": int(status), "id": data["id"], "status": data["status"], "key": d.name+"-"+action})
    return data


def write(action):
    return api("/nodes/2/firewall-rules/"+action, action)["id"]


def poll(op):
    data = api("/operations/"+str(op))
    return {k: data[k] for k in ("id", "kind", "status", "sequence", "current_step", "result")}


def state(op):
    return json.loads(db.execute("select state from operations where id=?", (op,)).fetchone()[0])


def traffic():
    result = subprocess.run(["curl", "-s", "--noproxy", "*", "--interface", peer, "--connect-timeout", "1",
                             "--max-time", "2", "-o", "/dev/null", "-w", "%{http_code}", "http://10.231.0.2:8443"], capture_output=True, text=True)
    return [result.stdout, result.returncode]


def rows(query, *args):
    return [dict(row) for row in db.execute(query, args)]


def read_report():
    return json.loads(subprocess.check_output(gate("php", b/"wire.php", "report")))


def starts(op):
    jobs = []
    for row in rows("select uuid,command from proof_start_jobs order by rowid"):
        match = re.search(r'"operationId";i:(\d+);', row["command"])
        check(match is not None, "unexpected PHP operation-starts payload")
        if int(match[1]) == op:
            jobs.append(row["uuid"])
    return jobs


def history(*args):
    env = dict(os.environ, HOME=str(d/"serve-home"), SWAMP_CONFIG_DIR="/home/orbit/.config/swamp",
               SWAMP_API_KEY_FILE="/home/orbit/.config/swamp/api-key", SWAMP_HOME=str(d/"serve-home/swamp"),
               SWAMP_NO_TELEMETRY="1", SWAMP_NO_UPDATE_CHECK="1")
    return json.loads(subprocess.check_output(["/usr/local/bin/swamp", "workflow", "history", *args, "--json"],
                                             cwd=d/"serve-repo", env=env))


def settle_legacy(op):
    subprocess.run(gate("php", b/"observer.php", str(op)), check=True)
    terminal = poll(op)
    run = state(op)["swamp_run_id"]
    check(terminal["status"] == "succeeded" and str(uuid.UUID(run)) == run, terminal)
    h = history("get", run)
    check(h["workflowName"] == "operation-firewall-direct" and h["inputs"]["operation_id"] == op and h["status"] == "succeeded", run)
    (d/"allow-history.json").write_text(json.dumps(h, indent=2)+"\n")
    return run


def messages(op, subject):
    matches = []
    for line in (d/"tap.log").read_text().splitlines():
        if line.startswith("{"):
            row = json.loads(line)
            if row["via"] == "core" and row["subject"] == subject:
                record = row["body"].get("payload") or row["body"].get("line") or row["body"]
                if str(record.get("operation")).split(":")[0] == str(op):
                    matches.append(row)
    return matches


if phase == "legacy":
    db.executescript("""
      create table proof_start_jobs(uuid text, command text);
      create trigger proof_start_insert after insert on jobs when new.queue='operation-starts' begin
        insert into proof_start_jobs values(json_extract(new.payload,'$.uuid'),json_extract(new.payload,'$.data.command'));
      end;
    """)
    if candidate:
        db.executescript("""create table proof_swamp_dispatch(operation_id integer);
          create trigger proof_dispatch after insert on rust_firewall_starts begin
            insert into proof_swamp_dispatch values(new.operation_id); end;""")
    for args, logfile in [(["php", b/"wire.php", "listen", d], "wire.jsonl"),
                          (["php", "artisan", "queue:work", "database", "--queue=operations-prompt", "--sleep=1", "--tries=1"], "prompt.log")]:
        with (d/logfile).open("w") as stream, (d/"observer-errors.log").open("a") as errors:
            subprocess.Popen(gate(*args), stdout=stream, stderr=errors, stdin=subprocess.DEVNULL, start_new_session=True)
    until(lambda: (d/"wire.ready").is_file(), bool, "signed-order observer")
    case["before_report"] = read_report()
    actions = case["before_report"]["report"]["actions"]
    check("systemd.unit.ensure" in actions and "ufw.ensure_rule" not in actions, actions)
    case["before_traffic"] = traffic()
    check(case["before_traffic"] == ["000", 28], case["before_traffic"])
    if timing == "queued":
        signal_queue(signal.SIGSTOP)
    op = case["allow"] = write("allow")
    if timing == "bound":
        case["legacy_run"] = settle_legacy(op)
    case["before_gain"] = {"poll": poll(op), "state": state(op), "start_jobs": until(lambda: starts(op), lambda j: len(j)==1, "original start job")}
    if timing == "queued":
        check(case["before_gain"]["poll"]["status"] == "queued" and not state(op).get("swamp_run_id"), case["before_gain"])
    if candidate:
        check(state(op)["swamp_start"]["owner"] == "swamp", state(op))
    print("host-only admission verified", op)
elif phase == "upgrade":
    op = case["allow"]
    case["after_report"] = until(read_report, lambda r: "ufw.ensure_rule" in r["report"]["actions"], "new executor capability")
    before = set(case["before_report"]["report"]["actions"])
    after = set(case["after_report"]["report"]["actions"])
    check(before < after and "ufw.ensure_rule" in after-before, sorted(after-before))
    case["added_actions"] = sorted(after-before)
    prior = state(op)
    check(write("allow") == op and state(op) == prior and starts(op) == case["before_gain"]["start_jobs"], "replay changed admission")
    case["after_gain_replay"] = {"poll": poll(op), "state": prior, "start_jobs": starts(op)}
    if timing == "queued":
        signal_queue(signal.SIGCONT)
        if candidate:
            case["legacy_run"] = settle_legacy(op)
    final = until(lambda: poll(op), lambda p: p["status"] == "succeeded", "allow completion")
    bound = state(op)["swamp_run_id"]
    expected_native = candidate or timing == "bound"
    check(bound == (case.get("legacy_run") if expected_native else f"engine-{op}"), (bound, final))
    allow_orders = messages(op, "orbit.node.2.orders")
    check(len(allow_orders) == (0 if expected_native else 1), allow_orders)
    case["legacy_terminal"] = {"poll": final, "state": state(op), "orders":len(allow_orders), "run":bound, "traffic":traffic()}
    check(case["legacy_terminal"]["traffic"] == ["200", 0], case["legacy_terminal"])
    check(write("allow") == op and state(op)["swamp_run_id"] == bound, "terminal replay")
    print("report and replay verified", bound)
elif phase == "fresh":
    if candidate:
        # Keep the PHP operation-start queue stopped for the entire fresh write. The bus subscriber remains live.
        signal_queue(signal.SIGSTOP)
        subprocess.run([b/"control", d, b, "stop"], check=True)
    op = case["remove"] = write("remove")
    check(op != case["allow"], "fresh operation reused legacy id")
    marker = state(op)
    if candidate:
        check(marker["engine"]["owner"] == "rust" and marker["swamp_run_id"] == f"engine-{op}", marker)
        case["worker_down_poll"] = poll(op)
        check(case["worker_down_poll"]["status"] == "queued" and starts(op) == [] and not messages(op, "orbit.node.2.orders"), "Rust worker outage")
        subprocess.run([b/"control", d, b, "restart"], check=True)
    final = until(lambda: poll(op), lambda result: result["status"] == "succeeded", "fresh removal")
    check(write("remove") == op, "remove replay")
    engine = state(op)
    check(engine["swamp_run_id"] == f"engine-{op}" and engine["engine"].get("owner") == ("rust" if candidate else None), engine)
    step = rows("select name,node_id,action,target,status,sends,output from operation_engine_steps where operation_id=?", op)
    check(len(step)==1 and step[0]["name"]=="ensure-0" and step[0]["status"]=="done" and step[0]["sends"]==1, step)
    orders = messages(op, "orbit.node.2.orders")
    receipts = messages(op, "orbit.receipts.2")
    check(len(orders)==len(receipts)==1, (orders,receipts))
    payload, line = orders[0]["body"]["payload"], receipts[0]["body"]["line"]
    signs = [json.loads(row) for row in (d/"wire.jsonl").read_text().splitlines()]
    signed = [s for s in signs if json.loads(base64.b64decode(s["payload_b64"]))["operation"] == f"{op}:ensure-0"]
    check(len(signed)==1 and signed[0]["verified"] and signed[0]["changed_payload_rejected"], signed)
    check(json.loads(base64.b64decode(signed[0]["payload_b64"])) == payload, "observer payload differs")
    check(payload["nonce"] == orders[0]["msg_id"] == receipts[0]["msg_id"], "receipt nonce mismatch")
    check(payload["operation"] == line["operation"] == f"{op}:ensure-0" and payload["action"] == line["action"] == "ufw.ensure_rule", (payload,line))
    check(str(payload["target"])==str(line["target"])=="2" and payload["input"]["ensure"]=="absent" and payload["input"]["port"]=="8443", payload)
    check(line["status"]=="applied" and line["changes"]==2, line)
    listed = history("search")["results"]
    check([r["runId"] for r in listed] == ([case["legacy_run"]] if "legacy_run" in case else []), listed)
    all_jobs = starts(op)
    check(len(all_jobs) == (0 if candidate else 1), all_jobs)
    if candidate:
        check(rows("select operation_id from proof_swamp_dispatch")==[{"operation_id":case["allow"]}], "extra Swamp dispatch")
    check(rows("select id from firewall_rules where node_id=2 and port='8443'")==[], "rule remained")
    count = rows("select id,kind from operations where kind in ('firewall.allow','firewall.remove') order by id")
    check([r["id"] for r in count]==[case["allow"],op],count)
    trace = [json.loads(l.split(" ",1)[1]) for l in (d/"routing/rust.log").read_text().splitlines() if l.startswith("family-ingress ")]
    check(trace==([["POST","/api/v1"+p["path"],peer,202] for p in case["posts"]] if candidate else []),trace)
    result = {"poll":final, "owner_state":engine, "step":step, "wire":signed[0], "orders":orders, "receipts":receipts,
              "php_start_jobs":all_jobs, "swamp_history":listed, "fresh_swamp_runs":0, "traffic":traffic(), "operations":count, "ingress":trace}
    check(result["traffic"]==["000",28], result["traffic"])
    case["fresh"] = result
    print("signed removal verified", op, "applied", line["changes"])
file.write_text(json.dumps(case,indent=2)+"\n")

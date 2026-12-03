"""Run one keyed relocation and measure only fixture-owned state and sanitized wire metadata."""
import hashlib
import http.client
import json
import os
import re
import sqlite3
import subprocess
import sys
import time
from collections import Counter
from pathlib import Path
from uuid import UUID

bundle, base = map(Path, sys.argv[1:3])
owner = sys.argv[3]
db = sqlite3.connect(base / "gateway.sqlite")
db.row_factory = sqlite3.Row


def run(*args, timeout=6, cwd=None):
    return subprocess.check_output(args, timeout=timeout, cwd=cwd, stderr=subprocess.DEVNULL).decode().strip()


def request(path, body=None):
    connection = http.client.HTTPConnection("10.77.0.1", 18431, timeout=20)
    try:
        connection.request(
            "GET" if body is None else "POST",
            "/api/v1/" + path,
            body=None if body is None else json.dumps(body),
            headers={"Accept": "application/json", "Content-Type": "application/json",
                     "Idempotency-Key": "dedicated-ingress-move"},
        )
        response = connection.getresponse()
        payload = json.load(response)
        assert response.status == (200 if body is None else 202), (
            response.status, payload.get("error", {}).get("code")
        )
        return payload["data"]
    finally:
        connection.close()


def ssh(node, *args):
    return run("ssh", "-F", os.environ["SSH_CONFIG"], f"10.77.0.{node}", "sudo", "-n", *args)


def checkpoint(name):
    (base / "checkpoint").write_text(name + "\n")


def source_serves():
    try:
        return run("curl", "--noproxy", "*", "-fsS", "--max-time", "2", "http://10.77.0.2/") == "relocation source"
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
        return False


def dns_answer():
    return run("dig", "+short", "+time=1", "+tries=1", "@10.77.0.4", "gateway.orbit", "A")


def neighbors():
    return [tuple(row) for row in db.execute(
        "select id,node_id,role,cluster_id,status from node_roles where role!='ingress' order by id"
    )], list(map(tuple, db.execute("select id,domain,status from routes order by id"))), dns_answer(), ssh(
        4, "sha256sum", "/etc/dnsmasq.conf"
    )


def history(run_id):
    return json.loads(run("swamp", "workflow", "history", "get", run_id, "--server", "ws://127.0.0.1:9418",
                          "--token-file", str(base / "serve-driver.token"), "--json", timeout=15, cwd=base / "repo"))


def has_result(tree, name, status):
    if isinstance(tree, dict):
        if tree.get("name") == name and tree.get("status") == status:
            return True
        return any(has_result(item, name, status) for item in tree.values())
    if isinstance(tree, list):
        return any(has_result(item, name, status) for item in tree)
    return False


def executor_evidence(operation, plan):
    records = [json.loads(line) for line in (base / "wire.log").read_text().splitlines() if line.startswith("{")]
    orders, receipts = {}, {}
    reads = Counter()
    actions = {}
    for entry in records:
        body = entry["body"]
        wire = body["line"] if entry["sid"] == 2 else body
        if not str(wire.get("operation", "")).startswith(f"{operation}:"):
            continue
        name = wire["operation"].split(":", 1)[1]
        node = int(body["node"])
        assert int(wire["target"]) == node
        key = (node, name)
        assert actions.setdefault(key, wire["action"]) == wire["action"]
        if entry["sid"] == 2:
            assert wire["status"] in {"applied", "output"} and wire["repeat"] is False
            receipts[key] = entry["headers"]
        else:
            assert entry["signature_verified"]
            if entry["sid"] == 3:
                orders[key] = body["nonce"]
            else:
                reads[key] += 1
    if owner == "stock-php":
        assert not orders and not receipts and not reads
    else:
        assert orders.keys() == receipts.keys()
        assert all(nonce in receipts[key] for key, nonce in orders.items())
        read_actions = {"account.read", "file.read", "http.probe", "package.read", "systemd.unit.read", "ufw.rule.list"}
        mutations = {}
        expected_reads = Counter()
        for row in plan:
            assert row["status"] == "done"
            key = (row["node_id"], row["name"])
            if row["first_order_expires_ms"] is not None:
                mutations[key] = row["action"]
            elif row["node_id"] and row["action"] in read_actions:
                expected_reads[key] = 1
                assert actions.get(key) == row["action"]
        # The DNS compose step reads its predecessor records and catalog separately.
        expected_reads[(4, "relocation-dns-read")] = 2
        assert actions.get((4, "relocation-dns-read")) == "file.read"
        assert {key: actions[key] for key in orders} == mutations
        assert reads == expected_reads
        assert orders and reads
    return len(orders), len(receipts), reads.total()


checkpoint("fixture-predecessor")
assert source_serves()
assert dns_answer() == "10.77.0.1"
before = neighbors()
dns_invocation = ssh(4, "systemctl", "show", "-p", "InvocationID", "--value", "dnsmasq.service")
assert len(dns_invocation) == 32
assert "orbit:ingress-http" in ssh(2, "ufw", "status", "numbered")
path = "nodes/3/roles/ingress/relocate"
body = {"force": True}
db.executescript("""
    create table proof_hold_releases (operation_id integer, node_id integer, operation_status text);
    create trigger proof_hold_release after delete on route_publication_holds begin
        insert into proof_hold_releases
        select old.operation_id, old.node_id, status from operations where id=old.operation_id;
    end;
""")
checkpoint("relocation-admission")
started = time.monotonic()
accepted = request(path, body)
operation = accepted["id"]
row = db.execute("select input,state from operations where id=?", (operation,)).fetchone()
target = json.loads(row["input"])["intent"]["ingress"]
target_caddy, = [publication["after"]["caddy"] for publication in target["publications"]
                 if publication["node_id"] == 3 and publication["after"]["caddy"] is not None]
caddy_digest = hashlib.sha256(target_caddy["content"].encode()).hexdigest()
trust_digest = hashlib.sha256((base / "orbit/ca/root.pem").read_bytes()).hexdigest()
wanted_rules = {rule[-1] for rule in target["firewall"]["desired"]}
retired_rules = {rule[-1] for rule in target["firewall"]["remove"]}
if owner == "rust":
    engine = json.loads(row["state"]).get("engine", {})
    assert engine.get("owner") == "rust", "relocation was not bound to the Rust receipt plan"
    assert engine["receipt_plan"]["revision"] == "node.role_relocate.r1"
assert request(path, body)["id"] == operation
state = None
ready = None
dns_at = None
ready_before_dns = False
last_source = None
holds_seen = None
hold_through_withdrawal = False
source_gone = False
checkpoint("relocation-progress")
while time.monotonic() - started < 380:
    row = db.execute("select * from operations where id=?", (operation,)).fetchone()
    state = json.loads(row["state"])
    result = request(f"operations/{operation}")
    if result["status"] in {"succeeded", "failed", "cancelled", "interrupted"}:
        break
    holds = tuple(row[0] for row in db.execute(
        "select node_id from route_publication_holds where operation_id=? order by node_id", (operation,)
    ))
    assert holds == (2, 3, 4) and (holds_seen is None or holds_seen == holds)
    holds_seen = holds
    now = time.monotonic()
    if ready is None:
        try:
            rules = set(re.findall(r"# (orbit:[a-z-]+)$", ssh(3, "ufw", "status", "numbered"), re.MULTILINE))
            if wanted_rules <= rules and not retired_rules & rules:
                if (ssh(3, "systemctl", "is-active", "caddy.service") == "active"
                        and ssh(3, "sha256sum", "/etc/caddy/Caddyfile").split()[0] == caddy_digest
                        and ssh(3, "sha256sum", "/usr/local/share/ca-certificates/orbit-managed-root-ca.crt").split()[0] == trust_digest):
                    ready = now
        except subprocess.CalledProcessError:
            pass
    if dns_at is None:
        invocation = ssh(4, "systemctl", "show", "-p", "InvocationID", "--value", "dnsmasq.service")
        if invocation != dns_invocation and len(invocation) == 32:
            ready_before_dns = ready is not None and ready <= now
            assert dns_answer() == "10.77.0.1"
            dns_at = time.monotonic()
    if source_serves():
        assert not source_gone
        last_source = now
    else:
        source_gone = True
        hold_through_withdrawal = bool(holds)
    run("php", str(bundle / "seed.php"), "reconcile", str(base), timeout=20)
    time.sleep(.5)

checkpoint("relocation-terminal")
if result["status"] == "failed" and owner == "rust":
    details = db.execute(
        "select error_detail from operation_engine_steps where operation_id=? and status='failed'", (operation,)
    )
    for detail, in details:
        markers = re.findall(r"read-back|not loaded|still activating|Permission denied|Operation not permitted|"
                             r"Read-only file system|File exists|No such file or directory", detail or "")
        print(json.dumps({"engine_failure_indicators": markers}), file=sys.stderr)
    print(ssh(3, "systemctl", "show", "-p", "LoadState", "-p", "ActiveState", "-p", "SubState",
              "-p", "UnitFileState", "caddy.service"), file=sys.stderr)
assert result["status"] == "succeeded", (result["status"], result.get("error_code"))
assert ready_before_dns, "target readiness was not observed before DNS restarted"
assert dns_at is not None and last_source is not None and last_source - dns_at >= 30, "source grace not observed"
assert hold_through_withdrawal and not source_serves()
assert all(rule not in ssh(2, "ufw", "status", "numbered") for rule in ("orbit:ingress-http", "orbit:ingress-https"))
assert not list(db.execute("select 1 from route_publication_holds where operation_id=?", (operation,)))
releases = [tuple(row) for row in db.execute(
    "select node_id,operation_status from proof_hold_releases where operation_id=? order by node_id", (operation,)
)]
assert releases == [(node, "succeeded") for node in holds_seen]
assert set(map(tuple, db.execute("select node_id,status from node_roles where role='ingress'"))) == {(3, "active")}
assert neighbors() == before
assert request(path, body)["id"] == operation
assert db.execute("select count(*) from operations where kind='node.role_relocate'").fetchone()[0] == 1
normalized = {"node_id": 3, "source_node_id": 2, "role": "ingress", "relocated": True}
assert result["result"] == normalized
# Check the public result and the stored intent's secret references before emitting evidence.
assert "PRIVATE KEY" not in json.dumps(result) and "PRIVATE KEY" not in row["input"]
assert not json.loads(row["input"]).get("execution_secrets")
plan = list(db.execute("select * from operation_engine_steps where operation_id=?", (operation,)))
orders, receipts, reads = executor_evidence(operation, plan)
run_id = state["swamp_run_id"]
verdict = {
    "owner": owner, "status": "succeeded", "normalized_result": normalized,
    "signed_orders": orders, "signed_receipts": receipts, "signed_reads": reads,
    "secret_spill": False, "hold_through_withdrawal": True, "hold_released_after_settlement": True,
    "target_ready_before_dns": True, "source_served_through_grace": True, "source_cleanup_verified": True,
    "assignment_matches": True, "neighbors_unchanged": True, "replay_same_operation": True,
    "terminal_ms": int((time.monotonic() - started) * 1000),
    "source_seen_after_dns_ms": int((last_source - dns_at) * 1000),
    "held_node_count": len(holds_seen),
}
if owner == "stock-php":
    assert str(UUID(run_id)) == run_id
    native = history(run_id)
    assert not plan and has_result(native, "Confirm the move", "succeeded")
    verdict.update(native_run_id=run_id, native_job="confirm", native_step="Confirm the move", native_step_status="succeeded")
else:
    binding = state["engine"]["receipt_plan"]
    assert binding["revision"] == "node.role_relocate.r1" and state["engine"]["owner"] == "rust"
    verdict["manifest_verified"] = True
print(json.dumps(verdict))

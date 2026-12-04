"""Fixture-side assertions for the existing Swamp comparison runner."""

import argparse
import base64
from contextlib import closing
import grp
import hashlib
import http.client
import json
import os
from pathlib import Path
import pwd
import sqlite3
import ssl
import stat
import subprocess
import time
from urllib.parse import urlencode, urlsplit


CASE = "worker-known-hosts-first-pin-stable-worker"
KIND = "node.worker_known_hosts"
PLAN = "worker_known_hosts.first_pin.v1"
FILE = Path("/home/orbit/.ssh/known_hosts")
WRITERS = (KIND, "node.add")
STEPS = (("write-known-hosts", "file.ensure", "applied"), ("verify-known-hosts", "file.read", "output"))


def load(path):
    return json.loads(path.read_text())


def save(path, value):
    with path.open("x") as handle:
        json.dump(value, handle, indent=2)
        handle.write("\n")


def digest(content):
    return hashlib.sha256(content).hexdigest()


def observe_file():
    account = pwd.getpwnam("orbit")
    assert account.pw_dir == "/home/orbit" and os.geteuid() == account.pw_uid, "worker account"
    assert FILE.resolve(strict=True) == FILE and FILE.parent.is_dir(), "managed parent and file"
    assert FILE.parent.stat().st_uid == account.pw_uid, "managed parent owner"
    with os.fdopen(os.open(FILE, os.O_RDONLY | os.O_NOFOLLOW), "rb") as handle:
        identity = os.fstat(handle.fileno())
        content = handle.read()
    assert stat.S_ISREG(identity.st_mode) and identity.st_nlink == 1, "regular single-link file"
    assert (identity.st_uid, identity.st_gid) == (account.pw_uid, account.pw_gid), "worker file owner"
    return {
        "state": "present", "type": "file", "sha256": digest(content),
        "uid": identity.st_uid, "gid": identity.st_gid, "mode": f"{stat.S_IMODE(identity.st_mode):04o}",
    }, identity, content


def writers(db):
    return db.execute(
        "select coalesce(max(id), 0) from operations where kind in (?, ?)", WRITERS,
    ).fetchone()[0]


def pins(db):
    return [dict(row) for row in db.execute("""
        select id, name, wireguard_ip, ssh_host_key_type, ssh_host_key from nodes
        where nullif(wireguard_ip, '') is not null and nullif(ssh_host_key_type, '') is not null
            and nullif(ssh_host_key, '') is not null order by wireguard_ip
        """)]


def prepare(directory, fixture, db):
    qualification = fixture["qualification"]
    for fact in ("native_writers_settled", "exclusive_worker_and_repo", "matched_worker_namespaces",
                 "distinct_gateway_store", "stable_executor_report", "target_address_verified"):
        assert qualification[fact] is True, fact
    worker = db.execute("select * from nodes where id = ?", (fixture["worker_id"],)).fetchone()
    assert worker["status"] == "active" and worker["platform"] == "linux" and worker["user"] == "orbit"
    caller = db.execute("select id, wireguard_ip from nodes where id = ?", (fixture["caller_node_id"],)).fetchone()
    assert caller["wireguard_ip"] == fixture["caller_address"] and caller["id"] != fixture["pin_node_id"]
    roles = db.execute("select * from node_roles where node_id = ? and status = 'active'", (worker["id"],)).fetchall()
    (swamp,) = [row for row in roles if row["role"] == "swamp"]
    (host,) = [row for row in roles if row["id"] == fixture["host_role_id"] and row["role"] in ("app-dev", "vpn")]
    target = db.execute("select * from nodes where id = ?", (fixture["pin_node_id"],)).fetchone()
    assert target["wireguard_ip"] == fixture["pin"]["host"]
    assert all(target[key] is None for key in ("ssh_host_key_type", "ssh_host_key", "ssh_host_fingerprint"))
    assert not db.execute("select 1 from operations where kind in (?, ?) and status in ('queued','running','waiting')",
                          WRITERS).fetchone(), "active writer"
    metadata, identity, content = observe_file()
    assert metadata["mode"] == "0600", "previous file mode"
    assert [identity.st_dev, identity.st_ino] == qualification["worker_file_identity"], "preflight file identity"
    (directory / "before.known_hosts").write_bytes(content)
    save(directory / "before.json", {
        "metadata": metadata, "pins": pins(db), "mount_namespace": os.readlink("/proc/self/ns/mnt"),
    })
    save(directory / "scope.json", {
        "scope": PLAN, "pin_node_id": target["id"], "caller_node_id": fixture["caller_node_id"],
        "worker_id": worker["id"], "worker_ip": worker["wireguard_ip"], "worker_fingerprint": worker["ssh_host_fingerprint"],
        "swamp_role_id": swamp["id"], "host_role_id": host["id"], "writer_watermark": writers(db),
        "expires_ms": time.time_ns() // 1_000_000 + 300_000, "path": str(FILE), "account": "orbit",
        "group": grp.getgrgid(metadata["gid"]).gr_name, "uid": metadata["uid"], "gid": metadata["gid"],
        "file_identity_verified": True, "native_writers_settled": True, "exclusive_worker_and_repo": True,
        "previous_digest": metadata["sha256"], "signer_sha256": fixture["signer_sha256"],
    })


def request(fixture, path, body=None):
    url = urlsplit(fixture["https_ingress"])
    assert url.scheme == "https" and url.path in ("", "/") and not url.username
    tls = ssl.create_default_context(cafile=fixture["ca_file"])
    with closing(http.client.HTTPSConnection(url.hostname, url.port, timeout=10, context=tls,
                                             source_address=(fixture["caller_address"], 0))) as conn:
        conn.request("GET" if body is None else "POST", path,
                     body=None if body is None else json.dumps(body),
                     headers={"Accept": "application/json", "Content-Type": "application/json"})
        reply = conn.getresponse()
        envelope = json.load(reply)
        assert reply.status == 200 and envelope["meta"]["request_id"], (reply.status, path)
        return envelope["data"]


def exercise(directory, fixture, db):
    scope = load(directory / "scope.json")
    before = load(directory / "before.json")
    assert time.time_ns() // 1_000_000 + 10_000 < scope["expires_ms"], "scope expired"
    assert os.readlink("/proc/self/ns/mnt") == before["mount_namespace"], "worker namespace changed"
    assert writers(db) == scope["writer_watermark"] and pins(db) == before["pins"], "fixture changed since preflight"
    assert observe_file()[0] == before["metadata"], "predecessor changed since preflight"
    pin = fixture["pin"]
    node_path = f'/api/v1/nodes/{scope["pin_node_id"]}'
    assert request(fixture, node_path)["ssh_host_fingerprint"] is None
    listing = "/api/v1/operations?" + urlencode({"kind": KIND, "target_type": "node", "target_id": scope["worker_id"]})
    started = time.monotonic_ns()
    accepted = request(fixture, node_path + "/ssh-host-key", pin)
    admission_ms = (time.monotonic_ns() - started) // 1_000_000
    fingerprint = "SHA256:" + base64.b64encode(hashlib.sha256(base64.b64decode(pin["value"], validate=True)).digest()).decode().rstrip("=")
    assert accepted["id"] == scope["pin_node_id"] and accepted["ssh_host_fingerprint"] == fingerprint
    poll_count = 0
    end = time.monotonic() + 180
    while True:
        (operation,) = [row for row in request(fixture, listing) if row["id"] > scope["writer_watermark"]]
        result = request(fixture, f'/api/v1/operations/{operation["id"]}')
        poll_count += 1
        if result["status"] not in ("queued", "running", "waiting"):
            break
        assert time.monotonic() < end, "publication exceeded observation window"
        time.sleep(2)
    elapsed_ms = (time.monotonic_ns() - started) // 1_000_000
    expected_pins = [*before["pins"], {"id": accepted["id"], "name": accepted["name"], "wireguard_ip": pin["host"],
                                      "ssh_host_key_type": pin["type"], "ssh_host_key": pin["value"]}]
    expected_pins.sort(key=lambda row: row["wireguard_ip"])
    assert pins(db) == expected_pins, "unexpected pin membership"
    expected = "".join(f'{row["wireguard_ip"]} {row["ssh_host_key_type"]} {row["ssh_host_key"]}\n'
                       for row in expected_pins).encode()
    checksum = digest(expected)
    assert result["status"] == "succeeded", (result["status"], result["failed_step"], result["error_code"])
    assert result["result"] == {"known_hosts_ready": True, "digest": checksum}
    row = db.execute("select * from operations where id = ?", (operation["id"],)).fetchone()
    assert (row["operation_version"], row["triggered_by"], row["request_id"], row["idempotency_key"], row["lock_key"]) == (
        1, "node-pins", None, None, None,
    )
    assert json.loads(row["input"])["intent"] == {
        "control_node_id": scope["worker_id"], "known_hosts_content": expected.decode(), "digest": checksum,
    }
    after, _, observed = observe_file()
    assert observed == expected and after == {**before["metadata"], "sha256": checksum}
    (directory / "after.known_hosts").write_bytes(observed)
    subprocess.run([
        "ssh", "-F", "/dev/null", "-i", fixture["ssh_identity"], "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes",
        "-o", f"UserKnownHostsFile={FILE}", "-o", "GlobalKnownHostsFile=/dev/null", "-o", "StrictHostKeyChecking=yes",
        "-o", "HostKeyAlgorithms=ssh-ed25519", "-o", "UpdateHostKeys=no", "-o", "ConnectTimeout=5",
        "-l", fixture["target_user"], "--", pin["host"], "true",
    ], check=True, timeout=10, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    replay = request(fixture, node_path + "/ssh-host-key", pin)
    assert replay == accepted and writers(db) == operation["id"] and observe_file()[2] == observed, "first-pin replay"
    state = json.loads(row["state"])
    if fixture["leg"] == "rust":
        assert state["engine"]["owner"] == "rust" and state["engine"]["start_pending"] is False
        assert state["swamp_run_id"] == f'engine-{row["id"]}' and "swamp_start" not in state
    else:
        assert state["swamp_start"]["workflow"] == "operation-node-worker-known-hosts"
    save(directory / "result.json", {
        "case": CASE, "leg": fixture["leg"], "fixture_id": fixture["fixture_id"], "operation": row["id"], "run": state["swamp_run_id"],
        "admission_ms": admission_ms, "first_terminal_ms": elapsed_ms, "polls": poll_count, "metadata": after,
        "membership": [[pin["name"], pin["ssh_host_key_type"]] for pin in expected_pins],
    })


def compare(stock, candidate):
    results = [load(path / "result.json") for path in (stock, candidate)]
    assert [result["leg"] for result in results] == ["php", "rust"] and results[0]["membership"] == results[1]["membership"]
    assert all(result["case"] == CASE and result["fixture_id"] for result in results)
    assert results[0]["fixture_id"] != results[1]["fixture_id"], "separate disposable fixtures"
    for path, result in zip((stock, candidate), results, strict=True):
        evidence = load(path / "wire.json")
        scope = load(path / "scope.json")
        run = evidence["product_swamp"]
        if result["leg"] == "php":
            assert run["starts"] == 1 and run["cancels"] == 0 and run["run_id"] == result["run"]
            assert run["completed_steps"] == ["Write known hosts"] and evidence["orders"] == evidence["receipts"] == []
            continue
        assert (run["starts"], run["history_reads"], run["cancels"]) == (0, 0, 0)
        orders, receipts = evidence["orders"], evidence["receipts"]
        assert len(orders) == len(receipts) == 2
        worker = str(scope["worker_id"])
        for order, receipt, (name, action, status) in zip(orders, receipts, STEPS, strict=True):
            step = f'{result["operation"]}:{name}'
            assert order["signature_verified"] is True and order["subject"] == f"orbit.node.{worker}.orders"
            assert receipt["subject"] == f"orbit.receipts.{worker}" and receipt["nonce"] == order["body"]["nonce"]
            line = receipt["body"]["line"]
            assert str(order["body"]["node"]) == str(receipt["body"]["node"]) == worker and line["repeat"] is False
            assert (line["operation"], line["action"], str(line["target"]), line["status"]) == (step, action, worker, status)
            assert (order["body"]["operation"], order["body"]["action"], str(order["body"]["target"])) == (step, action, worker)
        assert orders[0]["body"]["input"] == {
            "state": "file", "path": str(FILE), "owner": {"user": "orbit", "group": scope["group"], "mode": "0600"},
            "from_sha256": scope["previous_digest"], "content": {"blob": {"sha256": result["metadata"]["sha256"]}},
        }
        assert orders[1]["body"]["input"] == {"path": str(FILE)}
        assert json.loads(receipts[1]["body"]["line"]["stdout"]) == result["metadata"]
        assert orders[0]["observed_seq"] < receipts[0]["observed_seq"] < orders[1]["observed_seq"] < receipts[1]["observed_seq"]
    print(json.dumps(results))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", choices=("prepare", "exercise", "compare"))
    parser.add_argument("directory", type=Path)
    parser.add_argument("candidate", type=Path, nargs="?")
    args = parser.parse_args()
    os.umask(0o077)
    if args.phase == "compare":
        if args.candidate is None:
            parser.error("compare requires the PHP and Rust evidence directories")
        compare(args.directory, args.candidate)
        return
    assert args.directory.stat().st_mode & 0o077 == 0, "private fixture evidence directory"
    fixture = load(args.directory / "fixture.json")
    assert fixture["case"] == CASE and fixture["leg"] in ("php", "rust")
    db = sqlite3.connect(Path(fixture["database"]).resolve(strict=True).as_uri() + "?mode=ro", uri=True)
    db.row_factory = sqlite3.Row
    try:
        phase = prepare if args.phase == "prepare" else exercise
        phase(args.directory, fixture, db)
    finally:
        db.close()


if __name__ == "__main__":
    main()

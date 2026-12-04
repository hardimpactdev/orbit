import hashlib, http.client, json, os, sqlite3, ssl, stat, subprocess, sys, time
from contextlib import closing
from pathlib import Path
from uuid import UUID

base = Path(sys.argv[1])
owner = sys.argv[2]
ctx = ssl.create_default_context(cafile=str(base / "cert.pem"))
def request(path, data=None):
    with closing(http.client.HTTPSConnection("127.0.0.2", 18443, context=ctx, timeout=5)) as conn:
        conn.request("GET" if data is None else "POST", "/api/v1/" + path,
                     body=None if data is None else json.dumps(data),
                     headers={"Accept": "application/json", "Content-Type": "application/json"})
        response = conn.getresponse()
        obj = json.load(response)
        assert response.status == 200 and obj["meta"]["request_id"], (response.status, obj.get("error", {}).get("code"))
        return obj["data"]

kind, value, *_ = (base / "host.pub").read_text().split()
pin = {"host": "127.0.0.3", "type": kind, "value": value}
worker_file = Path("/home/orbit/.ssh/known_hosts")
worker_kind, worker_key, *_ = (base / "worker-host.pub").read_text().split()
predecessor = f"127.0.0.1 {worker_kind} {worker_key}\n".encode()
assert worker_file.read_bytes() == predecessor
before = worker_file.stat()
store = base / "orbit/ssh/known_hosts"
assert not store.samefile(worker_file)
assert request("nodes/2")["ssh_host_fingerprint"] is None
started = time.monotonic()
accepted = request("nodes/2/ssh-host-key", pin)
with sqlite3.connect(base / "gateway.sqlite") as db:
    db.row_factory = sqlite3.Row
    for _ in range(25):
        row = db.execute("select * from operations where kind='node.worker_known_hosts'").fetchone()
        if row and json.loads(row["state"]).get("swamp_run_id"):
            break
        time.sleep(1)
    assert row and json.loads(row["state"]).get("swamp_run_id"), (row["status"],row["error_code"]) if row else "missing operation"
    run_id = json.loads(row["state"])["swamp_run_id"]
    if owner == "rust":
        assert run_id == f"engine-{row['id']}"
        assert json.loads(row["state"])["engine"]["owner"] == "rust"
    else:
        UUID(run_id)
        assert json.loads(row["state"])["swamp_start"]["workflow"] == "operation-node-worker-known-hosts"
    for _ in range(25):
        if owner == "stock-php":
            subprocess.run(["php", str(base / "seed.php"), "reconcile"], check=True,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        result = request(f"operations/{row['id']}")
        if result["status"] in {"succeeded", "failed", "cancelled"}:
            break
        time.sleep(1)
    expected = predecessor + f"{pin['host']} {kind} {value}\n".encode()
    assert json.loads(row["input"])["intent"]["known_hosts_content"].encode() == expected
    assert result["status"] == "succeeded", (result["status"], result["error_code"])
    assert result["result"] == {"known_hosts_ready": True, "digest": hashlib.sha256(expected).hexdigest()}
    assert worker_file.read_bytes() == expected
    metadata = worker_file.stat()
    assert stat.S_IMODE(metadata.st_mode) == 0o600 and metadata.st_nlink == 1
    assert (metadata.st_uid, metadata.st_gid) == (os.getuid(), os.getgid())
    assert not store.samefile(worker_file)
    assert (before.st_uid, before.st_gid, before.st_mode) == (metadata.st_uid, metadata.st_gid, metadata.st_mode)
    assert request("nodes/2/ssh-host-key", pin) == accepted
    assert db.execute("select count(*) from operations where kind='node.worker_known_hosts'").fetchone()[0] == 1
    subprocess.run(["ssh","-F","/dev/null","-i",str(base / "id"),"-o","IdentitiesOnly=yes","-o","BatchMode=yes",
                    "-o",f"UserKnownHostsFile={worker_file}","-o","GlobalKnownHostsFile=/dev/null","-o","StrictHostKeyChecking=yes",
                    "-o","HostKeyAlgorithms=ssh-ed25519","-o","UpdateHostKeys=no","-o","ConnectTimeout=3","orbit@127.0.0.3","true"],
                   check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    records = [json.loads(line) for line in (base / "wire.log").read_text().splitlines() if line.startswith("{")]
    orders, receipts = [], []
    for index, event in enumerate(records):
        if event["sid"] == 3:
            orders.append((index, event))
        if event["sid"] == 2:
            receipts.append((index, event))
    native_steps = []
    if owner == "rust":
        assert len(orders) == len(receipts) == 2, (len(orders), len(receipts))
        assert orders[0][0] < receipts[0][0] < orders[1][0] < receipts[1][0]
        scope = json.loads((base / "scope.json").read_text())
        for (_, order), (_, receipt), step, action in zip(
            orders, receipts, ["write-known-hosts", "verify-known-hosts"], ["file.ensure", "file.read"], strict=True
        ):
            assert order["signature_verified"]
            assert order["subject"] == "orbit.node.1.orders" and receipt["subject"] == "orbit.receipts.1"
            body, line = order["body"], receipt["body"]["line"]
            assert body["action"] == line["action"] == action
            assert body["operation"] == line["operation"] == f"{row['id']}:{step}"
            assert str(body["node"]) == str(receipt["body"]["node"]) == str(line["target"]) == str(body["target"]) == "1"
            assert body["nonce"] in receipt["headers"] and line["repeat"] is False
        write, verify = [event["body"] for _, event in orders]
        assert write["input"] == {
            "state": "file", "path": str(worker_file),
            "owner": {"user": "orbit", "group": "orbit", "mode": "0600"},
            "from_sha256": scope["previous_digest"], "content": {"blob": {"sha256": result["result"]["digest"]}},
        }
        assert verify["input"] == {"path": str(worker_file)}
        assert receipts[0][1]["body"]["line"]["status"] == "applied"
        read = receipts[1][1]["body"]["line"]
        assert read["status"] == "output"
        assert json.loads(read["stdout"]) == {
            "state": "present", "type": "file", "sha256": result["result"]["digest"],
            "uid": metadata.st_uid, "gid": metadata.st_gid, "mode": "0600",
        }
        # The private TLS front is only used by Gateway. The worker and readiness checks use the serve loopback.
        assert not any('"request":' in line for line in (base / "caddy.log").read_text().splitlines())
    else:
        assert orders == receipts == []
        history = subprocess.run(
            ["swamp", "workflow", "history", "get", run_id, "--server", "ws://127.0.0.1:9418",
             "--token-file", str(base / "user-read.token"), "--json"],
            check=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        )
        assert "Write known hosts" in str(json.loads(history.stdout))
        native_steps = ["Write known hosts"]
    print(json.dumps({
        "owner": owner, "status": result["status"], "http_status": 200,
        "result": result["result"], "expected_digest": hashlib.sha256(expected).hexdigest(),
        "native_run_id": run_id if native_steps else None,
        "native_steps": native_steps, "native_steps_succeeded": bool(native_steps),
        "native_job": "known_hosts" if native_steps else None,
        "replay_same_operation": True, "snapshot_matches": True, "worker_file_matches": True,
        "fresh_pinned_login": True, "signed_orders": len(orders), "signed_receipts": len(receipts),
        "terminal_ms": int((time.monotonic() - started) * 1000),
    }))

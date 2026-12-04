import base64, hashlib, json, os, sqlite3, sys, time
from pathlib import Path

base = Path(sys.argv[1])
with sqlite3.connect(base / "gateway.sqlite") as db:
    host_id, = db.execute("select id from node_roles where role='vpn'").fetchone()
    swamp_id, = db.execute("select id from node_roles where role='swamp'").fetchone()
    assert db.execute("select count(*) from operations").fetchone()[0] == 0
    worker_fingerprint, = db.execute("select ssh_host_fingerprint from nodes where id=1").fetchone()
store = (base / "gateway.sqlite").stat()
plans = json.loads((base / "plans.json").read_text())
assert "worker_known_hosts.first_pin.v1" in plans["plans"]
assert plans["store"] == {"device": store.st_dev, "inode": store.st_ino}
path = Path("/home/orbit/.ssh/known_hosts")
info = path.stat()
assert (info.st_uid, info.st_gid, info.st_mode & 0o777, info.st_nlink) == (os.getuid(), os.getgid(), 0o600, 1)
assert os.stat(base / "ssh/known_hosts").st_ino == info.st_ino
scope = {
    "scope": "worker_known_hosts.first_pin.v1", "pin_node_id": 2, "caller_node_id": 1,
    "worker_id": 1, "worker_ip": "127.0.0.1", "worker_fingerprint": worker_fingerprint,
    "swamp_role_id": swamp_id, "host_role_id": host_id, "writer_watermark": 0,
    "expires_ms": time.time_ns() // 1_000_000 + 295_000,
    "path": str(path), "account": "orbit", "group": "orbit", "uid": info.st_uid, "gid": info.st_gid,
    "file_identity_verified": True, "exclusive_worker_and_repo": True, "native_writers_settled": True,
    "previous_digest": hashlib.sha256(path.read_bytes()).hexdigest(),
    "signer_sha256": hashlib.sha256(base64.b64decode((base / "keys/gateway.pub").read_text())).hexdigest(),
}
(base / "scope.json").write_text(json.dumps(scope))

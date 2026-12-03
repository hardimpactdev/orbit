"""Verify close-only descriptor ownership and rollback under a real SQLite contender."""
import array
import fcntl
import json
import os
import socket
import sqlite3
import time
from pathlib import Path

db_path = Path(os.environ["DB_DATABASE"])
stat = db_path.stat()
lock_root = Path(os.environ["ORBIT_HOME"]) / "locks/cluster-router"
lock_root.mkdir(mode=0o700, parents=True, exist_ok=True)
lock = lock_root / "cluster-1.lock"
lock.touch(mode=0o600)
prepare = {
    "assignment_id": 4,
    "cluster_id": 1,
    "fingerprint": "0" * 64,
    "key": "reservation-probe",
    "request_id": "f36336a8-2e96-41da-be23-7ad0114b59f6",
    "store": {"device": str(stat.st_dev), "inode": str(stat.st_ino)},
}

with socket.socket(socket.AF_UNIX) as transport:
    transport.settimeout(4)
    transport.connect(os.environ["ORBIT_RUST_CLUSTER_ROUTER_UNSET_SOCKET"])
    with lock.open("r+") as writer:
        fcntl.flock(writer, fcntl.LOCK_EX | fcntl.LOCK_NB)
        assert transport.sendmsg([b"L"], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [writer.fileno()]))]) == 1
        transport.sendall(json.dumps(prepare).encode() + b"\n")
        with transport.makefile("rb") as replies:
            assert json.loads(replies.readline()) == {"outcome": "ready"}

    with lock.open("r+") as contender, sqlite3.connect(db_path, timeout=0) as db:
        try:
            fcntl.flock(contender, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            pass
        else:
            raise AssertionError("Transferred flock was released before the transaction settled")

        assert db.execute("SELECT id FROM node_roles WHERE id=4").fetchone() == (4,)
        try:
            db.execute("BEGIN IMMEDIATE")
        except sqlite3.OperationalError as error:
            assert error.sqlite_errorcode == sqlite3.SQLITE_BUSY
        else:
            raise AssertionError("A competing writer obtained the reservation")

        transport.shutdown(socket.SHUT_RDWR)
        deadline = time.monotonic() + 2
        while True:
            try:
                fcntl.flock(contender, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                assert time.monotonic() < deadline
                time.sleep(0.01)
        db.execute("BEGIN IMMEDIATE")
        assert db.execute("SELECT count(*) FROM operations").fetchone() == (0,)
        assert db.execute("SELECT id FROM node_roles WHERE id=4").fetchone() == (4,)
        db.rollback()

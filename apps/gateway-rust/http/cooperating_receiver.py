#!/usr/bin/env python3
"""A cooperating, restartable webhook receiver for the recovery probe (the default spike receiver, webhook.py, is left
as it is). Per request, in order:

1. Validate the Orbit HMAC signature over "<timestamp>.<body>"; an invalid one is answered 401 and nothing is recorded.
2. Require the signed body to be a JSON object whose `request_id` is a UUID (the signed origin); anything else is
   answered 400 (`malformed`) and nothing is recorded.
3. On the request's own SQLite connection, in one IMMEDIATE transaction: record the downstream effect for that origin
   with the body's fingerprint, unless one exists. A repeat with the same fingerprint is acknowledged (200) without a
   new effect; a repeat with a different fingerprint is answered 409 and the stored receipt is never reused for it.

The fingerprint is the SHA-256 of the exact body bytes, not of a canonical JSON form: the same alert re-encoded with
other key order or whitespace counts as a different body (409). The senders here encode deterministically.

Every HTTP request is logged as one JSON line (serialized across threads) with its classification, so requests and
effects count separately.

    cooperating_receiver.py <port> <secret> <db> <log>
"""
import hashlib
import hmac
import json
import re
import sqlite3
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port, secret, db_path, log_path = int(sys.argv[1]), sys.argv[2].encode(), sys.argv[3], sys.argv[4]
UUID = re.compile(r"\A[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\Z", re.I)
setup = sqlite3.connect(db_path)
setup.execute("pragma journal_mode = wal")
setup.execute("create table if not exists effects (request_id text primary key, body_sha text not null, first_at real not null,"
              " repeats integer not null default 0, conflicts integer not null default 0)")
setup.commit()
setup.close()
log = open(log_path, "a", buffering=1)
log_lock = threading.Lock()


def record(rid, sha):
    """One connection and one IMMEDIATE transaction per request: the effect, a repeat, or a conflict."""
    db = sqlite3.connect(db_path, isolation_level=None, timeout=10)
    try:
        db.execute("begin immediate")
        row = db.execute("select body_sha from effects where request_id = ?", (rid,)).fetchone()
        if row is None:
            db.execute("insert into effects (request_id, body_sha, first_at) values (?, ?, ?)", (rid, sha, time.time()))
            result = (200, "effect-created")
        elif row[0] == sha:
            db.execute("update effects set repeats = repeats + 1 where request_id = ?", (rid,))
            result = (200, "repeat-same-body")
        else:
            db.execute("update effects set conflicts = conflicts + 1 where request_id = ?", (rid,))
            result = (409, "conflict-changed-body")
        db.execute("commit")
        return result
    except Exception:
        if db.in_transaction:
            db.execute("rollback")
        raise
    finally:
        db.close()


class Receiver(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        ts = self.headers.get("X-Orbit-Timestamp", "")
        sig = self.headers.get("X-Orbit-Signature", "")
        want = "sha256=" + hmac.new(secret, ts.encode() + b"." + body, hashlib.sha256).hexdigest()
        sha = hashlib.sha256(body).hexdigest()
        rid, status, kind = None, 401, "bad-signature"
        if hmac.compare_digest(sig, want):
            try:
                parsed = json.loads(body)
            except ValueError:
                parsed = None
            candidate = parsed.get("request_id") if isinstance(parsed, dict) else None
            if not isinstance(candidate, str) or not UUID.match(candidate):
                status, kind = 400, "malformed"
            else:
                rid = candidate
                try:
                    status, kind = record(rid, sha)
                except Exception as e:  # noqa: BLE001 - a controlled 500, logged, nothing half-recorded
                    status, kind = 500, f"error: {e.__class__.__name__}"
        with log_lock:
            log.write(json.dumps({"at": time.time(), "request_id": rid, "served": status, "kind": kind, "body_sha": sha,
                                  "ua": self.headers.get("User-Agent")}) + "\n")
        self.send_response(status)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, *args):
        pass


ThreadingHTTPServer(("127.0.0.1", port), Receiver).serve_forever()

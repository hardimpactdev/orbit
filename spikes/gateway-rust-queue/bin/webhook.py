#!/usr/bin/env python3
"""Spike webhook receiver: verifies the Orbit HMAC signature and logs one JSON line per delivery.

    webhook.py <port> <secret> <log> [--delay SECONDS] [--status CODE] [--fail-operation ID] [--hold-operation ID --hold-file PATH]

--fail-operation answers 503 to the first delivery of each request id whose payload has that operation_id, and 200
(or --status) to any later delivery of it, so a retry would be visible. Each log line records the status served.
--hold-operation logs the request on arrival, then holds its response until --hold-file exists (at most 30 s).
"""
import hashlib
import hmac
import json
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port, secret, log_path = int(sys.argv[1]), sys.argv[2].encode(), sys.argv[3]
delay = float(sys.argv[sys.argv.index("--delay") + 1]) if "--delay" in sys.argv else 0.0
status = int(sys.argv[sys.argv.index("--status") + 1]) if "--status" in sys.argv else 200
fail_operation = int(sys.argv[sys.argv.index("--fail-operation") + 1]) if "--fail-operation" in sys.argv else None
failed_once = set()
hold_operation = int(sys.argv[sys.argv.index("--hold-operation") + 1]) if "--hold-operation" in sys.argv else None
hold_file = sys.argv[sys.argv.index("--hold-file") + 1] if "--hold-file" in sys.argv else None
log = open(log_path, "a", buffering=1)


class Hook(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        ts = self.headers.get("X-Orbit-Timestamp", "")
        sig = self.headers.get("X-Orbit-Signature", "")
        want = "sha256=" + hmac.new(secret, ts.encode() + b"." + body, hashlib.sha256).hexdigest()
        ok = hmac.compare_digest(sig, want)
        try:
            payload = json.loads(body)
        except ValueError:
            payload = {}
        served = status if ok else 401
        rid = payload.get("request_id")
        if ok and fail_operation is not None and payload.get("operation_id") == fail_operation and rid not in failed_once:
            failed_once.add(rid)
            served = 503
        log.write(json.dumps({"at": time.time(), "sig_ok": ok, "request_id": rid, "operation_id": payload.get("operation_id"),
                              "served": served, "ua": self.headers.get("User-Agent"), "body_sha": hashlib.sha256(body).hexdigest()}) + "\n")
        if delay:
            time.sleep(delay)
        if ok and hold_operation is not None and payload.get("operation_id") == hold_operation and hold_file:
            import os
            end = time.time() + 30
            while time.time() < end and not os.path.exists(hold_file):
                time.sleep(0.01)
        self.send_response(served)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, *args):
        pass


ThreadingHTTPServer(("127.0.0.1", port), Hook).serve_forever()

#!/usr/bin/env python3
"""Spike webhook receiver: verifies the Orbit HMAC signature and logs one JSON line per delivery.

    webhook.py <port> <secret> <log> [--delay SECONDS] [--status CODE]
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
        log.write(json.dumps({"at": time.time(), "sig_ok": ok, "request_id": payload.get("request_id"),
                              "ua": self.headers.get("User-Agent"), "body_sha": hashlib.sha256(body).hexdigest()}) + "\n")
        if delay:
            time.sleep(delay)
        self.send_response(status if ok else 401)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, *args):
        pass


ThreadingHTTPServer(("127.0.0.1", port), Hook).serve_forever()

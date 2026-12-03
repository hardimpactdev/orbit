#!/usr/bin/env python3
"""The three GitHub App responses used by the private Clone fixture."""

import base64
import hmac
import json
import re
import sys
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit


def main():
    directory = Path(sys.argv[1])
    fixture = sys.argv[2]
    if not re.fullmatch(r"p1-[a-f0-9]{16}", fixture):
        raise SystemExit("invalid fixture label")
    if directory != Path(f"/var/tmp/mig-clone-{fixture}"):
        raise SystemExit("invalid fixture directory")
    token = (directory / "keys/git-token").read_text().strip()
    if not re.fullmatch(r"[a-z0-9]{48}", token):
        raise SystemExit("invalid disposable token")
    name = f"orbit-proof/{fixture}"
    permissions = {"contents": "read"}
    installation = 42

    class GitHub(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def respond(self, status, value):
            data = json.dumps(value, separators=(",", ":")).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def app_request(self):
            value = self.headers.get("Authorization", "")
            if not value.startswith("Bearer "):
                return False
            jwt = value.removeprefix("Bearer ").split(".")
            if len(jwt) != 3:
                return False
            try:
                payload = json.loads(base64.urlsafe_b64decode(jwt[1] + "==="))
            except (ValueError, TypeError):
                return False
            return str(payload.get("iss")) == "7"

        def do_GET(self):
            path = urlsplit(self.path).path
            if path == f"/repos/{name}/installation" and self.app_request():
                self.respond(200, {"id": installation})
                return
            auth = self.headers.get("Authorization", "")
            if path == "/installation/repositories" and hmac.compare_digest(auth, f"Bearer {token}"):
                self.respond(200, {"total_count": 1, "repositories": [{"full_name": name}]})
                return
            self.respond(404, {"message": "Unknown fixture scope"})

        def do_POST(self):
            if self.path != f"/app/installations/{installation}/access_tokens" or not self.app_request():
                self.respond(404, {"message": "Unknown fixture scope"})
                return
            try:
                length = int(self.headers.get("Content-Length", "0"))
                if not 0 < length < 4096:
                    raise ValueError
                request = json.loads(self.rfile.read(length))
            except ValueError:
                self.respond(400, {"message": "Invalid fixture request"})
                return
            if request != {"repositories": [fixture], "permissions": permissions}:
                self.respond(422, {"message": "Unexpected repository or permissions"})
                return
            expires = datetime.now(timezone.utc) + timedelta(minutes=10)
            self.respond(201, {
                "token": token,
                "expires_at": expires.strftime("%Y-%m-%dT%H:%M:%SZ"),
                "permissions": permissions,
            })

        def do_DELETE(self):
            auth = self.headers.get("Authorization", "")
            if self.path == "/installation/token" and hmac.compare_digest(auth, f"Bearer {token}"):
                self.send_response(204)
                self.end_headers()
                return
            self.respond(404, {"message": "Unknown fixture scope"})

    with ThreadingHTTPServer(("127.0.0.1", 18433), GitHub) as server:
        server.serve_forever()


if __name__ == "__main__":
    main()

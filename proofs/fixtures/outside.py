"""The services a Hub uses outside its fleet, for one disposable proof world.

It runs inside the gateway guest and answers three addresses:

- 127.0.0.1:8099, GitHub's REST API for one App and one repository with published builds;
- 127.0.0.1:8446, two S3 buckets over TLS, `orbit-releases` in bucket/ and `proof-documents` in documents/, which
  check every request's Signature Version 4 in full and answer 503 to each method named in the file `refuse`;
- 0.0.0.0:8445, the TLS front of the Hub itself, which names the calling peer.

Only what stands outside Orbit is imitated. Every Hub and Agent in the world is real.

usage: outside.py DIR
DIR holds host.crt and host.key, the buckets' folders with their objects, and state.json:
{"commits": [{"sha", "parents": [{"sha"}]}], "assets": {name: path}, "hub": "http://IP:8080"}
state.json is read again for every request, so a proof can publish more builds later.
"""

import calendar
import hashlib
import hmac
import http.client
import http.server
import json
import os
import re
import socket
import ssl
import sys
import threading
import time
from email.utils import formatdate
from pathlib import Path
from urllib.parse import parse_qs, parse_qsl, quote, unquote, urlsplit
from xml.sax.saxutils import escape

ROOT = Path(sys.argv[1] if len(sys.argv) > 1 else ".")
REPOSITORY = "/repos/hardimpactdev/orbit"
CHUNK = 1024 * 1024
BUCKETS = {"orbit-releases": "bucket", "proof-documents": "documents"}
# A synthetic key pair. Only a client that was given both can sign a request.
ACCESS_KEY = "proof-access"
SECRET_KEY = "proof-storage-value"
CREDENTIAL = re.compile(r"AWS4-HMAC-SHA256 Credential=([^/,]+)/(\d{8})/([^/,]+)/s3/aws4_request, ?"
                        r"SignedHeaders=([a-z0-9;-]+), ?Signature=([0-9a-f]{64})")


def signature(method, path, query, headers, body_sha256, scope, names):
    """The Signature Version 4 a request with these parts must carry. `path` is still percent-encoded."""
    day, region = scope
    pairs = sorted((quote(k, safe="-_.~"), quote(v, safe="-_.~")) for k, v in parse_qsl(query, keep_blank_values=True))
    canonical = "\n".join([
        method, path, "&".join(f"{k}={v}" for k, v in pairs),
        *(f"{name}:{' '.join((headers.get(name) or '').split())}" for name in names), "", ";".join(names), body_sha256,
    ])
    text = "\n".join(["AWS4-HMAC-SHA256", headers.get("x-amz-date") or "", f"{day}/{region}/s3/aws4_request",
                      hashlib.sha256(canonical.encode()).hexdigest()])
    key = ("AWS4" + SECRET_KEY).encode()
    for part in (day, region, "s3", "aws4_request"):
        key = hmac.new(key, part.encode(), hashlib.sha256).digest()
    return hmac.new(key, text.encode(), hashlib.sha256).hexdigest()


def signed(method, target, headers, body, now=None):
    """Whether this very request, body included, was signed with the key pair in the last quarter of an hour."""
    found = CREDENTIAL.fullmatch(headers.get("Authorization") or "")
    if not found or found[1] != ACCESS_KEY:
        return False
    names = found[4].split(";")
    digest = hashlib.sha256(body).hexdigest()
    if headers.get("x-amz-content-sha256") != digest or not {"host", "x-amz-content-sha256", "x-amz-date"} <= set(names):
        return False
    try:
        at = calendar.timegm(time.strptime(headers.get("x-amz-date") or "", "%Y%m%dT%H%M%SZ"))
    except ValueError:
        return False
    if abs((now or time.time()) - at) > 900:
        return False
    url = urlsplit(target)
    return hmac.compare_digest(signature(method, url.path, url.query, headers, digest, (found[2], found[3]), names), found[5])


def state():
    return json.loads((ROOT / "state.json").read_text())


def stamp(seconds):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(seconds))


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        pass

    def reply(self, status, body=b"", kind="application/json"):
        if not isinstance(body, bytes):
            body = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def record(self, name):
        # Method and path only. Neither tokens nor signatures belong in evidence.
        line = f"{name} {self.command} {urlsplit(self.path).path}\n"
        with open(ROOT / "requests", "a", encoding="utf-8") as log:
            log.write(line)


class GitHub(Handler):
    def assets(self):
        return [
            {"id": number, "name": name, "state": "uploaded", "size": os.path.getsize(path), "path": path}
            for number, (name, path) in enumerate(sorted(state()["assets"].items()), 1)
        ]

    def do_POST(self):
        self.record("github")
        asked = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
        if self.path != "/app/installations/5/access_tokens":
            return self.reply(404, {})
        self.reply(201, {
            "token": "proof-installation",
            "expires_at": stamp(time.time() + 3300),
            "permissions": asked.get("permissions", {}),
        })

    def do_GET(self):
        self.record("github")
        if not self.headers.get("Authorization", "").startswith("Bearer "):
            return self.reply(401, {})
        url = urlsplit(self.path)
        if url.path == "/app":
            return self.reply(200, {
                "id": 77, "slug": "orbit-proof", "name": "Orbit Proof",
                "owner": {"login": "proof", "type": "Organization"},
                "html_url": "https://github.com/apps/orbit-proof", "events": [],
            })
        if not url.path.startswith(REPOSITORY + "/"):
            return self.reply(404, {})
        path = url.path[len(REPOSITORY):]
        commits = state()["commits"]
        if path == "/installation":
            return self.reply(200, {"id": 5, "app_id": 77, "app_slug": "orbit-proof", "suspended_at": None})
        if path == "/releases/tags/builds-main":
            return self.reply(200, {"id": 5})
        if path == "/releases/5/assets":
            page = int(parse_qs(url.query).get("page", ["1"])[0])
            rows = [{key: row[key] for key in ("id", "name", "state", "size")} for row in self.assets()]
            return self.reply(200, rows[(page - 1) * 100:page * 100])
        if asset := re.fullmatch(r"/releases/assets/(\d+)", path):
            found = [row for row in self.assets() if row["id"] == int(asset[1])]
            if not found:
                return self.reply(404, {})
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(found[0]["size"]))
            self.end_headers()
            with open(found[0]["path"], "rb") as source:
                while block := source.read(CHUNK):
                    self.wfile.write(block)
            return None
        if path == "/commits":
            start = parse_qs(url.query)["sha"][0]
            at = 0 if start == "refs/heads/main" else next(
                (i for i, row in enumerate(commits) if row["sha"] == start), len(commits))
            return self.reply(200, commits[at:at + 100])
        if check := re.fullmatch(r"/commits/([0-9a-f]{40})/check-runs", path):
            return self.reply(200, {"total_count": 2, "check_runs": [{
                "name": name, "head_sha": check[1], "status": "completed",
                "conclusion": "success", "app": {"slug": "github-actions"},
            } for name in ("Required checks", "Linux deploy ready")]})
        if pair := re.fullmatch(r"/compare/([0-9a-f]{40})\.\.\.([0-9a-f]{40})", path):
            order = [row["sha"] for row in commits]
            base, head = pair[1], pair[2]
            if base not in order or head not in order:
                return self.reply(404, {})
            # `commits` runs from the newest to the oldest along one line.
            ahead = order.index(head) < order.index(base)
            return self.reply(200, {
                "base_commit": {"sha": base},
                "merge_base_commit": {"sha": base if ahead else head},
                "status": "identical" if base == head else "ahead" if ahead else "behind",
            })
        return self.reply(404, {})


class Bucket(Handler):
    def locate(self):
        """The bucket's folder and the object's key, which is empty for the bucket itself."""
        bucket, _, key = unquote(urlsplit(self.path).path).lstrip("/").partition("/")
        if bucket not in BUCKETS or any(part in (".", "..") for part in key.split("/")):
            return None, None
        return ROOT / BUCKETS[bucket], key

    def error(self, status, code):
        return self.reply(status, f"<Error><Code>{code}</Code></Error>".encode(), "application/xml")

    def handle_s3(self):
        self.record("s3")
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        folder, key = self.locate()
        if not signed(self.command, self.path, self.headers, body):
            return self.error(403, "SignatureDoesNotMatch")
        refused = ROOT / "refuse"
        if refused.exists() and self.command in refused.read_text().split():
            return self.error(503, "SlowDown")
        if folder is None:
            return self.error(404, "NoSuchBucket")
        if not key:
            return self.listing(folder) if self.command == "GET" else self.error(405, "MethodNotAllowed")
        path = folder / key
        if self.command == "PUT":
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(body)
            return self.reply(200)
        if self.command == "DELETE":
            path.unlink(missing_ok=True)
            self.send_response(204)
            self.end_headers()
            return None
        if not path.is_file():
            return self.error(404, "NoSuchKey")
        return self.reply(200, path.read_bytes(), "application/octet-stream")

    do_GET = do_PUT = do_DELETE = handle_s3

    def listing(self, folder):
        prefix = parse_qs(urlsplit(self.path).query).get("prefix", [""])[0]
        rows = []
        for path in sorted(folder.rglob("*")):
            name = path.relative_to(folder).as_posix()
            if path.is_file() and name.startswith(prefix):
                rows.append(f"<Contents><Key>{escape(name)}</Key><LastModified>{stamp(path.stat().st_mtime)}"
                            f"</LastModified><Size>{path.stat().st_size}</Size></Contents>")
        body = f"<ListBucketResult><IsTruncated>false</IsTruncated>{''.join(rows)}</ListBucketResult>"
        return self.reply(200, body.encode(), "application/xml")


class Front(Handler):
    def forward(self):
        self.record("front")
        hub = urlsplit(state()["hub"])
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        connection = http.client.HTTPConnection(hub.hostname, hub.port, timeout=60, source_address=("127.0.0.1", 0))
        headers = {k: v for k, v in self.headers.items() if not k.lower().startswith(("x-forwarded", "connection"))}
        # The Hub trusts this address alone to name the peer, as it trusts Caddy on a real host.
        headers["X-Forwarded-For"] = self.client_address[0]
        headers["X-Forwarded-Proto"] = "https"
        connection.request(self.command, self.path, body, headers)
        reply = connection.getresponse()
        self.send_response(reply.status)
        for name, value in reply.getheaders():
            if name.lower() not in ("connection", "transfer-encoding", "date", "server"):
                self.send_header(name, value)
        self.send_header("Connection", "close")
        self.end_headers()
        while block := reply.read(CHUNK):
            self.wfile.write(block)
        self.close_connection = True

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = forward


def serve(address, handler, tls):
    server = http.server.ThreadingHTTPServer(address, handler)
    server.daemon_threads = True
    if tls:
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(ROOT / "host.crt", ROOT / "host.key")
        server.socket = context.wrap_socket(server.socket, server_side=True)
    threading.Thread(target=server.serve_forever, daemon=True).start()


if __name__ == "__main__":
    serve(("127.0.0.1", 8099), GitHub, False)
    serve(("127.0.0.1", 8446), Bucket, True)
    serve(("0.0.0.0", 8445), Front, True)
    (ROOT / "started").write_text(formatdate())
    if address := os.environ.get("NOTIFY_SOCKET"):
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
            notify.sendto(b"READY=1", "\0" + address[1:] if address.startswith("@") else address)
    threading.Event().wait()

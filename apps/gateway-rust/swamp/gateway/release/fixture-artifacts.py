#!/usr/bin/env python3
"""Read-only release asset origin for the disposable deploy proof."""
import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import shutil
import ssl
from urllib.parse import parse_qs, urlsplit


def serve(fixture, address, port, repository, revision, tag, certificate, key):
    archive = fixture / f"web-dist-{revision}.zip"
    with archive.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    api = f"/repos/{repository}"
    release = f"/{repository}/releases/download/{tag}/"
    origin = f"/{repository}/{revision}/apps/gateway/resources/agent/frozen-manifest.json"
    run = {"id": 1, "head_sha": revision, "head_branch": "main"}

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, _format, *args):
            pass

        def send_json(self, body):
            data = json.dumps(body).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def send_asset(self, asset):
            if not asset.is_file():
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(asset.stat().st_size))
            self.end_headers()
            with asset.open("rb") as stream:
                shutil.copyfileobj(stream, self.wfile)

        def do_POST(self):
            if self.path == "/app/installations/1/access_tokens":
                self.send_json({"token": "release-proof-actions", "permissions": {"actions": "read"}})
            else:
                self.send_error(404)

        def do_GET(self):
            request = urlsplit(self.path)
            path = request.path
            if path == f"{api}/installation":
                self.send_json({"id": 1})
            elif path == f"{api}/actions/artifacts":
                name = f"web-dist-{revision}"
                artifacts = [{
                    "id": 1, "name": name, "expired": False, "size_in_bytes": archive.stat().st_size,
                    "digest": f"sha256:{digest}",
                    "workflow_run": {**run, "repository_id": 1, "head_repository_id": 1},
                }] if parse_qs(request.query).get("name") == [name] else []
                self.send_json({"total_count": len(artifacts), "artifacts": artifacts})
            elif path == f"{api}/actions/runs/1":
                self.send_json({
                    **run, "event": "push", "path": ".github/workflows/ci.yml",
                    "status": "completed", "conclusion": "success",
                    "repository": {"id": 1}, "head_repository": {"id": 1},
                })
            elif path == f"{api}/actions/artifacts/1/zip":
                self.send_asset(archive)
            elif path == origin:
                self.send_asset(fixture / "agent-assets" / "manifest.json")
            elif path.startswith(release) and "/" not in (name := path.removeprefix(release)):
                if name in {
                    "manifest.json", "SHA256SUMS", "provenance.sigstore.json",
                    "orbit-agent-linux-x86_64", "orbit-agent-macos-aarch64",
                    "orbit-agent-macos-x86_64", "orbit-executor-linux-x86_64",
                }:
                    self.send_asset(fixture / "agent-assets" / name)
                else:
                    self.send_error(404)
            else:
                self.send_error(404)

    server = ThreadingHTTPServer((address, port), Handler)
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(certificate, key)
    server.socket = tls.wrap_socket(server.socket, server_side=True)
    server.serve_forever()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("address")
    parser.add_argument("port", type=int)
    parser.add_argument("repository")
    parser.add_argument("revision")
    parser.add_argument("tag")
    parser.add_argument("certificate", type=Path)
    parser.add_argument("key", type=Path)
    serve(**vars(parser.parse_args()))

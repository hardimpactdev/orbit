"""Private, read-only release origin for the paired fixture."""
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import ssl
import sys

root = Path(sys.argv[1])
repository = "example/sleeper"
releases = ("1.1", "1.2")


class Origin(BaseHTTPRequestHandler):
    def log_message(self, _format, *_args):
        pass

    def do_GET(self):
        for version in releases:
            tag = f"v{version}"
            asset = f"sleeper-{version}.tar.gz"
            api = f"/repos/{repository}/releases/tags/{tag}"
            download = f"/{repository}/releases/download/{tag}/{asset}"
            if self.headers.get("Host") == "api.github.com" and self.path == api:
                digest = sha256((root / asset).read_bytes()).hexdigest()
                self.reply("application/json", json.dumps({
                    "tag_name": tag, "draft": False, "assets": [{
                        "name": asset, "browser_download_url": f"https://github.com{download}",
                        "digest": f"sha256:{digest}",
                    }],
                }).encode())
                return
            if self.headers.get("Host") == "github.com" and self.path == download:
                self.reply("application/gzip", (root / asset).read_bytes())
                return
        self.send_error(404)

    def reply(self, content_type, payload):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)
        with (root / "requests").open("a") as requests:
            requests.write(self.path + "\n")


server = ThreadingHTTPServer(("10.231.0.1", 443), Origin)
tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
tls.load_cert_chain(root / "https.pem", root / "https.key")
server.socket = tls.wrap_socket(server.socket, server_side=True)
server.serve_forever()

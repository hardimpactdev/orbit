"""Private CONNECT proxy for GitHub API calls and Git smart HTTP."""
import argparse
from http.server import ThreadingHTTPServer
import os
from pathlib import Path
import ssl
import subprocess
import threading
from urllib.parse import urlsplit

from forge_fixture import Forge, Request, REPOSITORY


class Api(Request):
    def route(self):
        reply = super().route()
        path = urlsplit(self.path).path
        if path.endswith("/installation") or path.endswith("/access_tokens"):
            self.audit(f"api_{self.command.lower()}_{reply[0]}")
        return reply


class Origin(Request):
    def do_CONNECT(self):
        if self.path not in ("api.github.com:443", "github.com:443"):
            self.send(403)
            return
        self.send_response_only(200, "Connection established")
        self.end_headers()
        self.wfile.flush()
        self.close_connection = True
        handler = Origin if self.path == "github.com:443" else Api
        with self.server.tls.wrap_socket(self.connection, server_side=True) as tunnel:
            handler(tunnel, self.client_address, self.server)

    def git(self):
        route = urlsplit(self.path)
        paths = {("GET", "info/refs"), ("POST", "git-upload-pack")}
        prefix = f"/{REPOSITORY}.git/"
        if not route.path.startswith(prefix) or (self.command, route.path[len(prefix):]) not in paths:
            self.send(404)
            return
        if self.server.tokens.get(self.token()) != {"contents": "read"}:
            self.audit("git_auth_challenge")
            self.send_response(401)
            self.send_header("WWW-Authenticate", 'Basic realm="sync-proof"')
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        length = int(self.headers.get("Content-Length", 0))
        assert 0 <= length <= 65536
        env = dict(os.environ, GIT_PROJECT_ROOT=str(self.server.git_root), GIT_HTTP_EXPORT_ALL="1",
                   PATH_INFO=route.path, QUERY_STRING=route.query, REQUEST_METHOD=self.command,
                   CONTENT_TYPE=self.headers.get("Content-Type", ""), CONTENT_LENGTH=str(length),
                   HTTP_GIT_PROTOCOL=self.headers.get("Git-Protocol", ""))
        request = self.rfile.read(length)
        result = subprocess.run(
            ["/usr/lib/git-core/git-http-backend"], input=request,
            capture_output=True, check=True, timeout=10, env=env,
        )
        headers, body = result.stdout.split(b"\r\n\r\n", 1)
        fields = dict(tuple(line.decode("ascii").split(": ", 1)) for line in headers.split(b"\r\n"))
        self.send_response(int(fields.pop("Status", "200").split()[0]))
        for field, value in fields.items():
            self.send_header(field, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        self.audit("git_refs" if self.command == "GET" else "git_upload_pack")
        if b"command=fetch" in request:
            self.audit("git_pack_fetch")

    do_GET = do_POST = git


class Server(Forge):
    def __init__(self, address):
        ThreadingHTTPServer.__init__(self, address, Origin)
        self.tokens = {}
        self.lock = threading.Lock()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host")
    parser.add_argument("port", type=int)
    parser.add_argument("root", type=Path)
    parser.add_argument("cert", type=Path)
    parser.add_argument("key", type=Path)
    args = parser.parse_args()
    with Server((args.host, args.port)) as server:
        server.git_root = args.root
        server.tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        server.tls.load_cert_chain(args.cert, args.key)
        server.serve_forever()


if __name__ == "__main__":
    main()

"""Serve the disposable repository with Git's smart HTTP protocol."""
from http.server import BaseHTTPRequestHandler, HTTPServer
import os
import subprocess
import sys
from urllib.parse import urlsplit


class GitHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.serve_git()

    def do_POST(self):
        self.serve_git()

    def serve_git(self):
        url = urlsplit(self.path)
        size = int(self.headers.get("Content-Length", 0))
        result = subprocess.run(
            ["git", "http-backend"], input=self.rfile.read(size), capture_output=True, check=True,
            env={**os.environ, "GIT_PROJECT_ROOT": sys.argv[1], "GIT_HTTP_EXPORT_ALL": "1",
                 "PATH_INFO": url.path, "QUERY_STRING": url.query, "REQUEST_METHOD": self.command,
                 "CONTENT_TYPE": self.headers.get("Content-Type", ""), "CONTENT_LENGTH": str(size),
                 "HTTP_GIT_PROTOCOL": self.headers.get("Git-Protocol", "")},
            timeout=10,
        )
        headers, body = result.stdout.split(b"\r\n\r\n", 1)
        headers = dict(line.decode().split(": ", 1) for line in headers.splitlines())
        self.send_response(int(headers.pop("Status", "200").split()[0]))
        for name, value in headers.items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)


HTTPServer(("127.0.0.1", 19419), GitHandler).serve_forever()

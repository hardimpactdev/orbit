"""Forward Conn pairing and redemption, dropping the selected response after commit."""

import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from select import select
import socket
import sys


class DropPairingReply(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if not self.path.startswith("/ws?"):
            self.send_error(404)
            return
        with socket.create_connection(("127.0.0.1", int(sys.argv[1])), timeout=5) as upstream:
            upstream.sendall((self.requestline + "\r\n" + str(self.headers).replace("\n", "\r\n")).encode("ascii"))
            peers = {self.connection: upstream, upstream: self.connection}
            while readable := select(list(peers), [], [], 10)[0]:
                for source in readable:
                    data = source.recv(65536)
                    if not data:
                        return
                    peers[source].sendall(data)

    def do_POST(self):
        if self.path not in {
            "/api/auth/pairing-token", "/oauth/token",
            "/api/auth/clients/revoke", "/api/auth/pairing-links/revoke",
        }:
            self.send_error(404)
            return
        body = self.rfile.read(int(self.headers["Content-Length"]))
        conn = http.client.HTTPConnection("127.0.0.1", int(sys.argv[1]), timeout=5)
        try:
            headers = {name: self.headers[name] for name in ("Authorization", "Content-Type") if name in self.headers}
            conn.request("POST", self.path, body, headers)
            response = conn.getresponse()
            answer = response.read()
            if self.path != sys.argv[3]:
                self.send_response(response.status)
                self.send_header("Content-Type", response.getheader("Content-Type", "application/json"))
                self.send_header("Content-Length", str(len(answer)))
                self.end_headers()
                self.wfile.write(answer)
                return
            with Path(sys.argv[2]).open("a") as calls:
                calls.write(f"{response.status}\n")
        finally:
            conn.close()
        self.close_connection = True
        self.connection.shutdown(socket.SHUT_WR)


with ThreadingHTTPServer(("127.0.0.1", 0), DropPairingReply) as server:
    print(server.server_port, flush=True)
    server.serve_forever()

"""Bridge only the configured egress proxy into the private network namespace."""
import os
import socket
import socketserver
import sys
import threading
from urllib.parse import urlsplit


def copy(source, destination):
    try:
        while chunk := source.recv(65536):
            destination.sendall(chunk)
        destination.shutdown(socket.SHUT_WR)
    except OSError:
        pass


class Relay(socketserver.BaseRequestHandler):
    def handle(self):
        try:
            if side == 'egress':
                proxy = urlsplit(open(proxy_file, encoding='utf-8').read().strip())
                with socket.create_connection((proxy.hostname, proxy.port or 80), timeout=10) as other:
                    transfer(self.request, other)
            else:
                with socket.socket(socket.AF_UNIX) as other:
                    other.connect(unix_path)
                    transfer(self.request, other)
        except OSError:
            pass


def transfer(client, upstream):
    upstream.settimeout(45)
    thread = threading.Thread(target=copy, args=(upstream, client))
    thread.start()
    copy(client, upstream)
    thread.join()


side, unix_path, proxy_file = sys.argv[1:]
if side == 'egress':
    with socketserver.ThreadingUnixStreamServer(unix_path, Relay) as server:
        server.serve_forever()
else:
    with socketserver.ThreadingTCPServer(('127.0.0.1', 18081), Relay) as server:
        server.serve_forever()

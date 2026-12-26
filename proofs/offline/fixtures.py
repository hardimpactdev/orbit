"""Load a proof fixture as a module, and serve one on loopback for the length of a test."""
import contextlib
import http.client
import importlib.util
import json
import sys
import threading
from http.server import ThreadingHTTPServer
from pathlib import Path

FOLDER = Path(__file__).resolve().parents[1] / 'fixtures'


def load(name):
    sys.dont_write_bytecode = True
    spec = importlib.util.spec_from_file_location('proof_' + name, FOLDER / f'{name}.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@contextlib.contextmanager
def served(handler):
    with ThreadingHTTPServer(('127.0.0.1', 0), handler) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            yield Client(server.server_address[1])
        finally:
            server.shutdown()


class Client:
    def __init__(self, port):
        self.port = port

    def ask(self, method, path, body=None, headers=None):
        """`(status, decoded body)`; a body that is not JSON comes back as bytes."""
        connection = http.client.HTTPConnection('127.0.0.1', self.port, timeout=10)
        try:
            data = body if isinstance(body, (bytes, type(None))) else json.dumps(body).encode()
            connection.request(method, path, data, headers or {})
            reply = connection.getresponse()
            raw = reply.read()
        finally:
            connection.close()
        try:
            return reply.status, json.loads(raw)
        except ValueError:
            return reply.status, raw

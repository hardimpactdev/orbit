"""An application and one of its visitors, as a WebSocket app's server sees them: the Pusher protocol over TLS.
Standard library only.

A proof runs it where an application runs, and gives it what the application's `.env` holds. It reads one JSON document
from stdin, so no credential is on a command line, and prints one JSON document:

{"host", "address": where to connect, "port", "ca": "/path/root.crt", "app_id", "key", "secret", "channel", "data"}

The visitor connects with the public key and subscribes to the private channel with a signature. Then the application
publishes one signed event over HTTP, and the visitor waits for it. `connected`, `subscribed`, `published` (the HTTP
status) and `received` say how far that got, and `error` holds the server's own code when it refused the key.
"""
import base64
import hashlib
import hmac
import json
import os
import socket
import ssl
import struct
import sys
import time
import urllib.parse


def dial(ask):
    context = ssl.create_default_context(cafile=ask['ca'])
    plain = socket.create_connection((ask['address'], ask['port']), timeout=10)
    return context.wrap_socket(plain, server_hostname=ask['host'])


def sign(secret, text):
    return hmac.new(secret.encode(), text.encode(), hashlib.sha256).hexdigest()


class Visitor:
    """A client WebSocket (RFC 6455) that speaks Pusher's JSON events."""

    def __init__(self, ask):
        self.sock = dial(ask)
        self.buffer = b''
        nonce = base64.b64encode(os.urandom(16)).decode()
        path = f"/app/{urllib.parse.quote(ask['key'])}?protocol=7&client=proof&version=1&flash=false"
        self.sock.sendall((f"GET {path} HTTP/1.1\r\nHost: {ask['host']}:{ask['port']}\r\nUpgrade: websocket\r\n"
                           f'Connection: Upgrade\r\nSec-WebSocket-Key: {nonce}\r\nSec-WebSocket-Version: 13\r\n\r\n').encode())
        while b'\r\n\r\n' not in self.buffer:
            self.more()
        head, self.buffer = self.buffer.split(b'\r\n\r\n', 1)
        if not head.startswith(b'HTTP/1.1 101 '):
            raise ConnectionError('no upgrade: ' + head.split(b'\r\n')[0].decode(errors='replace'))

    def more(self):
        chunk = self.sock.recv(65536)
        if not chunk:
            raise ConnectionError('end of stream')
        self.buffer += chunk

    def take(self, size):
        while len(self.buffer) < size:
            self.more()
        data, self.buffer = self.buffer[:size], self.buffer[size:]
        return data

    def send(self, event, opcode=1):
        data = event if isinstance(event, bytes) else json.dumps(event).encode()
        mask = os.urandom(4)
        size = len(data)
        head = bytes([0x80 | opcode]) + (bytes([0x80 | size]) if size < 126 else bytes([0x80 | 126]) + struct.pack('!H', size))
        self.sock.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))

    def next(self, name, seconds=10):
        """The data of the next event called `name`. An error event ends the wait, whatever it was for."""
        deadline = time.monotonic() + seconds
        while True:
            self.sock.settimeout(max(0.01, deadline - time.monotonic()))
            first, second = self.take(2)
            size = second & 0x7F
            if size == 126:
                size = struct.unpack('!H', self.take(2))[0]
            elif size == 127:
                size = struct.unpack('!Q', self.take(8))[0]
            data = self.take(size)
            if first & 0x0F == 8:
                raise ConnectionError('closed ' + str(struct.unpack('!H', data[:2])[0] if len(data) > 1 else 1005))
            if first & 0x0F == 9:
                self.send(data, 10)
                continue
            event = json.loads(data)
            body = event.get('data')
            body = json.loads(body) if isinstance(body, str) else body
            if event['event'] == 'pusher:error':
                raise PermissionError(str(body.get('code')))
            if event['event'] == name:
                return body


def publish(ask, now=None):
    """Send one event to the application's channel over HTTP, signed as Pusher's REST API asks. The status only."""
    body = json.dumps({'name': 'proof', 'channels': [ask['channel']], 'data': json.dumps(ask['data'])})
    path = f"/apps/{urllib.parse.quote(ask['app_id'])}/events"
    query = '&'.join([f"auth_key={ask['key']}", f'auth_timestamp={int(now or time.time())}', 'auth_version=1.0',
                      f'body_md5={hashlib.md5(body.encode()).hexdigest()}'])
    signature = sign(ask['secret'], f'POST\n{path}\n{query}')
    with dial(ask) as sock:
        sock.sendall((f"POST {path}?{query}&auth_signature={signature} HTTP/1.1\r\nHost: {ask['host']}:{ask['port']}\r\n"
                      f'Content-Type: application/json\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n{body}').encode())
        sock.settimeout(10)
        with sock.makefile('rb') as reply:
            return int(reply.readline().split()[1])


def run(ask):
    out = {'connected': False, 'subscribed': False, 'published': None, 'received': None, 'error': None}
    visitor = None
    try:
        visitor = Visitor(ask)
        socket_id = visitor.next('pusher:connection_established')['socket_id']
        out['connected'] = True
        auth = ask['key'] + ':' + sign(ask['secret'], f"{socket_id}:{ask['channel']}")
        visitor.send({'event': 'pusher:subscribe', 'data': {'channel': ask['channel'], 'auth': auth}})
        visitor.next('pusher_internal:subscription_succeeded')
        out['subscribed'] = True
    except (OSError, PermissionError) as error:
        out['error'] = str(error) or type(error).__name__
    # The application publishes with its own request, so a refused visitor does not hide what became of that.
    out['published'] = publish(ask)
    if out['subscribed'] and out['published'] == 200:
        out['received'] = visitor.next('proof')
    return out


if __name__ == '__main__':
    print(json.dumps(run(json.load(sys.stdin))))

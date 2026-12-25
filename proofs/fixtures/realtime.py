"""One realtime client of the Gateway: NATS over a WebSocket, as a browser or an app speaks it. Standard library only.

A proof runs it inside a guest, because the Gateway binds each grant to the address its caller has there. It reads
one JSON document from stdin, so a token is never on a command line, and prints one JSON document:

{"address": "10.241.S.N", "port": 8443, "name": "the certificate's name", "ca": "/path/root.crt",
 "token": "..." or null, "subscribe": ["orbit.events.>"], "publish": "subject" or null,
 "pull": {"subject", "inbox_prefix", "batch"} or null, "seconds": 5, "count": 1 or null, "ready": "/path" or null}

It ends after `count` events, after `seconds`, or when the server closes the connection.
"""
import base64
import json
import os
import re
import socket
import ssl
import struct
import sys
import time


class Closed(Exception):
    pass


class Socket:
    """A client WebSocket (RFC 6455): masked binary frames out, whole messages in."""

    def __init__(self, ask):
        context = ssl.create_default_context(cafile=ask['ca'])
        plain = socket.create_connection((ask['address'], ask['port']), timeout=5)
        self.sock = context.wrap_socket(plain, server_hostname=ask['name'])
        self.buffer = b''
        key = base64.b64encode(os.urandom(16)).decode()
        self.sock.sendall((f"GET / HTTP/1.1\r\nHost: {ask['name']}:{ask['port']}\r\nUpgrade: websocket\r\n"
                           f'Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n').encode())
        while b'\r\n\r\n' not in self.buffer:
            self._more()
        head, self.buffer = self.buffer.split(b'\r\n\r\n', 1)
        if not head.startswith(b'HTTP/1.1 101 '):
            raise Closed('no WebSocket upgrade')

    def _more(self):
        chunk = self.sock.recv(65536)
        if not chunk:
            raise Closed('end of stream')
        self.buffer += chunk

    def _take(self, size):
        while len(self.buffer) < size:
            self._more()
        data, self.buffer = self.buffer[:size], self.buffer[size:]
        return data

    def send(self, data, opcode=2):
        mask = os.urandom(4)
        size = len(data)
        head = bytes([0x80 | opcode]) + (bytes([0x80 | size]) if size < 126 else bytes([0x80 | 126]) + struct.pack('!H', size))
        self.sock.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))

    def receive(self, deadline):
        """The next frame's payload. The deadline is the client's own, so nothing follows a timeout."""
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError
            self.sock.settimeout(left)
            first, second = self._take(2)
            size = second & 0x7F
            if size == 126:
                size = struct.unpack('!H', self._take(2))[0]
            elif size == 127:
                size = struct.unpack('!Q', self._take(8))[0]
            data = self._take(size)
            opcode = first & 0x0F
            if opcode == 8:
                raise Closed('close ' + str(struct.unpack('!H', data[:2])[0] if len(data) >= 2 else 1005))
            if opcode == 9:
                self.send(data, 10)
            elif opcode in (0, 1, 2):
                return data


def run(ask):
    out = {'accepted': False, 'events': [], 'errors': [], 'closed': None, 'headers': []}
    deadline = time.monotonic() + ask['seconds']
    pending = b''
    try:
        link = Socket(ask)
        connect = {'verbose': False, 'pedantic': False, 'headers': True, 'no_responders': True, 'protocol': 1}
        if ask.get('token'):
            connect['auth_token'] = ask['token']
        lines = ['CONNECT ' + json.dumps(connect)]
        lines += [f'SUB {subject} {i + 1}' for i, subject in enumerate(ask.get('subscribe', []))]
        link.send(('\r\n'.join(lines) + '\r\nPING\r\n').encode())
        asked = False
        while True:
            while b'\r\n' in pending:
                line, rest = pending.split(b'\r\n', 1)
                words = line.split()
                if words[:1] in ([b'MSG'], [b'HMSG']):
                    size = int(words[-1])
                    if len(rest) < size + 2:
                        break
                    head = int(words[-2]) if words[0] == b'HMSG' else 0
                    body, pending = rest[:size], rest[size + 2:]
                    if head:
                        out['headers'].append(body[:head].split(b'\r\n')[0].decode(errors='replace'))
                    if size > head:
                        event = json.loads(body[head:])
                        out['events'].append({'subject': words[1].decode(), 'type': event.get('type'),
                                              'id': event.get('id'), 'at': time.time(),
                                              'reply': words[3].decode() if len(words) > (4 if head == 0 else 5) else None})
                    if ask.get('count') and len(out['events']) >= ask['count']:
                        return out
                    continue
                pending = rest
                if line == b'PING':
                    link.send(b'PONG\r\n')
                elif line == b'PONG' and not asked:
                    asked = out['accepted'] = True
                    if ask.get('publish'):
                        link.send(f"PUB {ask['publish']} 5\r\nproof\r\n".encode())
                    if pull := ask.get('pull'):
                        body = json.dumps({'batch': pull['batch']}).encode()
                        inbox = pull['inbox_prefix'] + '.proof'
                        link.send(f'SUB {inbox} 9\r\nPUB {pull["subject"]} {inbox} {len(body)}\r\n'.encode() + body + b'\r\n')
                    if ask.get('ready'):
                        with open(ask['ready'], 'w', encoding='utf-8') as file:
                            file.write('ready')
                elif line.startswith(b'-ERR'):
                    out['errors'].append(line[4:].decode(errors='replace').strip().strip("'"))
            pending += link.receive(deadline)
    except TimeoutError:
        pass
    except (Closed, ConnectionError, ssl.SSLError) as error:
        out['closed'] = re.sub(r'\s*\(_ssl.*\)$', '', str(error)) or type(error).__name__
    return out


if __name__ == '__main__':
    print(json.dumps(run(json.load(sys.stdin))))

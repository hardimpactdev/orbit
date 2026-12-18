"""Read the Conn observations Hub received, from the clone's own JetStream stream. Standard library only.

The `conn_events` step (`step_ops/conn_event_path.py`) runs this file as `python3 -I -c <source> <instance>` on the
inner `gateway` guest of a fan-out clone. It reads nothing but the stream `<PREFIX>_CONN_OBSERVATIONS`, the
limits-retained stream every Technician publishes its observations to and Hub's tasks extension consumes, and prints one
JSON document: the stream's first and last sequence and, oldest first, each observation of the Instance as
`{seq, event_id, type, thread_id, request_id, run_id}`. Each observation is stored once per event ID: the Technician
publishes it with the `Nats-Msg-Id` `<subject>:<instance>:<event ID>`.

Read only: `$JS.API.STREAM.INFO` and `$JS.API.STREAM.MSG.GET` leave the stream and Hub's consumer as they are.

Isolated NATS only: it refuses unless `/etc/orbit/gateway.env` names the guest's own NATS (`nats://127.0.0.1:4222`)
and the clone's agent URL (`nats://10.232.2.11:4222`). It connects as the Gateway's own NATS user, whose ed25519 key is
derived from `ORBIT_NATS_SEED` as `crates/gateway-core/src/nats_auth.rs` derives it (HMAC-SHA256 with the label
`orbit-nats-user:gateway`). The seed and the key stay in this process: they are never printed, written or passed on.
"""
import base64
import hashlib
import hmac
import json
import socket
import sys

ENV_FILE = '/etc/orbit/gateway.env'
ISOLATED_URL = 'nats://127.0.0.1:4222'
CLONE_AGENT_URL = 'nats://10.232.2.11:4222'
USER_LABEL = b'orbit-nats-user:gateway'
MAX_MESSAGES = 20000
FIELDS = ('event_id', 'type', 'thread_id', 'request_id', 'run_id')

# Ed25519 signing (RFC 8032, section 5.1), enough to answer the server's nonce.
P = 2 ** 255 - 19
L = 2 ** 252 + 27742317777372353535851937790883648493
D = -121665 * pow(121666, P - 2, P) % P


def _inverse(x):
    return pow(x, P - 2, P)


def _add(a, b):
    x = (a[1] - a[0]) * (b[1] - b[0]) % P
    y = (a[1] + a[0]) * (b[1] + b[0]) % P
    z = 2 * a[3] * b[3] * D % P
    t = 2 * a[2] * b[2] % P
    e, f, g, h = y - x, t - z, t + z, y + x
    return e * f % P, g * h % P, f * g % P, e * h % P


def _multiply(scalar, point):
    result = (0, 1, 1, 0)
    while scalar:
        if scalar & 1:
            result = _add(result, point)
        point = _add(point, point)
        scalar >>= 1
    return result


def _x(y, sign):
    x2 = (y * y - 1) * _inverse(D * y * y + 1) % P
    x = pow(x2, (P + 3) // 8, P)
    if (x * x - x2) % P:
        x = x * pow(2, (P - 1) // 4, P) % P
    if x & 1 != sign:
        x = P - x
    return x


_GY = 4 * _inverse(5) % P
_GX = _x(_GY, 0)
BASE = (_GX, _GY, 1, _GX * _GY % P)


def _encode(point):
    zi = _inverse(point[2])
    x, y = point[0] * zi % P, point[1] * zi % P
    return (y | (x & 1) << 255).to_bytes(32, 'little')


def ed25519(seed, message):
    """`(public key, signature)` of `message` under the 32-byte ed25519 `seed`."""
    digest = hashlib.sha512(seed).digest()
    scalar = int.from_bytes(digest[:32], 'little') & ((1 << 254) - 8) | (1 << 254)
    public = _encode(_multiply(scalar, BASE))
    r = int.from_bytes(hashlib.sha512(digest[32:] + message).digest(), 'little') % L
    big_r = _encode(_multiply(r, BASE))
    h = int.from_bytes(hashlib.sha512(big_r + public + message).digest(), 'little') % L
    return public, big_r + ((r + h * scalar) % L).to_bytes(32, 'little')


def crc16(data):
    """The nkeys checksum: CRC-16/XMODEM."""
    crc = 0
    for byte in data:
        crc ^= byte << 8
        for _ in range(8):
            crc = (crc << 1 ^ 0x1021 if crc & 0x8000 else crc << 1) & 0xFFFF
    return crc


def user_nkey(public):
    """The NATS user public key (`U...`) of a raw ed25519 public key."""
    raw = bytes([20 << 3]) + public
    return base64.b32encode(raw + crc16(raw).to_bytes(2, 'little')).decode().rstrip('=')


def gateway_key(seed):
    """The Gateway user's ed25519 seed from `ORBIT_NATS_SEED` (`base64:` and 32 bytes)."""
    if not seed.startswith('base64:'):
        raise SystemExit('ORBIT_NATS_SEED is not base64: and 32 bytes')
    raw = base64.b64decode(seed[len('base64:'):], validate=True)
    if len(raw) != 32:
        raise SystemExit('ORBIT_NATS_SEED is not base64: and 32 bytes')
    return hmac.new(raw, USER_LABEL, hashlib.sha256).digest()


def environment(text):
    values = {}
    for line in text.splitlines():
        if '=' in line and not line.lstrip().startswith('#'):
            key, value = line.split('=', 1)
            values[key.strip()] = value.strip()
    return values


def stream_name(prefix):
    return prefix.upper().replace('-', '_') + '_CONN_OBSERVATIONS'


def summary(document, instance):
    """The non-secret facts of one stored observation, or None for another Instance's."""
    if not isinstance(document, dict) or document.get('instance_id') != instance:
        return None
    return {key: document.get(key) for key in FIELDS}


class Nats:
    """One plain NATS connection that sends JetStream API requests and reads their replies."""

    def __init__(self, host, port, seed):
        self.sock = socket.create_connection((host, port), timeout=10)
        self.buffer = b''
        info = self._line()
        if not info.startswith(b'INFO '):
            raise SystemExit('NATS did not greet with INFO')
        info = json.loads(info[5:])
        connect = {'verbose': False, 'pedantic': False, 'headers': True, 'no_responders': True, 'protocol': 1,
                   'name': 'orbit-proof-conn-events', 'lang': 'python', 'version': '1'}
        if seed is not None and info.get('nonce'):
            public, signature = ed25519(seed, info['nonce'].encode())
            connect['nkey'] = user_nkey(public)
            connect['sig'] = base64.urlsafe_b64encode(signature).decode().rstrip('=')
        self.sock.sendall(b'CONNECT ' + json.dumps(connect).encode() + b'\r\nPING\r\n')
        while True:
            line = self._line()
            if line == b'PONG':
                break
            if line.startswith(b'-ERR'):
                raise SystemExit('NATS refused the connection: ' + line[4:].decode(errors='replace').strip())
        self.sock.sendall(b'SUB _INBOX.orbit-proof.* 1\r\n')
        self.count = 0

    def _line(self):
        while b'\r\n' not in self.buffer:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise SystemExit('NATS closed the connection')
            self.buffer += chunk
        line, self.buffer = self.buffer.split(b'\r\n', 1)
        return line

    def _exactly(self, size):
        while len(self.buffer) < size + 2:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise SystemExit('NATS closed the connection')
            self.buffer += chunk
        data, self.buffer = self.buffer[:size], self.buffer[size + 2:]
        return data

    def request(self, subject, payload):
        self.count += 1
        inbox = f'_INBOX.orbit-proof.{self.count}'
        body = json.dumps(payload).encode() if payload is not None else b''
        self.sock.sendall(f'PUB {subject} {inbox} {len(body)}\r\n'.encode() + body + b'\r\n')
        while True:
            line = self._line()
            if line == b'PING':
                self.sock.sendall(b'PONG\r\n')
                continue
            if line.startswith(b'-ERR'):
                raise SystemExit('NATS error: ' + line[4:].decode(errors='replace').strip())
            words = line.split()
            if words[:1] == [b'MSG']:
                data = self._exactly(int(words[-1]))
                headers = 0
            elif words[:1] == [b'HMSG']:
                headers, total = int(words[-2]), int(words[-1])
                data = self._exactly(total)
                if b' 503' in data[:headers]:
                    raise SystemExit(f'no JetStream responder for {subject}')
                data = data[headers:]
            else:
                continue
            if words[1].decode() == inbox:
                return json.loads(data or b'{}')


def read(instance, env_text):
    env = environment(env_text)
    if env.get('ORBIT_NATS_URL') != ISOLATED_URL or env.get('ORBIT_AGENT_NATS_URL') != CLONE_AGENT_URL:
        raise SystemExit("refused: the Gateway's NATS is not the clone's own isolated server")
    seed = env.get('ORBIT_NATS_SEED')
    nats = Nats('127.0.0.1', 4222, gateway_key(seed) if seed else None)
    stream = stream_name(env.get('ORBIT_SUBJECT_PREFIX') or 'orbit')
    info = nats.request(f'$JS.API.STREAM.INFO.{stream}', None)
    if 'error' in info:
        if info['error'].get('code') == 404:
            return {'stream': stream, 'first_seq': 0, 'last_seq': 0, 'events': []}
        raise SystemExit(f"stream info: {info['error'].get('description')}")
    state = info.get('state') or {}
    first, last = int(state.get('first_seq') or 0), int(state.get('last_seq') or 0)
    if last - first + 1 > MAX_MESSAGES:
        raise SystemExit(f'the stream holds more than {MAX_MESSAGES} observations')
    events = []
    for seq in range(max(first, 1), last + 1):
        reply = nats.request(f'$JS.API.STREAM.MSG.GET.{stream}', {'seq': seq})
        message = reply.get('message')
        if not message:
            continue
        try:
            document = json.loads(base64.b64decode(message.get('data') or ''))
        except ValueError:
            continue
        found = summary(document, instance)
        if found is not None:
            events.append({'seq': seq, **found})
    return {'stream': stream, 'first_seq': first, 'last_seq': last, 'events': events}


def main(argv):
    instance = int(argv[1])
    with open(ENV_FILE, encoding='utf-8') as file:
        env_text = file.read()
    print(json.dumps(read(instance, env_text), sort_keys=True))


if __name__ == '__main__':
    main(sys.argv)

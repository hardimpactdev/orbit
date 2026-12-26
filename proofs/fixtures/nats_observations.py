"""Read, and for one proof fill, the JetStream store of a proof world's own broker. Standard library only.

It runs on a world's `gateway` guest and prints one JSON document:

- `observations INSTANCE`: what the stream `<PREFIX>_CONN_OBSERVATIONS` holds of one Instance: the first and last
  sequence and, oldest first, `{seq, event_id, type, thread_id, request_id, run_id}`. The Technician relays each
  event ID once while it runs, without a `Nats-Msg-Id`; a retry after a lost store confirmation can store one twice.
- `store`: every stream, key-value buckets included, with its settings and a digest of each message.
- `fill COUNT`: makes the stream `PROOF_HANDOFF` and the bucket `proof_handoff` and writes COUNT messages to each.
- `keys BUCKET`: the keys the Gateway's bucket `<prefix>_BUCKET` holds, without the ones whose last entry deletes them.
- `drift BUCKET LOST ORPHAN`: takes the key LOST out of that bucket and writes a key ORPHAN that names nothing, as a
  broker that lost a write and kept an old one would leave it.

`observations` and `store` are read only: `$JS.API.STREAM.INFO`, `LIST` and `MSG.GET` leave every stream and consumer
as they are.

Isolated NATS only: it refuses unless `/etc/orbit/hub.env` names a broker of the proof world itself, on loopback or on
a proof bridge (10.241.0.0/16), for the Gateway and for the Agents. `--server nats://10.241.S.N:4222` reads the broker
on another guest, under the same rule. It connects as the Gateway's own NATS user, whose ed25519 key is derived from
`ORBIT_NATS_SEED` as `crates/hub-core/src/nats_auth.rs` derives it (HMAC-SHA256 with the label
`orbit-nats-user:gateway`): the user of every Hub that has not run `orbit-hub hub-rename`, as in a proof world. The seed and the key stay in this process: they are never printed, written or passed on.

usage: nats_observations.py [--server URL] observations INSTANCE | store | fill COUNT | keys BUCKET | drift BUCKET LOST ORPHAN
"""
import base64
import hashlib
import hmac
import ipaddress
import json
import socket
import sys
from urllib.parse import urlsplit

ENV_FILE = '/etc/orbit/hub.env'
PROOF_BRIDGES = ipaddress.ip_network('10.241.0.0/16')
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


def isolated(url, loopback=True):
    """`(host, port)` of a proof world's own broker, or None for any other URL."""
    try:
        parts = urlsplit(url or '')
        address = ipaddress.ip_address(parts.hostname or '')
        port = parts.port or 4222
    except ValueError:
        return None
    if parts.scheme != 'nats' or parts.username or parts.path or parts.query:
        return None
    if address in PROOF_BRIDGES or (loopback and address == ipaddress.ip_address('127.0.0.1')):
        return str(address), port
    return None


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
                   'name': 'orbit-proof', 'lang': 'python', 'version': '1'}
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
        body = payload if isinstance(payload, bytes) else json.dumps(payload).encode() if payload is not None else b''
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


def connect(env_text, server=None):
    """The world's broker and the Gateway's subject prefix, or a refusal before anything is dialed."""
    env = environment(env_text)
    # An Agent never reaches its broker over loopback, so that URL has to name a proof bridge.
    if not isolated(env.get('ORBIT_NATS_URL')) or not isolated(env.get('ORBIT_AGENT_NATS_URL'), loopback=False):
        raise SystemExit("refused: the Gateway's NATS is not a proof world's own server")
    address = isolated(server or env['ORBIT_NATS_URL'])
    if not address:
        raise SystemExit("refused: the named NATS server is not a proof world's own")
    seed = env.get('ORBIT_NATS_SEED')
    return Nats(*address, gateway_key(seed) if seed else None), env.get('ORBIT_SUBJECT_PREFIX') or 'orbit'


def messages(nats, stream, state):
    """Every message the stream still holds, oldest first."""
    first, last = int(state.get('first_seq') or 0), int(state.get('last_seq') or 0)
    if last - first + 1 > MAX_MESSAGES:
        raise SystemExit(f'{stream} spans more than {MAX_MESSAGES} messages')
    for seq in range(max(first, 1), last + 1):
        message = nats.request(f'$JS.API.STREAM.MSG.GET.{stream}', {'seq': seq}).get('message')
        if message:
            yield seq, message


def observations(nats, prefix, instance):
    stream = stream_name(prefix)
    info = nats.request(f'$JS.API.STREAM.INFO.{stream}', None)
    if 'error' in info:
        if info['error'].get('code') == 404:
            return {'stream': stream, 'first_seq': 0, 'last_seq': 0, 'events': []}
        raise SystemExit(f"stream info: {info['error'].get('description')}")
    state = info.get('state') or {}
    events = []
    for seq, message in messages(nats, stream, state):
        try:
            document = json.loads(base64.b64decode(message.get('data') or ''))
        except ValueError:
            continue
        found = summary(document, instance)
        if found is not None:
            events.append({'seq': seq, **found})
    return {'stream': stream, 'first_seq': int(state.get('first_seq') or 0),
            'last_seq': int(state.get('last_seq') or 0), 'events': events}


def store(nats):
    listed = nats.request('$JS.API.STREAM.LIST', {'offset': 0})
    if 'error' in listed or listed['total'] > len(listed['streams'] or []):
        raise SystemExit('the broker did not list every stream')
    out = {}
    for info in listed['streams'] or []:
        config, state = info['config'], info['state']
        kept = {}
        for seq, message in messages(nats, config['name'], state):
            # Subject, headers, content and the time it was stored: a copy keeps all four.
            parts = [message.get(key) or '' for key in ('subject', 'hdrs', 'data', 'time')]
            kept[seq] = hashlib.sha256('\0'.join(parts).encode()).hexdigest()
        out[config['name']] = {
            'config': {key: config.get(key) for key in ('subjects', 'retention', 'storage', 'max_age', 'max_msgs_per_subject')},
            'created': info.get('created'), 'last_seq': state['last_seq'], 'messages': kept,
        }
    return out


def fill(nats, count):
    def ask(subject, payload):
        reply = nats.request(subject, payload)
        if 'error' in reply:
            raise SystemExit(f"{subject}: {reply['error'].get('description')}")
        return reply

    for name, subject, history in (('PROOF_HANDOFF', 'proof.handoff.>', -1), ('KV_proof_handoff', '$KV.proof_handoff.>', 1)):
        ask(f'$JS.API.STREAM.CREATE.{name}', {
            'name': name, 'subjects': [subject], 'retention': 'limits', 'storage': 'file', 'num_replicas': 1,
            'max_msgs_per_subject': history, 'discard': 'new' if history == 1 else 'old',
            'allow_rollup_hdrs': history == 1, 'deny_delete': history == 1, 'allow_direct': history == 1})
    last = {}
    for i in range(count):
        for subject in (f'proof.handoff.{i % 5}', f'$KV.proof_handoff.key-{i}'):
            reply = ask(subject, f'{subject} {i} '.encode() * 16)
            last[reply['stream']] = reply['seq']
    # A key written twice keeps only its last value.
    last['KV_proof_handoff'] = ask('$KV.proof_handoff.key-0', b'rewritten')['seq']
    return last


def live(message):
    """Whether a bucket's entry holds a value: a delete or a purge leaves a marker in its headers."""
    return b'KV-Operation:' not in base64.b64decode(message.get('hdrs') or '')


def keys(nats, bucket):
    info = nats.request(f'$JS.API.STREAM.INFO.KV_{bucket}', None)
    if 'error' in info:
        raise SystemExit(f"{bucket}: {info['error'].get('description')}")
    prefix = f'$KV.{bucket}.'
    return sorted(message['subject'][len(prefix):] for _, message in messages(nats, f'KV_{bucket}', info['state']) if live(message))


def drift(nats, bucket, lost, orphan):
    for subject, payload in ((f'$JS.API.STREAM.PURGE.KV_{bucket}', {'filter': f'$KV.{bucket}.{lost}'}),
                             (f'$KV.{bucket}.{orphan}', b'{}')):
        reply = nats.request(subject, payload)
        if 'error' in reply:
            raise SystemExit(f"{subject}: {reply['error'].get('description')}")
    return keys(nats, bucket)


COMMANDS = {'observations': 1, 'store': 0, 'fill': 1, 'keys': 1, 'drift': 3}


def main(argv):
    server = None
    if argv[:1] == ['--server']:
        server, argv = argv[1], argv[2:]
    if not argv or COMMANDS.get(argv[0]) != len(argv) - 1:
        raise SystemExit(__doc__.rsplit('\n\n', 1)[-1].strip())
    with open(ENV_FILE, encoding='utf-8') as file:
        nats, prefix = connect(file.read(), server)
    if argv[0] == 'observations':
        out = observations(nats, prefix, int(argv[1]))
    elif argv[0] in ('keys', 'drift'):
        out = (keys if argv[0] == 'keys' else drift)(nats, f'{prefix}_{argv[1]}', *argv[2:])
    else:
        out = store(nats) if argv[0] == 'store' else fill(nats, int(argv[1]))
    print(json.dumps(out, sort_keys=True))


if __name__ == '__main__':
    main(sys.argv[1:])

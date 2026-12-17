#!/usr/bin/env python3
"""Read or tap the Conn observations JetStream stream of a disposable clone, as the Gateway user.

The Swamp proof of the Conn relay copies this file to the `gateway` guest of a fan-out clone and
runs it as root with `python3 -I`. It reads `/etc/orbit/gateway.env`, derives the Gateway's NATS
user key from `ORBIT_NATS_SEED` (the way `crates/gateway-core/src/nats_auth.rs` does), connects to
the clone's own NATS server and checks exactly which Conn observations the Technician stored.

Standard library only. Commands print one JSON document on stdout and exit 0. A refusal or failure
prints one short line on stderr and exits 2. The seed, the derived seed, the signature and the nonce
are never printed or put in a message.

    relay_stream.py read  --env FILE --node NODE --instance ID [--after-seq N] --allow-host HOST ...
    relay_stream.py tap   --env FILE --node NODE --instance ID --out FILE --seconds S --allow-host HOST ...
    relay_stream.py check --env FILE --allow-host HOST ...

Isolation guard: the NATS URL must be `nats://` and its host must be one of the `--allow-host`
values. The script checks that before it opens a socket. TLS and other schemes are refused.
"""
import argparse
import base64
import binascii
import datetime
import hashlib
import hmac
import json
import os
import re
import secrets
import socket
import sys
import time
import urllib.parse
from collections import namedtuple

DEFAULT_URL = 'nats://127.0.0.1:4222'
DEFAULT_PREFIX = 'orbit'  # crates/proto/src/lib.rs DEFAULT_SUBJECT_PREFIX
DEFAULT_TIMEOUT = 10.0
USER_LABEL = b'orbit-nats-user:gateway'
MAX_FRAME = 16 * 1024 * 1024
MAX_LINE = 1024 * 1024


class Refused(Exception):
    """An intended refusal or failure. Its message is safe to print."""


# --- Ed25519 (RFC 8032, reference style) -----------------------------------------------------

_P = 2 ** 255 - 19
_Q = 2 ** 252 + 27742317777372353535851937790883648493
_D = -121665 * pow(121666, _P - 2, _P) % _P
_SQRT_M1 = pow(2, (_P - 1) // 4, _P)


def _inv(x):
    return pow(x, _P - 2, _P)


def _recover_x(y, sign):
    if y >= _P:
        return None
    x2 = (y * y - 1) * _inv(_D * y * y + 1) % _P
    if x2 == 0:
        return None if sign else 0
    x = pow(x2, (_P + 3) // 8, _P)
    if (x * x - x2) % _P != 0:
        x = x * _SQRT_M1 % _P
    if (x * x - x2) % _P != 0:
        return None
    if (x & 1) != sign:
        x = _P - x
    return x


def _add(a, b):
    aa = (a[1] - a[0]) * (b[1] - b[0]) % _P
    bb = (a[1] + a[0]) * (b[1] + b[0]) % _P
    cc = 2 * a[3] * b[3] * _D % _P
    dd = 2 * a[2] * b[2] % _P
    e, f, g, h = bb - aa, dd - cc, dd + cc, bb + aa
    return (e * f % _P, g * h % _P, f * g % _P, e * h % _P)


def _mul(s, point):
    result = (0, 1, 1, 0)
    while s > 0:
        if s & 1:
            result = _add(result, point)
        point = _add(point, point)
        s >>= 1
    return result


def _equal(a, b):
    if (a[0] * b[2] - b[0] * a[2]) % _P != 0:
        return False
    return (a[1] * b[2] - b[1] * a[2]) % _P == 0


def _compress(point):
    zinv = _inv(point[2])
    x = point[0] * zinv % _P
    y = point[1] * zinv % _P
    return int.to_bytes(y | ((x & 1) << 255), 32, 'little')


def _decompress(data):
    if len(data) != 32:
        return None
    y = int.from_bytes(data, 'little')
    sign = y >> 255
    y &= (1 << 255) - 1
    x = _recover_x(y, sign)
    if x is None:
        return None
    return (x, y, 1, x * y % _P)


_GY = 4 * _inv(5) % _P
_GX = _recover_x(_GY, 0)
_G = (_GX, _GY, 1, _GX * _GY % _P)


def _sha512_modq(data):
    return int.from_bytes(hashlib.sha512(data).digest(), 'little') % _Q


def _expand(seed):
    if len(seed) != 32:
        raise ValueError('an Ed25519 seed has 32 bytes')
    h = hashlib.sha512(seed).digest()
    a = int.from_bytes(h[:32], 'little')
    a &= (1 << 254) - 8
    a |= 1 << 254
    return a, h[32:]


def ed25519_public_key(seed):
    a, _ = _expand(seed)
    return _compress(_mul(a, _G))


def ed25519_sign(seed, message):
    a, prefix = _expand(seed)
    public = _compress(_mul(a, _G))
    r = _sha512_modq(prefix + message)
    r_point = _compress(_mul(r, _G))
    h = _sha512_modq(r_point + public + message)
    s = (r + h * a) % _Q
    return r_point + int.to_bytes(s, 32, 'little')


def ed25519_verify(public, message, signature):
    if len(public) != 32 or len(signature) != 64:
        return False
    a_point = _decompress(public)
    r_point = _decompress(signature[:32])
    if a_point is None or r_point is None:
        return False
    s = int.from_bytes(signature[32:], 'little')
    if s >= _Q:
        return False
    h = _sha512_modq(signature[:32] + public + message)
    return _equal(_mul(s, _G), _add(r_point, _mul(h, a_point)))


# --- NATS nkeys ------------------------------------------------------------------------------

NKEY_USER_PREFIX = 20 << 3


def crc16_xmodem(data):
    crc = 0
    for byte in data:
        crc ^= byte << 8
        for _ in range(8):
            crc = ((crc << 1) ^ 0x1021) & 0xFFFF if crc & 0x8000 else (crc << 1) & 0xFFFF
    return crc


def nkey_user_public(public):
    """The encoded NATS user public key: base32 of prefix byte, key and little-endian CRC16."""
    raw = bytes([NKEY_USER_PREFIX]) + public
    raw += crc16_xmodem(raw).to_bytes(2, 'little')
    return base64.b32encode(raw).decode('ascii').rstrip('=')


def nkey_user_decode(encoded):
    """The 32-byte public key of an encoded user nkey. Raises ValueError on a bad key."""
    try:
        raw = base64.b32decode(encoded + '=' * (-len(encoded) % 8))
    except (binascii.Error, ValueError) as exc:
        raise ValueError('not base32') from exc
    if len(raw) != 35 or raw[0] != NKEY_USER_PREFIX:
        raise ValueError('not a user nkey')
    if crc16_xmodem(raw[:33]).to_bytes(2, 'little') != raw[33:]:
        raise ValueError('bad checksum')
    return raw[1:33]


def derive_user_seed(seed_value):
    """The Gateway user's Ed25519 seed from `ORBIT_NATS_SEED` (`base64:` + 32 bytes)."""
    fail = Refused('ORBIT_NATS_SEED must be base64: and 32 bytes')
    if not isinstance(seed_value, str) or not seed_value.startswith('base64:'):
        raise fail
    try:
        raw = base64.b64decode(seed_value[len('base64:'):], validate=True)
    except (binascii.Error, ValueError):
        raise fail from None
    if len(raw) != 32:
        raise fail
    return hmac.new(raw, USER_LABEL, hashlib.sha256).digest()


def sign_nonce(user_seed, nonce):
    signature = ed25519_sign(user_seed, nonce.encode('ascii'))
    return base64.urlsafe_b64encode(signature).decode('ascii').rstrip('=')


# --- Environment file and the isolation guard -------------------------------------------------

_KEY_RE = re.compile(r'^[A-Za-z_][A-Za-z0-9_]*$')
_NAME_RE = re.compile(r'^[A-Za-z0-9_.-]+$')
_PREFIX_RE = re.compile(r'^[A-Za-z0-9_-]+$')


def parse_env(path):
    """KEY=value lines; values may be quoted. A bad line is named by number only (never its text)."""
    try:
        with open(path, 'r', encoding='utf-8') as handle:
            text = handle.read()
    except OSError as exc:
        raise Refused(f'cannot read the env file: {exc.strerror or type(exc).__name__}') from None
    except UnicodeDecodeError:
        raise Refused('the env file is not UTF-8') from None
    values = {}
    for number, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith('#'):
            continue
        if line.startswith('export '):
            line = line[len('export '):].lstrip()
        key, sep, value = line.partition('=')
        key = key.strip()
        if not sep or not _KEY_RE.match(key):
            raise Refused(f'malformed env file: line {number} is not KEY=value')
        value = value.strip()
        if value[:1] in ('"', "'"):
            if len(value) < 2 or value[-1] != value[0]:
                raise Refused(f'malformed env file: line {number} has an unterminated quote')
            value = value[1:-1]
        values[key] = value
    return values


def stream_name(prefix):
    """crates/proto/src/lib.rs `stream::conn_observations`."""
    return prefix.upper().replace('-', '_') + '_CONN_OBSERVATIONS'


def observation_subject(prefix, node):
    """crates/proto/src/conn.rs `observation_subject`."""
    return f'{prefix}.agent.{node}.conn_observations'


def guard_url(url, allow_hosts):
    """Return (host, port) when the URL is a plain nats:// URL on an allowed host. Else refuse."""
    if not allow_hosts:
        raise Refused('refused: at least one --allow-host is required')
    try:
        parsed = urllib.parse.urlsplit(url)
        host = parsed.hostname
        port = parsed.port
    except ValueError:
        raise Refused('refused: ORBIT_NATS_URL is not a valid URL') from None
    if parsed.scheme.lower() != 'nats':
        raise Refused(f'refused: ORBIT_NATS_URL scheme must be nats:// (got {parsed.scheme or "none"}://)')
    if parsed.username is not None or parsed.password is not None:
        raise Refused('refused: ORBIT_NATS_URL must not carry credentials')
    if not host:
        raise Refused('refused: ORBIT_NATS_URL has no host')
    if host.lower() not in {h.lower() for h in allow_hosts}:
        raise Refused(f'refused: NATS host {host} is not one of the allowed hosts')
    return host, port or 4222


# --- NATS client -----------------------------------------------------------------------------

Frame = namedtuple('Frame', 'kind subject sid reply headers payload text')


def _frame(kind, **fields):
    base = dict(subject=None, sid=None, reply=None, headers=b'', payload=b'', text='')
    base.update(fields)
    return Frame(kind, **base)


def parse_headers(raw):
    """(status line, {lower-case name: value}) of a NATS header block."""
    lines = raw.decode('utf-8', 'replace').split('\r\n')
    status = lines[0] if lines else ''
    headers = {}
    for line in lines[1:]:
        name, sep, value = line.partition(':')
        if sep:
            headers[name.strip().lower()] = value.strip()
    return status, headers


class Nats:
    def __init__(self, host, port, timeout):
        self.timeout = timeout
        self.buf = b''
        self.info = {}
        self.n = 0
        self.inbox = '_INBOX.' + secrets.token_hex(11)
        try:
            self.sock = socket.create_connection((host, port), timeout)
        except OSError as exc:
            raise Refused(f'cannot connect to NATS at {host}:{port}: {exc.strerror or type(exc).__name__}') from None

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass

    def send(self, data):
        try:
            self.sock.settimeout(self.timeout)
            self.sock.sendall(data)
        except OSError as exc:
            raise Refused(f'NATS write failed: {exc.strerror or type(exc).__name__}') from None

    def _parse(self):
        end = self.buf.find(b'\r\n')
        if end < 0:
            if len(self.buf) > MAX_LINE:
                raise Refused('NATS sent an overlong line')
            return None
        try:
            line = self.buf[:end].decode('ascii')
        except UnicodeDecodeError:
            raise Refused('NATS sent a non-ASCII control line') from None
        parts = line.split()
        if not parts:
            self.buf = self.buf[end + 2:]
            return self._parse()
        op = parts[0].upper()
        body = end + 2
        try:
            if op in ('MSG', 'HMSG'):
                args = parts[1:]
                header_op = op == 'HMSG'
                counts = 2 if header_op else 1
                if len(args) not in (2 + counts, 3 + counts):
                    raise ValueError
                subject, sid = args[0], args[1]
                reply = args[2] if len(args) == 3 + counts else None
                sizes = [int(x) for x in args[-counts:]]
                total = sizes[-1]
                head = sizes[0] if header_op else 0
                if min(sizes) < 0 or head > total or total > MAX_FRAME:
                    raise ValueError
                if len(self.buf) < body + total + 2:
                    return None
                chunk = self.buf[body:body + total]
                if self.buf[body + total:body + total + 2] != b'\r\n':
                    raise ValueError
                self.buf = self.buf[body + total + 2:]
                return _frame(op, subject=subject, sid=sid, reply=reply, headers=chunk[:head], payload=chunk[head:])
        except ValueError:
            raise Refused('NATS sent a malformed message frame') from None
        self.buf = self.buf[body:]
        if op == 'INFO':
            try:
                info = json.loads(line[4:])
            except ValueError:
                raise Refused('NATS sent a malformed INFO') from None
            if not isinstance(info, dict):
                raise Refused('NATS sent a malformed INFO')
            return _frame('INFO', payload=json.dumps(info).encode())
        if op == '-ERR':
            return _frame('-ERR', text=line[4:].strip().strip("'"))
        if op in ('PING', 'PONG', '+OK'):
            return _frame(op)
        raise Refused('NATS sent an unexpected operation')

    def next_frame(self, wait):
        """The next frame, or None when `wait` seconds pass without a whole frame. Partial data stays buffered."""
        deadline = time.monotonic() + wait
        while True:
            frame = self._parse()
            if frame is not None:
                return frame
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return None
            self.sock.settimeout(remaining)
            try:
                chunk = self.sock.recv(65536)
            except socket.timeout:
                return None
            except OSError as exc:
                raise Refused(f'NATS read failed: {exc.strerror or type(exc).__name__}') from None
            if not chunk:
                raise Refused('NATS closed the connection')
            self.buf += chunk

    def expect(self, wait, what):
        frame = self.next_frame(wait)
        if frame is None:
            raise Refused(f'timed out waiting for {what}')
        if frame.kind == '-ERR':
            raise Refused(f'NATS error: {frame.text}')
        return frame

    def connect(self, user_seed):
        frame = self.expect(self.timeout, 'the NATS INFO')
        if frame.kind != 'INFO':
            raise Refused('NATS did not start with INFO')
        self.info = json.loads(frame.payload)
        # `tls_available` alone still admits a plain client, as the Gateway connects on the clone.
        if self.info.get('tls_required'):
            raise Refused('refused: the NATS server requires TLS; the proof connects in plain text only')
        nonce = self.info.get('nonce')
        if not isinstance(nonce, str) or not nonce:
            raise Refused('refused: the NATS server offers no nkey nonce')
        options = {
            'nkey': nkey_user_public(ed25519_public_key(user_seed)),
            'sig': sign_nonce(user_seed, nonce),
            'verbose': False,
            'pedantic': False,
            'headers': True,
            'no_responders': True,
            'protocol': 1,
            'name': 'orbit-proof-relay-stream',
            'lang': 'python',
            'version': '0',
        }
        self.send(b'CONNECT ' + json.dumps(options).encode() + b'\r\nPING\r\n')
        while True:
            frame = self.expect(self.timeout, 'the NATS connection to open')
            if frame.kind == 'PONG':
                break
            if frame.kind == 'PING':
                self.send(b'PONG\r\n')
        self.send(f'SUB {self.inbox}.* 1\r\n'.encode())

    def request(self, subject, payload):
        """Send one request and return (status line, headers, payload) of its reply."""
        self.n += 1
        reply = f'{self.inbox}.{self.n}'
        self.send(f'PUB {subject} {reply} {len(payload)}\r\n'.encode() + payload + b'\r\n')
        deadline = time.monotonic() + self.timeout
        while True:
            frame = self.expect(max(deadline - time.monotonic(), 0.001), 'a NATS reply')
            if frame.kind == 'PING':
                self.send(b'PONG\r\n')
            elif frame.kind in ('MSG', 'HMSG') and frame.subject == reply:
                status, headers = parse_headers(frame.headers) if frame.headers else ('', {})
                if ' 503' in status:
                    raise Refused('NATS has no responder for the JetStream API (JetStream is not running)')
                return status, headers, frame.payload

    def api(self, subject, body):
        _, _, payload = self.request(subject, json.dumps(body).encode() if body is not None else b'')
        try:
            reply = json.loads(payload)
        except ValueError:
            raise Refused('the JetStream API sent a reply that is not JSON') from None
        if not isinstance(reply, dict):
            raise Refused('the JetStream API sent an unexpected reply')
        return reply


def open_nats(args):
    """Parse the env, apply the isolation guard, then connect. Returns (nats, prefix)."""
    env = parse_env(args.env)
    host, port = guard_url(env.get('ORBIT_NATS_URL') or DEFAULT_URL, args.allow_host)
    prefix = env.get('ORBIT_SUBJECT_PREFIX') or DEFAULT_PREFIX
    if not _PREFIX_RE.match(prefix):
        raise Refused('ORBIT_SUBJECT_PREFIX is not a valid subject prefix')
    seed_value = env.get('ORBIT_NATS_SEED')
    if not seed_value:
        raise Refused('ORBIT_NATS_SEED is not set in the env file')
    user_seed = derive_user_seed(seed_value)
    nats = Nats(host, port, args.timeout)
    try:
        nats.connect(user_seed)
    except BaseException:
        nats.close()
        raise
    return nats, prefix


# --- Commands --------------------------------------------------------------------------------


def stream_info(nats, name):
    reply = nats.api(f'$JS.API.STREAM.INFO.{name}', None)
    error = reply.get('error')
    if error:
        raise Refused(f'stream {name}: {error.get("description", "error")} (code {error.get("code")})')
    state = reply.get('state')
    if not isinstance(state, dict):
        raise Refused(f'stream {name}: the info has no state')
    return state


def decode_b64(value):
    try:
        return base64.b64decode(value or '', validate=True)
    except (binascii.Error, ValueError):
        raise Refused('the stream returned a message that is not base64') from None


def matches_instance(observation, instance):
    value = observation.get('instance_id') if isinstance(observation, dict) else None
    return isinstance(value, int) and not isinstance(value, bool) and value == instance


def cmd_check(args, nats, prefix):
    name = stream_name(prefix)
    state = stream_info(nats, name)
    return {'server_id': nats.info.get('server_id'), 'stream': name, 'messages': state.get('messages')}


def cmd_read(args, nats, prefix):
    name = stream_name(prefix)
    subject = observation_subject(prefix, args.node)
    stream_info(nats, name)
    records = []
    seq = args.after_seq + 1
    while True:
        reply = nats.api(f'$JS.API.STREAM.MSG.GET.{name}', {'seq': seq, 'next_by_subj': subject})
        error = reply.get('error')
        if error:
            if error.get('code') == 404 or error.get('err_code') == 10037:
                break
            raise Refused(f'stream {name}: {error.get("description", "error")} (code {error.get("code")})')
        message = reply.get('message')
        if not isinstance(message, dict) or not isinstance(message.get('seq'), int):
            raise Refused('the stream returned a message without a sequence')
        got = message['seq']
        if got < seq or message.get('subject') != subject:
            raise Refused(f'the stream returned an unexpected message for sequence {seq}')
        seq = got + 1
        try:
            observation = json.loads(decode_b64(message.get('data')))
        except ValueError:
            raise Refused(f'stored message {got} is not JSON') from None
        if args.instance is not None and not matches_instance(observation, args.instance):
            continue
        headers = parse_headers(decode_b64(message.get('hdrs')))[1] if message.get('hdrs') else {}
        records.append({'seq': got, 'msg_id': headers.get('nats-msg-id'), 'observation': observation})
    # The cursor is the last sequence this walk proved: no message on the subject from after_seq + 1 to here is
    # missing. A message stored after the last probe has a higher sequence and comes with the next read; the
    # stream's own last_seq could already be past it and would skip it.
    return {'stream': name, 'subject': subject, 'last_seq': seq - 1, 'records': records}


def cmd_tap(args, nats, prefix):
    subject = observation_subject(prefix, args.node)
    count = 0
    # A PONG acknowledges the subscription. The final PONG drains every publication
    # already queued on this connection before the runner asked us to stop.
    ready = draining = False
    with open(args.out, 'x', encoding='utf-8') as out:
        nats.send(f'SUB {subject} 2\r\nPING\r\n'.encode())
        deadline = time.monotonic() + args.seconds
        while True:
            if args.controlled and ready and not draining and os.path.exists(args.out + '.stop'):
                nats.send(b'PING\r\n')
                draining = True
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                if args.controlled or not ready:
                    raise Refused('tap timed out before the subscription or drain completed')
                break
            frame = nats.next_frame(min(remaining, 0.25) if args.controlled else remaining)
            if frame is None:
                continue
            if frame.kind == 'PONG':
                if draining:
                    break
                ready = True
                if args.controlled:
                    with open(args.out + '.ready', 'x', encoding='ascii'):
                        pass
                continue
            if frame.kind == '-ERR':
                raise Refused(f'NATS error: {frame.text}')
            if frame.kind == 'PING':
                nats.send(b'PONG\r\n')
            elif frame.kind in ('MSG', 'HMSG') and frame.sid == '2':
                try:
                    observation = json.loads(frame.payload)
                except ValueError:
                    continue
                if not matches_instance(observation, args.instance):
                    continue
                received = datetime.datetime.now(datetime.timezone.utc).isoformat()
                out.write(json.dumps({'received_at': received, 'observation': {'event_id': observation['event_id']}}, separators=(',', ':')) + '\n')
                out.flush()
                count += 1
    return {'count': count}


def build_parser():
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument('--env', required=True, help='Gateway env file, e.g. /etc/orbit/gateway.env')
    common.add_argument('--allow-host', action='append', default=[], help='NATS host the proof may connect to (repeatable)')
    common.add_argument('--timeout', type=float, default=DEFAULT_TIMEOUT, help='socket timeout in seconds (default 10)')
    node = argparse.ArgumentParser(add_help=False)
    node.add_argument('--node', required=True)
    node.add_argument('--instance', type=int, default=None,
                      help='keep only this Instance (required for tap; read keeps every Instance without it)')
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    commands = parser.add_subparsers(dest='command', required=True)
    read = commands.add_parser('read', parents=[common, node], help='read the stored observations of one instance')
    read.add_argument('--after-seq', type=int, default=0)
    tap = commands.add_parser('tap', parents=[common, node], help='record live observations of one instance')
    tap.add_argument('--out', required=True)
    tap.add_argument('--seconds', required=True, type=float)
    tap.add_argument('--controlled', action='store_true', help='signal readiness and drain on the runner stop marker')
    commands.add_parser('check', parents=[common], help='connect and report the stream')
    return parser


COMMANDS = {'read': cmd_read, 'tap': cmd_tap, 'check': cmd_check}


def run(args):
    if args.timeout <= 0:
        raise Refused('--timeout must be positive')
    if getattr(args, 'node', None) is not None and not _NAME_RE.match(args.node):
        raise Refused('--node is not a valid node name')
    if getattr(args, 'after_seq', 0) < 0:
        raise Refused('--after-seq must not be negative')
    if args.command == 'tap' and args.instance is None:
        raise Refused('tap needs --instance')
    if getattr(args, 'seconds', 1) <= 0:
        raise Refused('--seconds must be positive')
    # The guard runs inside open_nats before any socket opens; nothing is read from the network before it.
    nats, prefix = open_nats(args)
    try:
        return COMMANDS[args.command](args, nats, prefix)
    finally:
        nats.close()


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        result = run(args)
    except Refused as exc:
        print(f'relay_stream: {exc}', file=sys.stderr)
        return 2
    except OSError as exc:
        print(f'relay_stream: I/O error: {exc.strerror or type(exc).__name__}', file=sys.stderr)
        return 2
    except Exception as exc:  # noqa: BLE001 - never echo an exception message: it could carry a secret
        print(f'relay_stream: unexpected {type(exc).__name__}', file=sys.stderr)
        return 2
    print(json.dumps(result, separators=(',', ':')))
    return 0


if __name__ == '__main__':
    sys.exit(main())

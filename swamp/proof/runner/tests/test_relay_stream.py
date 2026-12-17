"""Unit tests for the remote Conn relay stream reader, against an in-process fake NATS server."""
import base64
import contextlib
import hashlib
import hmac
import importlib.util
import io
import json
import socket
import tempfile
import threading
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[2] / 'task' / 'relay_stream.py'
SPEC = importlib.util.spec_from_file_location('relay_stream', SCRIPT)
rs = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(rs)

RAW_SEED = bytes(range(32))
SEED = 'base64:' + base64.b64encode(RAW_SEED).decode()
USER_SEED = hmac.new(RAW_SEED, b'orbit-nats-user:gateway', hashlib.sha256).digest()
NODE = 'app-dev'
PREFIX = 'orbit'
SUBJECT = f'{PREFIX}.agent.{NODE}.conn_observations'
STREAM = 'ORBIT_CONN_OBSERVATIONS'
NONCE = 'nonce-ABCDEF123456'


def observation(instance, event_id, kind='turn_finished'):
    return {'instance_id': instance, 'event_id': event_id, 'thread_id': 't', 'project_id': 'p',
            'delegated': False, 'occurred_at': '2026-12-17T00:00:00Z', 'initial': False, 'type': kind}


def hdrs(msg_id):
    return f'NATS/1.0\r\nNats-Msg-Id: {msg_id}\r\n\r\n'.encode()


class FakeNats:
    """A one-connection-at-a-time NATS server that requires a valid nkey signature."""

    def __init__(self, messages=(), last_seq=None, push=(), tls=False, tls_available=False):
        self.messages = list(messages)  # (seq, subject, data bytes, header bytes or b'')
        self.last_seq = last_seq if last_seq is not None else max([m[0] for m in self.messages] or [0])
        self.push = list(push)  # (subject, payload, with_headers)
        self.tls = tls
        self.tls_available = tls_available
        self.connect = None
        self.signature_ok = False
        self.errors = []
        self.closing = False
        self.listener = socket.socket()
        self.listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.listener.bind(('127.0.0.1', 0))
        self.listener.listen(4)
        self.port = self.listener.getsockname()[1]
        self.thread = threading.Thread(target=self.serve, daemon=True)
        self.thread.start()

    def close(self):
        self.closing = True
        with contextlib.suppress(OSError):  # wake the blocked accept()
            socket.create_connection(('127.0.0.1', self.port), 1).close()
        self.listener.close()
        self.thread.join(timeout=5)

    def serve(self):
        while True:
            try:
                conn, _ = self.listener.accept()
            except OSError:
                return
            if self.closing:
                conn.close()
                return
            try:
                self.handle(conn)
            except Exception as exc:  # noqa: BLE001
                self.errors.append(repr(exc))
            finally:
                conn.close()

    def handle(self, conn):
        info = {'server_id': 'FAKESERVER', 'nonce': NONCE, 'headers': True, 'jetstream': True}
        if self.tls:
            info['tls_required'] = True
        if self.tls_available:
            info['tls_available'] = True
        conn.sendall(b'INFO ' + json.dumps(info).encode() + b'\r\n')
        reader = conn.makefile('rb')
        subs = {}
        while True:
            line = reader.readline()
            if not line:
                return
            parts = line.decode().strip().split(' ')
            op = parts[0].upper()
            if op == 'CONNECT':
                self.connect = json.loads(line[len('CONNECT '):])
                public = rs.nkey_user_decode(self.connect['nkey'])
                sig = base64.urlsafe_b64decode(self.connect['sig'] + '==')
                self.signature_ok = rs.ed25519_verify(public, NONCE.encode(), sig)
                if not self.signature_ok:
                    conn.sendall(b"-ERR 'Authorization Violation'\r\n")
                    return
            elif op == 'PING':
                conn.sendall(b'PONG\r\n')
            elif op == 'PONG':
                pass
            elif op == 'SUB':
                subs[parts[-1]] = parts[1]
                if parts[1] == SUBJECT:
                    for subject, payload, with_headers in self.push:
                        self.deliver(conn, subject, parts[-1], payload, with_headers)
            elif op == 'PUB':
                size = int(parts[-1])
                payload = reader.read(size + 2)[:size]
                self.api(conn, parts[1], parts[2], payload)

    def deliver(self, conn, subject, sid, payload, with_headers):
        if with_headers:
            head = hdrs('x')
            frame = f'HMSG {subject} {sid} {len(head)} {len(head) + len(payload)}\r\n'.encode() + head + payload + b'\r\n'
        else:
            frame = f'MSG {subject} {sid} {len(payload)}\r\n'.encode() + payload + b'\r\n'
        conn.sendall(frame)

    def reply(self, conn, reply, body, split=False):
        payload = json.dumps(body).encode()
        frame = f'MSG {reply} 1 {len(payload)}\r\n'.encode() + payload + b'\r\n'
        if split:
            mid = len(frame) // 2
            conn.sendall(frame[:mid])
            threading.Event().wait(0.05)
            conn.sendall(frame[mid:])
        else:
            conn.sendall(frame)

    def api(self, conn, subject, reply, payload):
        if subject == f'$JS.API.STREAM.INFO.{STREAM}':
            state = {'messages': len(self.messages), 'first_seq': 1, 'last_seq': self.last_seq}
            self.reply(conn, reply, {'type': 'io.nats.jetstream.api.v1.stream_info_response',
                                     'config': {'name': STREAM}, 'state': state})
        elif subject == f'$JS.API.STREAM.MSG.GET.{STREAM}':
            req = json.loads(payload)
            for seq, subj, data, header in self.messages:
                if seq >= req['seq'] and subj == req['next_by_subj']:
                    message = {'subject': subj, 'seq': seq, 'data': base64.b64encode(data).decode(),
                               'time': '2026-12-17T00:00:00Z'}
                    if header:
                        message['hdrs'] = base64.b64encode(header).decode()
                    self.reply(conn, reply, {'type': 'io.nats.jetstream.api.v1.stream_msg_get_response',
                                             'message': message}, split=(seq == 2))
                    return
            self.reply(conn, reply, {'error': {'code': 404, 'err_code': 10037, 'description': 'no message found'}})
        else:
            self.reply(conn, reply, {'error': {'code': 503, 'description': 'unknown'}})


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        self.servers = []

    def server(self, **kwargs):
        server = FakeNats(**kwargs)
        self.servers.append(server)
        self.addCleanup(server.close)
        return server

    def env(self, server=None, url=None, extra='', seed=SEED):
        url = url or f'nats://127.0.0.1:{server.port}'
        path = self.dir / 'gateway.env'
        path.write_text(f'# comment\nORBIT_NATS_URL="{url}"\nORBIT_SUBJECT_PREFIX={PREFIX}\n'
                        f"ORBIT_NATS_SEED='{seed}'\n{extra}")
        return str(path)

    def run_cli(self, *argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                code = rs.main(list(argv))
            except SystemExit as exc:
                code = exc.code
        return code, out.getvalue(), err.getvalue()

    def assert_no_secrets(self, *texts):
        secrets_ = [SEED, SEED[len('base64:'):], USER_SEED.hex(), base64.b64encode(USER_SEED).decode(), NONCE,
                    base64.b64encode(RAW_SEED).decode()]
        for text in texts:
            for secret in secrets_:
                self.assertNotIn(secret, text)


class CryptoTests(unittest.TestCase):
    VECTORS = [
        ('9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60',
         'd75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a', '',
         'e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b'),
        ('4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb',
         '3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c', '72',
         '92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00'),
    ]

    def test_rfc8032_vectors(self):
        for secret, public, message, signature in self.VECTORS:
            secret, public, message, signature = map(bytes.fromhex, (secret, public, message, signature))
            self.assertEqual(rs.ed25519_public_key(secret), public)
            self.assertEqual(rs.ed25519_sign(secret, message), signature)
            self.assertTrue(rs.ed25519_verify(public, message, signature))

    def test_verify_rejects_tampering(self):
        secret, public, message, signature = map(bytes.fromhex, self.VECTORS[1])
        self.assertFalse(rs.ed25519_verify(public, b'73', signature))
        bad = bytes([signature[0] ^ 1]) + signature[1:]
        self.assertFalse(rs.ed25519_verify(public, message, bad))
        self.assertFalse(rs.ed25519_verify(public, message, signature[:63]))

    def test_nkey_encoding_round_trip(self):
        public = rs.ed25519_public_key(USER_SEED)
        encoded = rs.nkey_user_public(public)
        self.assertTrue(encoded.startswith('U'))
        self.assertEqual(len(encoded), 56)
        self.assertNotIn('=', encoded)
        self.assertEqual(rs.nkey_user_decode(encoded), public)
        flipped = encoded[:-1] + ('A' if encoded[-1] != 'A' else 'B')
        with self.assertRaises(ValueError):
            rs.nkey_user_decode(flipped)
        with self.assertRaises(ValueError):
            rs.nkey_user_decode('A' + encoded[1:])

    def test_crc16_xmodem_check_value(self):
        self.assertEqual(rs.crc16_xmodem(b'123456789'), 0x31C3)

    def test_seed_derivation_is_deterministic(self):
        self.assertEqual(rs.derive_user_seed(SEED), USER_SEED)
        self.assertEqual(rs.derive_user_seed(SEED), rs.derive_user_seed(SEED))
        other = 'base64:' + base64.b64encode(bytes(range(1, 33))).decode()
        self.assertNotEqual(rs.derive_user_seed(other), USER_SEED)

    def test_seed_derivation_rejects_bad_seeds(self):
        for bad in ('', 'AAAA', 'base64:AAAA', 'base64:!!!', 'base64:' + base64.b64encode(b'x' * 33).decode()):
            with self.assertRaises(rs.Refused) as ctx:
                rs.derive_user_seed(bad)
            self.assertNotIn(bad[7:] or 'zzzz', str(ctx.exception) if len(bad) > 7 else '')

    def test_stream_and_subject_names(self):
        self.assertEqual(rs.stream_name('orbit'), 'ORBIT_CONN_OBSERVATIONS')
        self.assertEqual(rs.stream_name('my-fleet'), 'MY_FLEET_CONN_OBSERVATIONS')
        self.assertEqual(rs.observation_subject('orbit', 'app-dev'), 'orbit.agent.app-dev.conn_observations')


class GuardTests(Base):
    def test_unit_guard(self):
        self.assertEqual(rs.guard_url('nats://127.0.0.1:4222', ['127.0.0.1']), ('127.0.0.1', 4222))
        self.assertEqual(rs.guard_url('nats://10.232.2.11', ['127.0.0.1', '10.232.2.11']), ('10.232.2.11', 4222))
        for url, hosts in [('nats://10.0.0.9:4222', ['127.0.0.1']), ('tls://127.0.0.1:4222', ['127.0.0.1']),
                           ('http://127.0.0.1', ['127.0.0.1']), ('nats://u:p@127.0.0.1:4222', ['127.0.0.1']),
                           ('nats://127.0.0.1:4222', []), ('127.0.0.1:4222', ['127.0.0.1'])]:
            with self.assertRaises(rs.Refused):
                rs.guard_url(url, hosts)

    def refused(self, env, *extra):
        code, out, err = self.run_cli('check', '--env', env, *extra)
        self.assertEqual(code, 2)
        self.assertEqual(out, '')
        self.assert_no_secrets(out, err)
        return err

    def test_host_not_allowed_never_connects(self):
        server = self.server()
        env = self.env(url='nats://203.0.113.9:4222')
        err = self.refused(env, '--allow-host', '127.0.0.1')
        self.assertIn('not one of the allowed hosts', err)
        self.assertIsNone(server.connect)

    def test_no_allow_host(self):
        server = self.server()
        err = self.refused(self.env(server))
        self.assertIn('--allow-host', err)
        self.assertIsNone(server.connect)

    def test_tls_scheme(self):
        err = self.refused(self.env(url='tls://127.0.0.1:4222'), '--allow-host', '127.0.0.1')
        self.assertIn('nats://', err)

    def test_server_that_only_offers_tls_admits_the_plain_proof(self):
        server = self.server(tls_available=True)
        code, out, err = self.run_cli('check', '--env', self.env(server), '--allow-host', '127.0.0.1')
        self.assertEqual(code, 0, err)
        self.assertTrue(server.signature_ok)

    def test_server_requiring_tls_is_refused(self):
        server = self.server(tls=True)
        err = self.refused(self.env(server), '--allow-host', '127.0.0.1')
        self.assertIn('TLS', err)
        self.assertIsNone(server.connect)

    def test_malformed_env_files(self):
        path = self.dir / 'gateway.env'
        for text in ('this is not an env line\n', 'ORBIT_NATS_SEED="topsecretvalue\n', 'ORBIT_NATS_URL=nats://127.0.0.1:1\n'):
            path.write_text(text)
            code, out, err = self.run_cli('check', '--env', str(path), '--allow-host', '127.0.0.1')
            self.assertEqual(code, 2)
            self.assertEqual(out, '')
            self.assertNotIn('topsecretvalue', err)
            self.assertNotIn('not an env line', err)
        code, _, err = self.run_cli('check', '--env', str(self.dir / 'missing.env'), '--allow-host', '127.0.0.1')
        self.assertEqual(code, 2)
        self.assertIn('cannot read', err)

    def test_bad_seed_in_env(self):
        err = self.refused(self.env(url='nats://127.0.0.1:1', seed='base64:AAAA'), '--allow-host', '127.0.0.1')
        self.assertIn('32 bytes', err)
        self.assertNotIn('AAAA', err)

    def test_env_parser_quotes(self):
        path = self.dir / 'q.env'
        path.write_text('A="x y"\nB=\'z\'\nexport C=plain\n\n# c\nD=\n')
        self.assertEqual(rs.parse_env(str(path)), {'A': 'x y', 'B': 'z', 'C': 'plain', 'D': ''})


class ReadTests(Base):
    def messages(self):
        return [
            (1, SUBJECT, json.dumps(observation(7, 'e1')).encode(), hdrs(f'{SUBJECT}:7:e1')),
            (2, SUBJECT, json.dumps(observation(7, 'e2')).encode(), hdrs(f'{SUBJECT}:7:e2')),
            (3, SUBJECT, json.dumps(observation(8, 'e3')).encode(), hdrs(f'{SUBJECT}:8:e3')),
            (4, f'{PREFIX}.agent.other.conn_observations', json.dumps(observation(7, 'e4')).encode(), b''),
            (5, SUBJECT, json.dumps(observation(7, 'e5', 'work_settled')).encode(), b''),
            (6, SUBJECT, json.dumps(observation(7, 'e6')).encode(), hdrs(f'{SUBJECT}:7:e6')),
        ]

    def read(self, server, *extra):
        return self.run_cli('read', '--env', self.env(server), '--node', NODE, '--instance', '7',
                            '--allow-host', '127.0.0.1', *extra)

    def test_check(self):
        server = self.server(messages=self.messages())
        code, out, err = self.run_cli('check', '--env', self.env(server), '--allow-host', '127.0.0.1')
        self.assertEqual(code, 0, err)
        self.assertEqual(json.loads(out), {'server_id': 'FAKESERVER', 'stream': STREAM, 'messages': 6})
        self.assertTrue(server.signature_ok)
        self.assertEqual(server.errors, [])
        self.assertEqual(server.connect['nkey'], rs.nkey_user_public(rs.ed25519_public_key(USER_SEED)))
        self.assertEqual(server.connect['name'], 'orbit-proof-relay-stream')
        self.assertTrue(server.connect['headers'] and server.connect['no_responders'])
        self.assertEqual(server.connect['protocol'], 1)
        self.assert_no_secrets(out, err)

    def test_read_all_filtered_by_instance(self):
        server = self.server(messages=self.messages())
        code, out, err = self.read(server)
        self.assertEqual(code, 0, err)
        result = json.loads(out)
        self.assertEqual((result['stream'], result['subject'], result['last_seq']), (STREAM, SUBJECT, 6))
        self.assertEqual([r['seq'] for r in result['records']], [1, 2, 5, 6])
        self.assertEqual([r['msg_id'] for r in result['records']],
                         [f'{SUBJECT}:7:e1', f'{SUBJECT}:7:e2', None, f'{SUBJECT}:7:e6'])
        self.assertEqual([r['observation']['event_id'] for r in result['records']], ['e1', 'e2', 'e5', 'e6'])
        self.assertEqual(server.errors, [])
        self.assert_no_secrets(out, err)

    def test_read_without_instance_keeps_every_instance(self):
        server = self.server(messages=self.messages())
        code, out, err = self.run_cli('read', '--env', self.env(server), '--node', NODE, '--allow-host', '127.0.0.1')
        self.assertEqual(code, 0, err)
        self.assertEqual([r['seq'] for r in json.loads(out)['records']], [1, 2, 3, 5, 6])

    def test_cursor_never_passes_an_unread_message(self):
        # The stream reports a later last_seq than the walk proved (a message stored after the last probe, or on
        # another node's subject): the cursor stays at the last sequence the walk saw on this subject.
        server = self.server(messages=self.messages(), last_seq=9)
        code, out, err = self.read(server)
        self.assertEqual(code, 0, err)
        self.assertEqual(json.loads(out)['last_seq'], 6)
        code, out, err = self.read(server, '--after-seq', '6')
        self.assertEqual(code, 0, err)
        self.assertEqual(json.loads(out)['last_seq'], 6)

    def test_tap_needs_an_instance(self):
        server = self.server(messages=self.messages())
        code, out, err = self.run_cli('tap', '--env', self.env(server), '--node', NODE, '--out',
                                      str(self.dir / 'tap.jsonl'), '--seconds', '1', '--allow-host', '127.0.0.1')
        self.assertEqual((code, out), (2, ''))
        self.assertIn('tap needs --instance', err)

    def test_read_after_seq(self):
        server = self.server(messages=self.messages())
        code, out, err = self.read(server, '--after-seq', '2')
        self.assertEqual(code, 0, err)
        self.assertEqual([r['seq'] for r in json.loads(out)['records']], [5, 6])

    def test_read_nothing_past_last_seq(self):
        server = self.server(messages=self.messages())
        code, out, err = self.read(server, '--after-seq', '6')
        self.assertEqual(code, 0, err)
        self.assertEqual(json.loads(out)['records'], [])

    def test_read_other_instance_has_no_records(self):
        server = self.server(messages=self.messages())
        code, out, _ = self.run_cli('read', '--env', self.env(server), '--node', NODE, '--instance', '99',
                                    '--allow-host', '127.0.0.1')
        self.assertEqual(code, 0)
        self.assertEqual(json.loads(out)['records'], [])

    def test_stored_message_not_json_fails(self):
        server = self.server(messages=[(1, SUBJECT, b'not json', b'')])
        code, out, err = self.read(server)
        self.assertEqual(code, 2)
        self.assertEqual(out, '')
        self.assertIn('not JSON', err)

    def test_missing_stream_fails(self):
        server = self.server(messages=[])
        server.api = lambda conn, subject, reply, payload: server.reply(
            conn, reply, {'error': {'code': 404, 'err_code': 10059, 'description': 'stream not found'}})
        code, out, err = self.read(server)
        self.assertEqual(code, 2)
        self.assertEqual(out, '')
        self.assertIn('stream not found', err)

    def test_nats_error_on_bad_signature(self):
        server = self.server(messages=[])
        # A seed that derives another key still signs correctly, so force a bad signature by closing the check.
        original = rs.sign_nonce
        rs.sign_nonce = lambda seed, nonce: original(seed, nonce + 'x')
        self.addCleanup(setattr, rs, 'sign_nonce', original)
        code, out, err = self.run_cli('check', '--env', self.env(server), '--allow-host', '127.0.0.1')
        self.assertEqual(code, 2)
        self.assertIn('Authorization Violation', err)
        self.assert_no_secrets(out, err)

    def test_timeout_on_silent_server(self):
        listener = socket.socket()
        listener.bind(('127.0.0.1', 0))
        listener.listen(1)
        self.addCleanup(listener.close)
        env = self.env(url=f'nats://127.0.0.1:{listener.getsockname()[1]}')
        code, out, err = self.run_cli('check', '--env', env, '--allow-host', '127.0.0.1', '--timeout', '0.3')
        self.assertEqual(code, 2)
        self.assertIn('timed out', err)


class TapTests(Base):
    def test_tap_writes_matching_lines(self):
        push = [
            (SUBJECT, json.dumps(observation(7, 'a')).encode(), False),
            (SUBJECT, json.dumps(observation(8, 'b')).encode(), False),
            (SUBJECT, json.dumps(observation(7, 'c')).encode(), True),
            (SUBJECT, b'garbage', False),
        ]
        server = self.server(push=push)
        out_file = self.dir / 'tap.jsonl'
        code, out, err = self.run_cli('tap', '--env', self.env(server), '--node', NODE, '--instance', '7',
                                      '--out', str(out_file), '--seconds', '0.6', '--allow-host', '127.0.0.1')
        self.assertEqual(code, 0, err)
        self.assertEqual(json.loads(out), {'count': 2})
        lines = [json.loads(line) for line in out_file.read_text().splitlines()]
        self.assertEqual([l['observation']['event_id'] for l in lines], ['a', 'c'])
        for line in lines:
            self.assertIn('T', line['received_at'])
        self.assertEqual(server.errors, [])
        self.assert_no_secrets(out, err, out_file.read_text())

    def test_controlled_tap_acknowledges_subscription_and_drains_before_success(self):
        server = self.server(push=[(SUBJECT, json.dumps(observation(7, 'a')).encode(), True)])
        out_file = self.dir / 'tap.jsonl'
        Path(str(out_file) + '.stop').touch()
        code, out, err = self.run_cli('tap', '--env', self.env(server), '--node', NODE, '--instance', '7',
                                      '--out', str(out_file), '--controlled', '--seconds', '2',
                                      '--allow-host', '127.0.0.1')
        self.assertEqual(code, 0, err)
        self.assertTrue(Path(str(out_file) + '.ready').exists())
        self.assertEqual(json.loads(out), {'count': 1})
        self.assertEqual(json.loads(out_file.read_text())['observation'], {'event_id': 'a'})

    def test_controlled_tap_timeout_is_not_a_success(self):
        server = self.server()
        code, out, err = self.run_cli('tap', '--env', self.env(server), '--node', NODE, '--instance', '7',
                                      '--out', str(self.dir / 'tap.jsonl'), '--controlled', '--seconds', '0.2',
                                      '--allow-host', '127.0.0.1')
        self.assertEqual(code, 2)
        self.assertIn('timed out', err)

    def test_tap_guard_refuses_before_writing(self):
        out_file = self.dir / 'tap.jsonl'
        code, _, err = self.run_cli('tap', '--env', self.env(url='nats://203.0.113.9:4222'), '--node', NODE,
                                    '--instance', '7', '--out', str(out_file), '--seconds', '0.2',
                                    '--allow-host', '127.0.0.1')
        self.assertEqual(code, 2)
        self.assertFalse(out_file.exists())


if __name__ == '__main__':
    unittest.main()

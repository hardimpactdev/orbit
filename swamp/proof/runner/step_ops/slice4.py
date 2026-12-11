"""Proof steps for the NATS realtime listener and portable Instance seeds."""

import json
import shlex
import time

import registry


# Run inside the selected guest, so NATS sees its network address. The grant travels on stdin.
NATS_WEBSOCKET = r'''
import base64, hashlib, json, os, socket, ssl, struct, sys, urllib.parse

request = json.load(sys.stdin)
url = urllib.parse.urlsplit(request['url'])
with socket.create_connection((url.hostname, url.port or (443 if url.scheme == 'wss' else 80)), timeout=10) as raw:
    sock = ssl.create_default_context().wrap_socket(raw, server_hostname=url.hostname) if url.scheme == 'wss' else raw
    with sock, sock.makefile('rb') as wire:
        key = base64.b64encode(os.urandom(16)).decode()
        path = url.path or '/'
        if url.query:
            path += '?' + url.query
        sock.sendall((f'GET {path} HTTP/1.1\r\nHost: {url.netloc}\r\n'
                      'Upgrade: websocket\r\nConnection: Upgrade\r\n'
                      f'Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n').encode())
        status = wire.readline().split()[1]
        headers = {}
        for line in iter(wire.readline, b'\r\n'):
            if not line:
                raise EOFError('incomplete WebSocket upgrade')
            name, value = line.split(b':', 1)
            headers[name.lower()] = value.strip()
        expected = base64.b64encode(hashlib.sha1((key + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').encode()).digest())
        if status != b'101' or headers.get(b'sec-websocket-accept') != expected:
            raise ValueError(f'WebSocket upgrade returned HTTP {status.decode()}')

        def receive():
            flags, length = wire.read(2)
            if length == 126:
                length = struct.unpack('!H', wire.read(2))[0]
            elif length == 127:
                length = struct.unpack('!Q', wire.read(8))[0]
            if length > 65536:
                raise ValueError('oversized NATS response')
            return flags & 15, wire.read(length)

        def send(data):
            mask = os.urandom(4)
            length = bytes([128 | len(data)]) if len(data) < 126 else b'\xfe' + struct.pack('!H', len(data))
            sock.sendall(b'\x82' + length + mask + bytes(value ^ mask[i % 4] for i, value in enumerate(data)))

        opcode, info = receive()
        if opcode != 2 or not info.startswith(b'INFO '):
            raise ValueError('expected NATS INFO on the WebSocket')
        options = {'protocol': 1, 'verbose': True}
        if request.get('token'):
            options['auth_token'] = request['token']
        command = 'CONNECT ' + json.dumps(options) + '\r\n'
        if request.get('subject'):
            command += 'SUB ' + request['subject'] + ' 1\r\n'
        send((command + 'PING\r\n').encode())
        pending = b''
        while True:
            opcode, payload = receive()
            if opcode not in (0, 2):
                raise ValueError('NATS closed before returning an authentication result')
            pending += payload
            while b'\r\n' in pending:
                line, pending = pending.split(b'\r\n', 1)
                if line.startswith(b'-ERR'):
                    print(json.dumps({'accepted': False, 'authorization_error': b'Authorization' in line or b'Authentication' in line}))
                    sys.exit(0)
                if line == b'PONG':
                    print(json.dumps({'accepted': True}))
                    sys.exit(0)
'''.strip()


@registry.step('realtime_socket', ('expect',), {'url', 'accepted'},
               {'on', 'token', 'subject', 'expires_at'}, lock='read', names_node=True)
def realtime_socket(run, args):
    node = args.get('on', 'gateway')
    if 'expires_at' in args and not 870 <= args['expires_at'] - int(time.time()) <= 900:
        return ['realtime_socket: grant must expire in approximately 15 minutes']
    payload = {key: args[key] for key in ('url', 'token', 'subject') if key in args}
    done = run.fleet.sh(node, shlex.join(['python3', '-I', '-c', NATS_WEBSOCKET]),
                        timeout=15, stdin_text=json.dumps(payload), read=True)
    if done.returncode:
        return [f'realtime_socket {node}: {done.stderr.strip().splitlines()[-1] if done.stderr else "probe failed"}']
    reply = json.loads(done.stdout)
    run.calls += 1
    run.evidence_text(f'realtime-{run.calls}.json', json.dumps({
        'source': node, 'url': args['url'], 'sent_grant': 'token' in args, 'reply': reply,
    }, indent=2))
    if reply['accepted'] != args['accepted'] or (not reply['accepted'] and not reply['authorization_error']):
        return [f'realtime_socket {node}: expected accepted={args["accepted"]}, got {reply}']
    return []


EXPORT_SEED = r'''
set -eu
umask 077
work=$(mktemp -d /var/tmp/orbit-proof-seed.XXXXXX)
trap 'incus --project orbit-instances delete "$2" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
incus --project orbit-instances copy "$1" "$2" >&2
devices=$(incus --project orbit-instances config device list "$2")
if ! printf '%s\n' "$devices" | grep -qx root; then
  incus --project orbit-instances config device override "$2" root >&2
fi
for device in $devices; do
  if [ "$device" != root ]; then
    incus --project orbit-instances config device remove "$2" "$device" >&2
  fi
done
incus --project orbit-instances export "$2" "$work/seed.tar.zst" --instance-only --compression zstd >&2
curl --silent --show-error --noproxy '*' --header 'Content-Type: application/octet-stream' \
  --data-binary "@$work/seed.tar.zst" --write-out '\n%{http_code}' "$3"
'''.strip()


@registry.step('seed_archive_fixture', ('setup',), {'as', 'container', 'snapshot'},
               lock='global', binds=lambda args: (args['as'],))
def seed_archive_fixture(run, args):
    from steps import record_evidence

    path = '/api/v1/seed-archives'
    request = {'method': 'POST', 'path': path, 'as': 'app-dev',
               'fixture': f'{args["container"]}/{args["snapshot"]}'}
    stage = f'proof-archive-{args["container"]}'
    command = shlex.join(['bash', '-c', EXPORT_SEED, 'export-seed', request['fixture'], stage,
                          run.fleet.gateway_url + path])
    done = run.fleet.sh('app-dev', command, timeout=600)
    if done.returncode:
        return [f'seed_archive_fixture: export or upload failed: {done.stderr.strip()[-300:]}']
    body, _, status = done.stdout.rpartition('\n')
    reply = {'status': int(status), 'body': json.loads(body)}
    record_evidence(run, 'seed-archive', request, reply)
    if reply['status'] != 201:
        return [f'seed_archive_fixture: POST {path} returned {status}']
    run.names[args['as']] = reply['body']['data']
    return []

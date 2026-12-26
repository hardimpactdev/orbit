#!/usr/bin/python3 -I
"""A stand-in for Vaultwarden and for the Bitwarden CLI, for one disposable proof world. Standard library only.

The Gateway publishes database credentials through the CLI its host pins (`ORBIT_BW_PATH` and `ORBIT_BW_SHA256`). Orbit
pins no release of that CLI, so a proof world pins this file. What stays real is everything the Gateway does around it:
the digest check, the private folder in memory, the empty environment, secrets that travel only by environment and
stdin, the order of the commands and the clean-up. What it cannot show is Bitwarden's own encryption.

As a CLI (`bw --nointeraction --raw COMMAND ...`) it refuses, with the exit status in brackets, to run anywhere but in a
0700 folder in memory that is its home (91), with a flag missing (92), with arguments the real one does not take (93), or
with a variable it did not expect, which is how a leaked secret would look (94). It talks to the server its `config` names.

As a server (`vault.py serve PORT DIR`) it answers over TLS with DIR/host.crt. DIR/vault.json is read for every request:
{"account", "client_id", "client_secret", "master_password", "organization", "collections": [UUID], "refuse": [COMMAND]}
`GET /__stub/state` lists the commands it served and its items, each secret as a SHA-256 digest only.
"""
import base64
import hashlib
import http.server
import json
import os
import secrets
import ssl
import stat
import sys
import threading
import urllib.error
import urllib.request
import uuid

HOME_VARIABLES = ('BITWARDENCLI_APPDATA_DIR', 'HOME', 'TMPDIR', 'XDG_RUNTIME_DIR')
SECRETS = {
    'config': (), 'logout': (), 'login': ('BW_CLIENTID', 'BW_CLIENTSECRET'), 'unlock': ('ORBIT_BW_MASTER_PASSWORD',),
}
UNLOCKED = ('status', 'sync', 'list', 'create', 'edit', 'delete')


def refuse(code):
    raise SystemExit(code)


def in_memory(folder):
    """Whether `folder` lies on a tmpfs, by the mount that holds it."""
    best = ('', '')
    with open('/proc/self/mounts', encoding='utf-8') as mounts:
        for line in mounts:
            _, at, kind = line.split()[:3]
            if (folder + '/').startswith(at.rstrip('/') + '/') and len(at) >= len(best[0]):
                best = (at, kind)
    return best[1] == 'tmpfs'


def arguments_fit(command, args):
    def is_uuid(text):
        try:
            return str(uuid.UUID(text)) == text
        except ValueError:
            return False

    if command == 'config':
        return len(args) == 2 and args[0] == 'server' and args[1].startswith('https://')
    if command == 'list':
        return args == ['collections'] or (args[:2] == ['items', '--collectionid'] and len(args) in (3, 4)
                                           and is_uuid(args[2]) and args[3:] in ([], ['--trash']))
    if command in ('edit', 'delete'):
        return len(args) >= 2 and args[0] == 'item' and is_uuid(args[1]) and args[2:] == (['--permanent'] if command == 'delete' else [])
    return args == {'login': ['--apikey'], 'unlock': ['--passwordenv', 'ORBIT_BW_MASTER_PASSWORD'], 'status': [],
                    'sync': ['--force'], 'create': ['item'], 'logout': []}.get(command)


def check_environment(command, environment, folder):
    held = SECRETS.get(command, ('BW_SESSION',))
    expected = {*HOME_VARIABLES, 'NODE_EXTRA_CA_CERTS', *held}
    # Python adds the locale it coerced to.
    if set(environment) - {'LC_CTYPE'} != expected or any(environment[name] != folder for name in HOME_VARIABLES):
        refuse(94)
    if not all(environment[name] for name in held):
        refuse(94)


def cli(argv, environment, read=None):
    folder = os.getcwd()
    mode = os.stat(folder)
    if (stat.S_IMODE(mode.st_mode) != 0o700 or mode.st_uid != os.getuid() or not in_memory(folder)
            or environment.get('BITWARDENCLI_APPDATA_DIR') != folder):
        refuse(91)
    if argv[:2] != ['--nointeraction', '--raw'] or len(argv) < 3:
        refuse(92)
    command, args = argv[2], argv[3:]
    if command not in (*SECRETS, *UNLOCKED) or not arguments_fit(command, args):
        refuse(93)
    check_environment(command, environment, folder)
    body = (read or sys.stdin.read)()
    if bool(body) != (command in ('create', 'edit')):
        refuse(95)
    kept = os.path.join(folder, 'data.json')
    if command == 'config':
        with open(kept, 'w', encoding='utf-8') as file:
            json.dump({'server': args[1]}, file)
        return ''
    with open(kept, encoding='utf-8') as file:
        data = json.load(file)
    ask = {'command': command, 'args': args, 'token': data.get('token'), 'session': environment.get('BW_SESSION'),
           'body': json.loads(base64.b64decode(body)) if body else None}
    if command == 'login':
        ask.update(client_id=environment['BW_CLIENTID'], client_secret=environment['BW_CLIENTSECRET'])
    if command == 'unlock':
        ask['master_password'] = environment['ORBIT_BW_MASTER_PASSWORD']
    context = ssl.create_default_context(cafile=environment['NODE_EXTRA_CA_CERTS'])
    # Node, which the real CLI runs on, does not ask a CA for the extensions Python's strict mode wants.
    context.verify_flags &= ~ssl.VERIFY_X509_STRICT
    request = urllib.request.Request(data['server'].rstrip('/') + '/bw', json.dumps(ask).encode(), {'Content-Type': 'application/json'})
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPSHandler(context=context))
    try:
        with opener.open(request, timeout=20) as reply:
            answer = json.load(reply)
    except (urllib.error.URLError, OSError):
        refuse(1)
    if command == 'login':
        with open(kept, 'w', encoding='utf-8') as file:
            json.dump({**data, 'token': answer['token']}, file)
        return ''
    return '' if answer is None else answer if isinstance(answer, str) else json.dumps(answer)


class Denied(Exception):
    pass


class Vault:
    """One organization's items, for the sessions that logged in and unlocked."""

    def __init__(self, settings):
        self.settings = settings
        self.lock = threading.Lock()
        self.items = {}
        self.trash = set()
        self.tokens = {}
        self.served = []

    def answer(self, ask):
        settings, command = self.settings(), ask['command']
        with self.lock:
            self.served.append(command)
            if command in settings.get('refuse', []):
                raise Denied
            if command == 'login':
                if (ask['client_id'], ask['client_secret']) != (settings['client_id'], settings['client_secret']):
                    raise Denied
                token = secrets.token_hex(16)
                self.tokens[token] = None
                return {'token': token}
            if ask['token'] not in self.tokens:
                raise Denied
            if command == 'logout':
                del self.tokens[ask['token']]
                return None
            if command == 'unlock':
                if ask['master_password'] != settings['master_password']:
                    raise Denied
                self.tokens[ask['token']] = secrets.token_urlsafe(24).replace('-', '+').replace('_', '/')
                return self.tokens[ask['token']]
            if not ask['session'] or ask['session'] != self.tokens[ask['token']]:
                raise Denied
            return self.unlocked(settings, command, ask['args'], ask['body'])

    def unlocked(self, settings, command, args, body):
        if command == 'status':
            return {'userEmail': settings['account'], 'status': 'unlocked'}
        if command == 'sync':
            return None
        if args == ['collections']:
            return [{'id': each, 'organizationId': settings['organization'], 'name': 'Orbit'} for each in settings['collections']]
        if command == 'list':
            return [item for key, item in self.items.items()
                    if args[2] in item['collectionIds'] and (key in self.trash) == ('--trash' in args)]
        if command == 'create':
            if not set(body['collectionIds']) <= set(settings['collections']):
                raise Denied
            key = str(uuid.uuid4())
            self.items[key] = {**body, 'id': key}
            return self.items[key]
        if args[1] not in self.items:
            raise Denied
        if command == 'edit':
            self.items[args[1]] = {**self.items[args[1]], **body, 'id': args[1]}
            return self.items[args[1]]
        del self.items[args[1]]
        self.trash.discard(args[1])
        return None

    def seed(self, item):
        """An item somebody else put there, or an edit made by hand. `trash` moves it to the trash."""
        with self.lock:
            key = item.setdefault('id', str(uuid.uuid4()))
            trash = item.pop('trash', False)
            self.items[key] = {**self.items.get(key, {}), **item}
            (self.trash.add if trash else self.trash.discard)(key)
            return key

    def state(self):
        def shown(field):
            value = field['value']
            return hashlib.sha256(value.encode()).hexdigest() if field['type'] == 1 else value

        with self.lock:
            return {'served': list(self.served), 'open': len(self.tokens),
                    'items': [{'id': key, 'name': item['name'], 'trash': key in self.trash,
                               'fields': {field['name']: shown(field) for field in item.get('fields', [])}}
                              for key, item in sorted(self.items.items())]}


def handler(vault):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def answer(self, status, body):
            data = json.dumps(body).encode()
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            self.answer(200, vault.state()) if self.path == '/__stub/state' else self.answer(404, None)

        def do_POST(self):
            ask = json.loads(self.rfile.read(int(self.headers.get('Content-Length') or 0)))
            if self.path == '/__stub/item':
                return self.answer(200, vault.seed(ask))
            if self.path != '/bw':
                return self.answer(404, None)
            try:
                return self.answer(200, vault.answer(ask))
            except Denied:
                return self.answer(403, None)

    return Handler


def serve(port, folder):
    def settings():
        with open(os.path.join(folder, 'vault.json'), encoding='utf-8') as file:
            return json.load(file)

    server = http.server.ThreadingHTTPServer(('0.0.0.0', port), handler(Vault(settings)))
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(os.path.join(folder, 'host.crt'), os.path.join(folder, 'host.key'))
    server.socket = context.wrap_socket(server.socket, server_side=True, do_handshake_on_connect=False)
    server.serve_forever()


if __name__ == '__main__':
    if sys.argv[1:2] == ['serve']:
        serve(int(sys.argv[2]), sys.argv[3])
    else:
        sys.stdout.write(cli(sys.argv[1:], dict(os.environ)))

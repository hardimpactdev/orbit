"""A stand-in for a machine's own Conn Server in the provider rollout proof (`node/provider-rollout`).

It serves what the Orbit Agent asks of a host Conn Server and nothing else: health, environment, sessions, config,
thread activity, the provider refresh, and the rollout's one message. No provider CLI runs a model. The CLI
versions it reports are the ones the runtime links name now, as a real refresh finds them.

`orbit-agent` starts it as `conn-server serve ...` and calls it as `conn-server auth session issue|revoke ...`, from the
folder that holds this file as `serve` and `auth`. The Agent's own test `the_rollout_proof_server_speaks_the_host_protocol`
runs it against the Agent's client.

Files in that folder: `state/environment-id`; `answer` (`yes`, `no`, or `off` for a provider that is turned off);
`router`, the URL a message must name; `messages`, one line for each message received.
"""
import json
import os
import pathlib
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TOKEN = 'fixture-only'
# Only the process started before the rollout lacks the config and refresh routes.
NO_CONFIG = pathlib.Path('no-config').exists()
RUNTIME = pathlib.Path(os.environ.get('ROLLOUT_PROOF_RUNTIME', '/opt/orbit-runtime'))
DRIVERS = {'claudeAgent': 'claude', 'codex': 'codex', 'antigravity': 'agy', 'grok': 'grok'}


def auth(args):
    if args[:2] == ['session', 'issue']:
        assert 'orchestration:read' in args
        print(json.dumps({'sessionId': '00000000-0000-4000-8000-000000000004', 'token': TOKEN}))
    elif args[:2] == ['session', 'revoke']:
        print('{}')
    elif args[:2] == ['session', 'list']:
        print('[]')
    else:
        sys.exit(f'unexpected auth command: {args[:2]}')


def read(name):
    return pathlib.Path(name).read_text().strip()


def providers():
    found = []
    for driver, cli in DRIVERS.items():
        link = RUNTIME / cli / 'current'
        if link.is_symlink():
            found.append({'instanceId': driver, 'driver': driver, 'enabled': True, 'installed': True,
                          'version': os.readlink(link)})
    return found


class Handler(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *args):
        pass

    def answer(self, status, data):
        body = json.dumps(data).encode()
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(body)))
        self.send_header('Connection', 'close')
        self.end_headers()
        self.wfile.write(body)
        self.close_connection = True

    def authorized(self):
        if self.headers.get('Authorization') == f'Bearer {TOKEN}':
            return True
        self.answer(401, {'reason': 'invalid_credential'})
        return False

    def do_GET(self):
        path = self.path.split('?', 1)[0]
        if path == '/health':
            return self.answer(200, {'status': 'ok', 'server': 'conn-server'})
        if path == '/.well-known/conn/environment':
            return self.answer(200, {'environmentId': read('state/environment-id')})
        if path == '/api/auth/session':
            authenticated = self.headers.get('Authorization') == f'Bearer {TOKEN}'
            if NO_CONFIG and authenticated:
                pathlib.Path('state/session-checked').touch()
            return self.answer(200, {'authenticated': authenticated})
        if NO_CONFIG and path == '/api/orbit/config':
            return self.answer(404, {})
        if path.startswith('/api/orchestration/') and self.headers.get('X-Conn-Orchestration-Protocol') != '2':
            return self.answer(400, {'reason': 'invalid_command'})
        if not self.authorized():
            return None
        if path == '/api/orbit/config':
            environment = {'environmentId': read('state/environment-id')}
            return self.answer(200, {'environment': environment, 'providers': providers(), 'settings': {}})
        if path == '/api/orchestration/shell':
            return self.answer(200, {'snapshotSequence': 1, 'threads': [], 'archivedThreads': []})
        # It has no threads, so any thread is unknown.
        return self.answer(404, {})

    def do_POST(self):
        length = int(self.headers.get('Content-Length') or 0)
        body = json.loads(self.rfile.read(length) or b'null')
        if not self.authorized():
            return None
        if self.path == '/api/auth/logout':
            return self.answer(200, {'ok': True})
        if self.path == '/api/orbit/providers/refresh':
            if NO_CONFIG:
                return self.answer(404, {})
            return self.answer(200, {'providers': providers()})
        if self.path == '/api/orbit/message':
            return self.message(body)
        return self.answer(404, {})

    def message(self, body):
        if body['environmentId'] != read('state/environment-id'):
            return self.answer(409, {'reason': 'environment_mismatch'})
        assert body['router'] == read('router') and body['model']
        version = os.readlink(RUNTIME / DRIVERS[body['driver']] / 'current')
        with open('messages', 'a') as log:
            log.write(f"{body['driver']} {body['model']} {version}\n")
        answer = read('answer')
        if answer == 'yes':
            return self.answer(200, {'answered': True})
        return self.answer(200, {'answered': False, 'sent': answer != 'off', 'reason': 'synthetic refusal'})


def serve(args):
    option = dict(zip(args[::2], args[1::2]))
    ThreadingHTTPServer((option['--host'], int(option['--port'])), Handler).serve_forever()


if __name__ == '__main__':
    {'auth': auth, 'serve': serve}[pathlib.Path(sys.argv[0]).name](sys.argv[1:])

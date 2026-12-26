"""GitHub as one App sees it: recorded REST answers for a synthetic App, for one disposable proof world. Standard library only.

It listens on loopback in the `gateway` guest, where `ORBIT_GITHUB_API_URL` of every proof world points, so no request
can reach github.com. The key it hands out is the throwaway one of crates/hub-test-support/fixtures. The proof drives the
Gateway itself (proofs/task/lifecycle.test.ts) and signs its own webhook deliveries with WEBHOOK_SECRET.

`GET /__stub/seen` lists how often each path was asked, the issuers of the App JWTs and the commits whose runs Actions
observation read, in order. It holds no token, key or secret.

usage: github_app.py PORT KEY
"""
import base64
import json
import sys
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

APP_ID = 77
WEBHOOK_SECRET = 'whsec-fixture-0123456789abcdef'
# The observed source: hardimpactdev/orbit through its installation (ci/actions-observe).
SOURCE_REPOSITORY = 1486801149
SOURCE_INSTALLATION = 164772419
APP = {
    'id': APP_ID, 'slug': 'orbit-fixture', 'name': 'Orbit Fixture',
    'owner': {'login': 'acme', 'type': 'Organization'}, 'html_url': 'https://github.com/apps/orbit-fixture',
}
INSTALLATIONS = [
    {'id': 8, 'app_id': APP_ID, 'account': {'login': 'acme', 'type': 'Organization'},
     'repository_selection': 'selected', 'suspended_at': None},
    {'id': 9, 'app_id': APP_ID, 'account': {'login': 'nick', 'type': 'User'},
     'repository_selection': 'all', 'suspended_at': None},
]


class Seen:
    def __init__(self):
        self.lock = threading.Lock()
        self.hits = {}
        self.issuers = []
        self.heads = []

    def document(self):
        with self.lock:
            return {'hits': dict(self.hits), 'issuers': list(self.issuers), 'heads': list(self.heads)}


def issuer(authorization):
    """The `iss` claim of an App JWT, or None for anything else. The signature is GitHub's to check, not ours."""
    if not authorization.startswith('Bearer ') or authorization.count('.') != 2:
        return None
    claims = authorization.split('.')[1]
    try:
        return str(json.loads(base64.urlsafe_b64decode(claims + '=' * (-len(claims) % 4))).get('iss'))
    except ValueError:
        return None


def handler(pem, seen):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def answer(self, status, body):
            data = json.dumps(body).encode()
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def count(self, path):
            with seen.lock:
                seen.hits[path] = seen.hits.get(path, 0) + 1

        def as_app(self, body):
            found = issuer(self.headers.get('Authorization', ''))
            if found is None:
                return self.answer(401, {'message': 'A JSON web token could not be decoded'})
            with seen.lock:
                seen.issuers.append(found)
            return self.answer(200, body)

        def do_GET(self):
            path, _, query = self.path.partition('?')
            if path == '/__stub/seen':
                return self.answer(200, seen.document())
            self.count(path)
            if path == f'/repositories/{SOURCE_REPOSITORY}/actions/runs':
                with seen.lock:
                    seen.heads.extend(urllib.parse.parse_qs(query).get('head_sha', []))
                return self.answer(200, {'total_count': 0, 'workflow_runs': []})
            if path == '/app':
                return self.as_app(APP)
            if path == '/app/installations':
                return self.as_app(INSTALLATIONS)
            return self.answer(404, {'message': 'Not Found'})

        def do_POST(self):
            path = self.path.split('?')[0]
            self.rfile.read(int(self.headers.get('Content-Length') or 0))
            self.count(path)
            if path == '/app-manifests/fixture-code/conversions':
                return self.answer(201, {**APP, 'pem': pem, 'webhook_secret': WEBHOOK_SECRET})
            if path == f'/app/installations/{SOURCE_INSTALLATION}/access_tokens':
                expires = time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime(time.time() + 59 * 60))
                return self.answer(201, {
                    'token': 'ghs_fixture_observer', 'expires_at': expires,
                    'permissions': {'actions': 'read', 'metadata': 'read'}, 'repository_selection': 'selected',
                    'repositories': [{'id': SOURCE_REPOSITORY, 'full_name': 'hardimpactdev/orbit'}],
                })
            return self.answer(404, {'message': 'Not Found'})

    return Handler


if __name__ == '__main__':
    with open(sys.argv[2], encoding='utf-8') as file:
        ThreadingHTTPServer(('127.0.0.1', int(sys.argv[1])), handler(file.read(), Seen())).serve_forever()

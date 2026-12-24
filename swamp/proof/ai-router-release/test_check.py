"""Offline tests of the AI Router release check. No router release, sudo or network is needed:
a small forwarding fake stands in for the router between the probes and the stand-ins."""
import hashlib
import http.server
import io
import json
import re
import sys
import tarfile
import tempfile
import threading
import unittest
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import check  # noqa: E402

CORE_YAML = HERE.parents[2] / 'crates/core-yaml/core.yaml'
ROUTER_CLAUDE_CODE = '2.1.354'


class FakeRouter:
    """Forwards each CLI's request to its stand-in the way the AI Router does. `broken` drops
    the end of every stream, as a candidate that loses the terminal event would."""

    def __init__(self, standins, plan, broken=False):
        parent = self
        self.standins, self.plan, self.broken = standins, plan, broken

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = 'HTTP/1.1'

            def log_message(self, *_):
                pass

            def _send(self, status, content_type, data):
                self.send_response(status)
                self.send_header('Content-Type', content_type)
                self.send_header('Content-Length', str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self):
                models = [m for ids in parent.plan.models.values() for m in ids]
                self._send(200, 'application/json', json.dumps({
                    'data': [{'id': m} for m in models],
                    'models': [{'name': f'models/{m}'} for m in models]}).encode())

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                route = self.path.split('?', 1)[0]
                agent = 'fake-router'
                if route == '/v1/messages':
                    provider, path, agent = 'claude', '/v1/messages', f'claude-cli/{ROUTER_CLAUDE_CODE} (external, cli)'
                elif route == '/v1/responses':
                    provider = 'codex' if body['model'].startswith('gpt-') else 'grok'
                    path = '/responses' if provider == 'codex' else '/v1/responses'
                else:
                    model = re.search(r'/models/([^/:]+):', route).group(1)
                    provider, path = 'antigravity', '/v1internal:streamGenerateContent?alt=sse'
                    body = {'model': model, 'project': 'proof-project', 'request': body}
                upstream = urllib.request.Request(
                    parent.standins[provider].base + path, data=json.dumps(body).encode(), method='POST',
                    headers={'Authorization': f'Bearer {check.UPSTREAM_KEY}', 'User-Agent': agent,
                             'Content-Type': 'application/json'})
                opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
                with opener.open(upstream, timeout=10) as response:
                    data = response.read()
                    content_type = response.headers['Content-Type']
                if parent.broken:
                    data = b'\n'.join(data.split(b'\n')[:-6]) + b'\n'
                self._send(200, content_type, data)

        class Server(http.server.ThreadingHTTPServer):
            daemon_threads = True

        self._httpd = Server(('127.0.0.1', 0), Handler)
        self.base = f'http://127.0.0.1:{self._httpd.server_address[1]}'
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    def __enter__(self):
        self._thread.start()
        return self

    def __exit__(self, *_):
        self._httpd.shutdown()
        self._httpd.server_close()


def archive(path: Path, members: dict[str, bytes | str]) -> str:
    """Write a tarball. A `str` value makes a symlink to it."""
    with tarfile.open(path, 'w:gz') as tar:
        for name, content in members.items():
            info = tarfile.TarInfo(name)
            if isinstance(content, str):
                info.type, info.linkname = tarfile.SYMTYPE, content
                tar.addfile(info)
            else:
                info.size, info.mode = len(content), 0o755
                tar.addfile(info, io.BytesIO(content))
    return hashlib.sha256(path.read_bytes()).hexdigest()


class Probes(unittest.TestCase):
    def setUp(self):
        _, self.plan = check.load_recipe(CORE_YAML)
        self.standins = {p: check.StandIn(p, self.plan.models[p]) for p in check.PROVIDERS}
        for standin in self.standins.values():
            standin.__enter__()

    def tearDown(self):
        for standin in self.standins.values():
            standin.__exit__()

    def side(self, broken):
        side = check.Side('test')
        with FakeRouter(self.standins, self.plan, broken=broken) as router:
            check.probe(router.base, self.standins, self.plan, side)
        return side

    def test_a_working_router_lists_streams_and_reports_its_claude_code_version(self):
        side = self.side(broken=False)
        self.assertEqual(side.failures, [])
        self.assertEqual(side.client_versions['router-claude-code'], ROUTER_CLAUDE_CODE)
        self.assertEqual(set(side.client_versions) - {'router-claude-code', 'antigravity-upstream-model'},
                         set(check.PROVIDERS))

    def test_a_broken_candidate_fails_the_check(self):
        control, candidate = self.side(broken=False), self.side(broken=True)
        self.assertTrue(any(' completion(' in f or ' answer(' in f for f in candidate.failures), candidate.failures)
        for cli in check.PROVIDERS:
            self.assertTrue(any(f.startswith(cli + ' ') for f in candidate.failures), cli)
        self.assertEqual(check.verdict(control, candidate), 10)
        result = check.report(control, candidate, 10)
        self.assertEqual(result['result'], 'candidate-failed')

    def test_a_failing_control_points_to_the_harness(self):
        broken = self.side(broken=True)
        self.assertEqual(check.verdict(broken, self.side(broken=False)), 2)

    def test_reports_never_carry_the_synthetic_keys(self):
        control, candidate = self.side(broken=False), self.side(broken=True)
        text = json.dumps(check.report(control, candidate, check.verdict(control, candidate)))
        for secret in check.SECRETS:
            self.assertNotIn(secret, text)


class Inputs(unittest.TestCase):
    def test_reads_the_approved_router_and_models(self):
        control, plan = check.load_recipe(CORE_YAML)
        self.assertEqual(control.version, '8.1.36')
        self.assertTrue(control.url.endswith('/v8.1.36/CLIProxyAPI_8.1.36_linux_amd64.tar.gz'))
        self.assertIn('claude-opus-5-6', plan.models['claude'])
        self.assertEqual(set(plan.models), set(check.PROVIDERS))

    def test_refuses_a_recipe_whose_router_url_or_digest_is_wrong(self):
        source = CORE_YAML.read_text()
        for old, new in (('/v8.1.36/', '/v8.1.35/'),
                         ('sha256: def5fbd8a5f95e25430ec98f886ee792751cddce994f7469bd7587c963713632',
                          'sha256: DEF5')):
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / 'core.yaml'
                path.write_text(source.replace(old, new, 1))
                with self.assertRaises(check.CheckError):
                    check.load_recipe(path)

    def test_a_wrong_digest_fails_before_anything_is_extracted(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'router.tar.gz'
            digest = archive(path, {check.BINARY: b'#!/bin/sh\n'})
            wrong = check.Release('9.9.9', digest[::-1])
            with self.assertRaises(check.CheckError) as raised:
                check.stage_router(path, wrong, Path(tmp) / 'out')
            self.assertIn('SHA-256', str(raised.exception))
            self.assertFalse((Path(tmp) / 'out').exists())
            staged = check.stage_router(path, check.Release('9.9.9', digest), Path(tmp) / 'ok')
            self.assertEqual(staged.read_bytes(), b'#!/bin/sh\n')

    def test_refuses_unsafe_or_incomplete_archives(self):
        for members in ({check.BINARY: '/usr/bin/true'},
                        {check.BINARY: b'x', '../escape': b'x'},
                        {'README.md': b'x'}):
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / 'router.tar.gz'
                digest = archive(path, members)
                with self.assertRaises(check.CheckError):
                    check.stage_router(path, check.Release('9.9.9', digest), Path(tmp) / 'out')

    def test_upstreams_get_only_the_upstream_key(self):
        _, plan = check.load_recipe(CORE_YAML)
        standins = {p: check.StandIn(p, plan.models[p]) for p in check.PROVIDERS}
        config = check.router_config(8317, Path('/tmp/auths'), standins, plan)
        self.assertEqual(config['access']['api-keys'], [check.CLIENT_KEY])
        self.assertNotIn(check.CLIENT_KEY, json.dumps(config['api-keys']))
        self.assertEqual(config['api-keys']['claude'][0]['keys'][0]['fingerprint-profile'], 'claude-code-cli')
        for standin in standins.values():
            standin._httpd.server_close()


if __name__ == '__main__':
    unittest.main()

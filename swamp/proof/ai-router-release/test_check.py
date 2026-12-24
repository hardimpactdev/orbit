"""Offline tests of the AI Router release check. No router release, sudo or network is needed:
a small forwarding fake stands in for the router between the probes and the stand-ins."""
import argparse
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
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import check  # noqa: E402

CORE_YAML = HERE.parents[2] / 'crates/core-yaml/core.yaml'
ROUTER_CLAUDE_CODE = '2.1.354'
DIGEST = '0123456789abcdef' * 4
# Fixed values, so that approving a release or model in core.yaml never edits a test.
RECIPE = f"""\
approved:
  ai-router:
    version: "1.2.3"
    url: https://github.com/router-for-me/CLIProxyAPI/releases/download/v1.2.3/CLIProxyAPI_1.2.3_linux_amd64.tar.gz
    sha256: {DIGEST}
  models:
    claude: {{opus: claude-opus-1-2, haiku: claude-haiku-1-2}}
    codex: {{astra: gpt-1.2-astra}}
    antigravity: {{neon: gemini-1-neon, carbon: gemini-1-carbon}}
    grok: {{grok: grok-1.2}}
packages:
  claude-code: {{version: "2.0.1"}}
  codex: {{version: "0.2.1"}}
  grok: {{version: "1.0.1"}}
  agy: {{version: "1.1.1"}}
"""


def load(text=RECIPE):
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / 'core.yaml'
        path.write_text(text)
        return check.load_recipe(path)


class FakeRouter:
    """Forwards each CLI's request to its stand-in the way the AI Router does. `fault` makes it
    misbehave in one way:

    - `truncated`: drops the end of every stream, so the terminal event is lost
    - `no-codex-list`: ignores `client_version` and answers the ordinary `data[].id` list
    - `one-gemini`: sends every Antigravity model to Carbon
    - `twice`: asks the vendor twice for one turn
    - `no-effort`: drops the effort level
    - `none-omitted`: treats the level `none` as no level
    - `no-stream`: drops `stream: true` and keeps the rest of the request
    - `one-level`: sends every Antigravity level to the high variant
    """

    def __init__(self, standins, plan, fault=None):
        parent = self
        self.standins, self.plan, self.fault = standins, plan, fault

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
                if self.path == '/v1beta/models':
                    body = {'models': [{'name': f'models/{m}'} for m in models]}
                elif 'client_version=' in self.path and parent.fault != 'no-codex-list':
                    body = {'models': [{'slug': m} for m in models]}
                else:
                    body = {'object': 'list', 'data': [{'id': m} for m in models]}
                self._send(200, 'application/json', json.dumps(body).encode())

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
                    if parent.fault == 'one-gemini':
                        model = 'gemini-1-carbon'
                    provider, path = 'antigravity', '/v1internal:streamGenerateContent?alt=sse'
                    # The router picks the variant its vendor offers for the requested level.
                    level = body.get('generationConfig', {}).get('thinkingConfig', {}).get('thinkingLevel', 'HIGH')
                    level = 'high' if parent.fault == 'one-level' else level.lower()
                    offered = parent.standins[provider].offered
                    if parent.fault == 'no-effort':
                        body.pop('generationConfig', None)
                    body = {'model': f'{model}-{level}' if f'{model}-{level}' in offered else model,
                            'project': 'proof-project', 'request': body}
                explicit_none = body.get('reasoning') == {'effort': 'none'}
                if parent.fault == 'no-effort' or (parent.fault == 'none-omitted' and explicit_none):
                    body.pop('reasoning', None)
                    body.pop('output_config', None)
                if parent.fault == 'no-stream':
                    body.pop('stream', None)
                upstream = urllib.request.Request(
                    parent.standins[provider].base + path, data=json.dumps(body).encode(), method='POST',
                    headers={'Authorization': f'Bearer {check.UPSTREAM_KEY}', 'User-Agent': agent,
                             'Content-Type': 'application/json'})
                opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
                for _ in range(2 if parent.fault == 'twice' else 1):
                    with opener.open(upstream, timeout=10) as response:
                        data = response.read()
                        content_type = response.headers['Content-Type']
                if parent.fault == 'truncated':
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
        # A list that stays wrong is final for the fake: do not wait for it.
        patcher = mock.patch.object(check, 'LISTING_SECONDS', 0)
        patcher.start()
        self.addCleanup(patcher.stop)

    def side(self, fault=None, proposed=()):
        plan = load()[1].with_proposed([check.Proposed.parse(text) for text in proposed])
        side = check.Side('test')
        with check.stand_ins(plan) as standins, FakeRouter(standins, plan, fault) as router:
            check.probe(router.base, standins, plan, side)
        return side

    def codes(self, side):
        return {failure.split('(')[0] for failure in side.failures}

    def test_a_working_router_lists_streams_and_reports_its_claude_code_version(self):
        side = self.side()
        self.assertEqual(side.failures, [])
        self.assertEqual(side.client_versions['router-claude-code'], ROUTER_CLAUDE_CODE)
        self.assertEqual(set(side.client_versions) - {'router-claude-code'}, set(check.PROVIDERS))

    def test_a_broken_candidate_fails_the_check_for_every_cli(self):
        control, candidate = self.side(), self.side('truncated')
        for cli in check.PROVIDERS:
            self.assertTrue(any(code.startswith(cli + ' ') for code in self.codes(candidate)), cli)
        self.assertEqual(check.verdict(control, candidate), 10)
        self.assertEqual(check.report(control, candidate, 10)['result'], 'candidate-failed')
        # The same failure in the control points to the harness.
        self.assertEqual(check.verdict(candidate, control), 2)

    def test_codex_needs_its_own_catalogue_not_the_ordinary_list(self):
        self.assertEqual(self.codes(self.side('no-codex-list')), {'codex model-list-shape'})

    def test_every_antigravity_turn_must_reach_the_requested_model(self):
        side = self.side('one-gemini')
        self.assertEqual(self.codes(side), {'antigravity upstream-model'})
        self.assertIn('expected=gemini-1-neon,observed=gemini-1-carbon', side.failures[0])

    def test_a_level_variant_is_an_upstream_name_of_the_requested_model_only(self):
        for upstream, variant in (('gemini-1-neon', ''), ('gemini-1-neon-xhigh', 'xhigh'), ('gemini-1-neon-lite', None),
                                  ('gemini-1-carbon-xhigh', None), (None, None)):
            self.assertEqual(check.upstream_variant('antigravity', 'gemini-1-neon', upstream), variant, upstream)
        self.assertIsNone(check.upstream_variant('claude', 'claude-opus-1-2', 'claude-opus-1-2-high'))

    def test_a_router_must_ask_the_vendor_for_a_stream(self):
        side = self.side('no-stream')
        self.assertLessEqual({f'{cli} upstream-stream' for cli in ('claude', 'codex', 'grok')}, self.codes(side))
        # Gemini streams by route, which this fault leaves alone.
        self.assertFalse([failure for failure in side.failures if failure.startswith('antigravity ')])

    def test_one_turn_is_one_upstream_request(self):
        self.assertEqual(self.codes(self.side('twice')), {f'{cli} upstream-turns' for cli in check.PROVIDERS})

    def test_a_proposed_model_is_checked_at_every_documented_level(self):
        proposed = ['claude=claude-opus-1-3:low,max', 'codex=gpt-1.3-astra:high,ultra',
                    'antigravity=gemini-2-neon:low,high', 'grok=grok-1.3:low']
        side = self.side(proposed=proposed)
        self.assertEqual(side.failures, [])
        # agy asks for the base ID and a level. Only the router names the variant.
        self.assertEqual(side.upstream_models['gemini-2-neon@LOW'], 'gemini-2-neon-low')
        dropped = self.side('no-effort', proposed)
        self.assertEqual(self.codes(dropped), {f'{cli} upstream-effort' for cli in check.PROVIDERS})
        self.assertEqual(len(dropped.failures), 7)

    def test_an_antigravity_level_must_reach_its_own_variant(self):
        side = self.side('one-level', ['antigravity=gemini-2-neon:low,high'])
        self.assertEqual(self.codes(side), {'antigravity upstream-variant'})
        self.assertEqual(len(side.failures), 1)

    def test_the_level_none_is_not_an_omitted_level(self):
        proposed = ['codex=gpt-1.3-astra:none,low', 'grok=grok-1.3:none']
        self.assertEqual(self.side(proposed=proposed).failures, [])
        side = self.side('none-omitted', proposed)
        self.assertEqual(side.failures, [
            'codex upstream-effort(expected=gpt-1.3-astra@none,observed=omitted)',
            'grok upstream-effort(expected=grok-1.3@none,observed=omitted)'])

    def test_reports_never_carry_the_synthetic_keys(self):
        control, candidate = self.side(), self.side('truncated')
        text = json.dumps(check.report(control, candidate, check.verdict(control, candidate)))
        for secret in check.SECRETS:
            self.assertNotIn(secret, text)


class Startup(unittest.TestCase):
    """A router that does not start is a finding about it, and keeps the other side's evidence."""

    def test_a_candidate_that_does_not_start_is_a_finding(self):
        control = check.Side('1.2.3', client_versions={'claude': 'claude-cli/2.0.1'})
        for script in ('#!/bin/sh\nexit 3\n', 'not a program'):
            with tempfile.TemporaryDirectory() as tmp:
                binary = Path(tmp) / check.BINARY
                binary.write_text(script)
                binary.chmod(0o700)
                side = check.run_side('candidate', binary, check.Release('1.2.4', DIGEST), Path(tmp), load()[1])
            self.assertEqual([f.split('(')[0] for f in side.failures], ['router startup'])
            code = check.verdict(control, side)
            self.assertEqual(code, 10)
            self.assertEqual(check.report(control, side, code)['control']['client_versions'], control.client_versions)


class Inputs(unittest.TestCase):
    def test_reads_the_shipped_recipe_whatever_it_approves(self):
        control, plan = check.load_recipe(CORE_YAML)
        self.assertIn(control.version, control.url)
        self.assertEqual(set(plan.models), set(check.PROVIDERS))

    def test_refuses_a_recipe_whose_router_url_or_digest_is_wrong(self):
        self.assertEqual(load()[0], check.Release('1.2.3', DIGEST))
        for old, new in (('/v1.2.3/', '/v1.2.2/'), (f'sha256: {DIGEST}', 'sha256: DEF5')):
            self.assertIn(old, RECIPE)
            with self.assertRaises(check.CheckError):
                load(RECIPE.replace(old, new, 1))

    def test_proposed_models_are_disposable_inputs(self):
        parsed = check.Proposed.parse('codex=gpt-1.3-astra:none,low,max,ultra,persistent')
        self.assertEqual(parsed.wire_efforts(), ['none', 'low', 'max', 'disabled'])
        self.assertEqual(check.Proposed.parse('antigravity=gemini-2-neon:low,xhigh').wire_efforts(), ['LOW', 'XHIGH'])
        for bad in ('opus', 'openai=gpt-1.3-astra', 'claude=', 'claude=a b', 'claude=x:', 'claude=x:huge',
                    'claude=x:low,low', 'claude=x:none', 'grok=x:ultra', 'antigravity=gemini-2-neon-high',
                    'antigravity=gemini-2-neon:none'):
            with self.assertRaises(check.CheckError, msg=bad):
                check.Proposed.parse(bad)
        plan = load()[1]
        proposed = plan.with_proposed([parsed])
        self.assertIn('gpt-1.3-astra', proposed.models['codex'])
        self.assertNotIn('gpt-1.3-astra', plan.models['codex'])

    def test_without_a_candidate_release_the_approved_router_is_probed(self):
        control = load()[0]

        def args(**given):
            return argparse.Namespace(**{'candidate_archive': None, 'candidate_version': None,
                                         'candidate_sha256': None, 'model': [], **given})
        self.assertEqual(check.candidate_release(args(model=['grok=grok-1.3']), control), control)
        full = {'candidate_archive': 'x', 'candidate_sha256': DIGEST}
        self.assertEqual(check.candidate_release(args(candidate_version='1.2.4', **full), control).version, '1.2.4')
        for bad in (args(), args(candidate_version='1.2.4'), args(candidate_version='1.2.3', **full)):
            with self.assertRaises(check.CheckError):
                check.candidate_release(bad, control)

    def test_a_wrong_digest_fails_before_anything_is_extracted(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'router.tar.gz'
            digest = archive(path, {check.BINARY: b'#!/bin/sh\n'})
            with self.assertRaises(check.CheckError) as raised:
                check.stage_router(path, check.Release('9.9.9', DIGEST), Path(tmp) / 'out')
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

    def test_the_router_config_declares_levels_and_keeps_the_keys_apart(self):
        plan = load()[1].with_proposed([check.Proposed.parse('codex=gpt-1.3-astra:low,ultra')])
        with check.stand_ins(plan) as standins:
            config = check.router_config(8317, Path('/tmp/auths'), standins, plan)
        self.assertEqual(config['access']['api-keys'], [check.CLIENT_KEY])
        self.assertNotIn(check.CLIENT_KEY, json.dumps(config['api-keys']))
        self.assertEqual(config['api-keys']['claude'][0]['keys'][0]['fingerprint-profile'], 'claude-code-cli')
        self.assertEqual(config['api-keys']['codex'][0]['models'],
                         [{'name': 'gpt-1.2-astra'}, {'name': 'gpt-1.3-astra', 'thinking': {'levels': ['low', 'max']}}])


if __name__ == '__main__':
    unittest.main()

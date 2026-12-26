"""Unit tests for the Orbit Swamp proof runner and all proof cases files."""
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, call, patch

RUNNER_DIR = Path(__file__).resolve().parents[1]
PROOF_ROOT = RUNNER_DIR.parent
sys.path.insert(0, str(RUNNER_DIR))

import fleet as fleet_module
import runner
import selection
import spec as spec_module
import steps


class FakeFleet:
    """In-memory stand-in for Fleet so runner & step logic run without Incus."""

    def __init__(self, responses=None, sh_responses=None):
        self.nodes = {
            'gateway': {'instance': 'gateway', 'name': 'gateway', 'ip': '10.232.2.11'},
            'app-dev': {'instance': 'app-dev', 'name': 'app-dev', 'ip': '10.232.2.12'},
            'app-prod': {'instance': 'app-prod', 'name': 'app-prod', 'ip': '10.232.2.13'},
        }
        self.gateway_url = 'http://10.232.2.11:8080'
        self.responses = list(responses or [])
        self.sh_responses = list(sh_responses or [])
        self.api_calls = []
        self.sh_calls = []
        self.ops = []
        self.enrolled = []

    def api(self, request, timeout=60):
        self.api_calls.append(request)
        if not self.responses:
            return {'status': 200, 'headers': {}, 'request_id': None, 'body': {'data': {}}, 'text': None, 'secs': 0.01, 'operation': None, 'operation_error': None}
        ans = self.responses.pop(0)
        return ans(request) if callable(ans) else ans

    def sh(self, node, command, timeout=60, stdin_text=None, read=False):
        self.sh_calls.append((node, command, stdin_text))
        if self.sh_responses:
            ans = self.sh_responses.pop(0)
            return ans(node, command, stdin_text) if callable(ans) else ans
        return subprocess.CompletedProcess([], 0, '', '')

    def operations(self, limit=200):
        return list(self.ops)

    def enroll_node(self, name, roles=(), harden_ssh=False, timeout=180):
        self.enrolled.append((name, list(roles)))
        return {'name': name, 'online': True}

    def wait_gateway_ready(self, seconds=120):
        return {'database_ok': True, 'nats_connected': True}

    def reset(self, snapshot='base', ready_seconds=120):
        return {'snapshot': snapshot, 'secs': 0.1}

    def fingerprint(self):
        return {'gateway_url': self.gateway_url, 'nodes': []}

    def attest_placement(self):
        return {'ok': True, 'failure': None, 'problems': [], 'processes': [], 'participating': [], 'roles': {}}


class CasesValidationTest(unittest.TestCase):
    def test_shared_batches_are_copied_and_reloaded_on_change(self):
        with tempfile.TemporaryDirectory() as tmp:
            batches = Path(tmp) / 'batches.yaml'
            cases = Path(tmp) / 'demo.cases.yaml'
            cases.write_text('command: demo\nchart: demo\ntarget: gateway\nsources: []\ncases: []\n')
            valid = 'batches: {demo: {summary: one, budget_seconds: 301}}\n'
            batches.write_text(valid)
            with patch.object(spec_module, '_parse_yaml', wraps=spec_module._parse_yaml) as parse:
                first = spec_module.load(cases, batches)
                first.batches['demo']['summary'] = 'edited'
                self.assertEqual(spec_module.load(cases, batches).batches['demo']['summary'], 'one')
                self.assertEqual(parse.call_args_list.count(call(batches, valid)), 1)

            # A same-size edit can preserve the timestamp, too.
            stamp = batches.stat().st_mtime_ns
            batches.write_text(valid.replace('301', '300'))
            os.utime(batches, ns=(stamp, stamp))
            with self.assertRaisesRegex(spec_module.SpecError, 'budget_seconds must be a whole number above 300'):
                spec_module.load(cases, batches)

            stamp = batches.stat().st_mtime_ns + 1_000_000_000
            batches.write_text(valid.replace('one', 'two'))
            os.utime(batches, ns=(stamp, stamp))
            self.assertEqual(spec_module.load(cases, batches).batches['demo']['summary'], 'two')
            batches.write_text('batches: {}\n')
            os.utime(batches, ns=(stamp, stamp))
            with self.assertRaisesRegex(spec_module.SpecError, 'no batches'):
                spec_module.load(cases, batches)
            batches.write_text('batches: {demo: {setup: wrong}}\n')
            self.assertRaises(spec_module.SpecError, spec_module.load, cases, batches)
            self.assertNotIn((batches.resolve(), batches.read_bytes()), spec_module._BATCHES_CACHE)

    def test_slice5_shards_cover_every_manifest_entry_once(self):
        files = [path for host in runner.SLICE5_HOSTS for path in runner.slice5_files(host)]
        expected = (PROOF_ROOT / 'slice5.txt').read_text().splitlines()
        self.assertCountEqual([str(path.relative_to(PROOF_ROOT)) for path in files], expected)
        for path in files:
            suite = spec_module.load(path, runner.BATCHES)
            self.assertTrue(suite.cases, path)
            self.assertFalse(suite.pending or suite.waiting, path)

    def test_slice5_refuses_the_standing_fixture_before_discovery(self):
        with patch.object(runner.socket, 'gethostname', return_value='orbit-fixture'), \
                patch.object(fleet_module, 'from_environment') as discover:
            with self.assertRaisesRegex(spec_module.SpecError, 'disposable'):
                runner.slice5_fleet('beast')
        discover.assert_not_called()

    def test_all_cases_files_load_and_plan(self):
        report = runner.validate_suite(
            PROOF_ROOT,
            PROOF_ROOT / 'batches.yaml',
            openapi_path=fleet_module.CHECKOUT / 'docs' / 'openapi.json',
        )
        self.assertTrue(report['ok'])
        self.assertGreaterEqual(report['files'], 130)
        self.assertEqual(report['openapi']['declared'], report['openapi']['operations'])
        self.assertEqual(report['openapi']['exercised'], report['openapi']['operations'])
        # Representative core & extension commands resolve cleanly to their cases files.
        for cmd in (
            'doctor', 'mcp:tools', 'conn:environment:register', 'conn:environment:session',
            'conn:me', 'conn:profile:create', 'extension:list', 'extension:enable',
            'activity:list', 'activity:show', 'cluster:create', 'cluster:activate',
            'hub:status', 'hub:trust', 'hub:openapi', 'hub:release:deploy',
            'node:add', 'node:action', 'node:credentials', 'node:maintenance:run',
            'node:settings', 'realtime:show', 'realtime:auth',
            'project:create', 'project:source', 'project:process:create',
            'instance:create', 'instance:transfer', 'instance:rename', 'instance:logs',
            'instance:update', 'instance:setup-step:create', 'instance:teardown-step:create',
            'instance:database:add', 'instance:websocket:add', 'instance:analytics:disable',
            'seed:archive:create', 'database:update', 'database:write', 'tool:pin', 'vpn:converge',
            'github:app:show', 'github:token', 'github:webhook',
            'ai-router:status', 'ai-router:task-guard', 'analytics:credentials',
            'metrics:status', 'metrics:task-insights', 'vault:status',
            'project:document-storage:show', 'project:document:create',
            'task:create', 'model-price:create', 'ci:runners', 'task:insights',
        ):
            self.assertTrue(runner.cases_file_of(cmd).is_file(), cmd)

    def test_validate_suite_refuses_missing_or_obsolete_openapi_operations(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            batches = root / 'batches.yaml'
            batches.write_text('batches:\n  fresh-fleet:\n    summary: clean\n')
            (root / 'hub').mkdir()
            (root / 'hub' / 'status.cases.yaml').write_text(
                'command: hub:status\n'
                'chart: hub/status\n'
                'target: gateway\n'
                'sources: [gateway]\n'
                'baseline: [operations]\n'
                'cases:\n'
                '  - id: ok\n'
                '    batch: fresh-fleet\n'
                '    read_only: true\n'
                '    covers: [main]\n'
                '    summary: ok\n'
                '    act:\n'
                '      - api: {method: GET, path: hub/status, expect: {status: 200, request: none}}\n'
                '    expect: []\n'
            )
            openapi = root / 'openapi.json'
            openapi.write_text(json.dumps({
                'paths': {
                    '/api/v1/hub/status': {'get': {'operationId': 'hub-status'}},
                    '/api/v1/missing': {'get': {'operationId': 'gateway-missing'}},
                }
            }))
            with self.assertRaisesRegex(spec_module.SpecError, 'gateway-missing'):
                runner.validate_suite(root, batches, openapi_path=openapi)

    def test_pending_cases_load_and_skip_without_failing(self):
        with tempfile.TemporaryDirectory() as tmp:
            cases_file = Path(tmp) / 'pending.cases.yaml'
            cases_file.write_text(
                'command: hub:status\n'
                'chart: hub/status\n'
                'target: gateway\n'
                'sources: [gateway]\n'
                'baseline: [operations]\n'
                'cases:\n'
                '  - id: deferred-check\n'
                '    batch: fresh-fleet\n'
                '    pending: requires live hardware\n'
                '    covers: [deferred]\n'
                '    summary: Deferred check\n'
                '    act: []\n'
                '    expect: []\n'
            )
            loaded = spec_module.load(cases_file, PROOF_ROOT / 'batches.yaml')
            self.assertEqual(loaded.cases, [])
            self.assertEqual(len(loaded.pending), 1)
            fake = FakeFleet()
            verdict, _ = runner.run_job(
                'hub:status',
                cases_file,
                PROOF_ROOT / 'batches.yaml',
                read_only=True,
                evidence=Path(tmp) / 'ev',
                fleet=fake,
            )
            self.assertTrue(verdict['ok'])
            self.assertEqual(verdict['summary']['total'], 0)
            self.assertEqual(verdict['summary']['pending'], 1)
            self.assertEqual(fake.api_calls, [])

    def test_text_and_bare_array_json_assertions(self):
        fake = FakeFleet(responses=[
            {
                'status': 200, 'headers': {'content-type': 'text/plain'}, 'request_id': None,
                'body': None, 'text': '-----BEGIN CERTIFICATE-----\nABC\n',
                'secs': 0.01, 'operation': None, 'operation_error': None,
            },
            {
                'status': 200, 'headers': {'content-type': 'application/json'}, 'request_id': None,
                'body': [], 'text': '[]',
                'secs': 0.01, 'operation': None, 'operation_error': None,
            },
        ])
        with tempfile.TemporaryDirectory() as tmp:
            run = runner.Run(fake, None, tmp, target='gateway')
            self.assertEqual(steps.api(run, {
                'method': 'GET', 'path': 'hub/trust',
                'expect': {'status': 200, 'text': {'contains': 'BEGIN CERTIFICATE'}},
            }), [])
            self.assertEqual(steps.api(run, {
                'method': 'GET', 'path': 'metrics/discovery',
                'expect': {'status': 200, 'json': [{'path': '', 'type': 'array', 'len': 0}]},
            }), [])

    def test_api_until_seconds_repeats_a_read_until_its_expectations_hold(self):
        def answer(state):
            return {'status': 200, 'headers': {}, 'request_id': None, 'body': {'data': {'state': state}},
                    'text': None, 'secs': 0.01, 'operation': None, 'operation_error': None}

        step = {'method': 'GET', 'path': 'tasks/1', 'until_seconds': 30,
                'expect': {'status': 200, 'json': [{'path': 'data.state', 'equals': 'done'}]}}
        original = steps.API_UNTIL_INTERVAL
        steps.API_UNTIL_INTERVAL = 0
        try:
            with tempfile.TemporaryDirectory() as tmp:
                fake = FakeFleet(responses=[answer('waiting'), answer('waiting'), answer('done'), answer('late')])
                self.assertEqual(steps.api(runner.Run(fake, None, tmp, target='gateway'), step), [])
                self.assertEqual(len(fake.api_calls), 3)
                fake = FakeFleet(responses=[answer('waiting')] * 2)
                failures = steps.api(runner.Run(fake, None, tmp, target='gateway'), dict(step, until_seconds=0))
                self.assertEqual(len(fake.api_calls), 1)
                self.assertTrue(failures)
                with self.assertRaisesRegex(steps.Infra, 'until_seconds'):
                    steps.api(runner.Run(FakeFleet(), None, tmp, target='gateway'), dict(step, method='POST'))
                quiet = dict(step, expect=dict(step['expect'], request='none'))
                with self.assertRaisesRegex(steps.Infra, 'request: none'):
                    steps.api(runner.Run(FakeFleet(), None, tmp, target='gateway'), quiet)
        finally:
            steps.API_UNTIL_INTERVAL = original

    def test_api_sends_a_base64_body_as_its_bytes(self):
        png = b'\x89PNG\r\n\x1a\n\x00\xff'
        encoded = 'iVBORw0KGgoA/w=='
        ok = {'status': 201, 'headers': {}, 'request_id': None, 'body': {'data': {}}, 'text': None, 'secs': 0.01,
              'operation': None, 'operation_error': None}
        step = {'method': 'PUT', 'path': 'annotations/1/screenshot', 'raw_body_base64': encoded,
                'headers': {'Content-Type': 'image/png'}, 'expect': {'status': 201}}
        with tempfile.TemporaryDirectory() as tmp:
            fake = FakeFleet(responses=[ok])
            self.assertEqual(steps.api(runner.Run(fake, None, tmp, target='gateway'), step), [])
            self.assertEqual(fake.api_calls[0]['raw_body_base64'], encoded)
            for bad in (dict(step, raw_body_base64='not base64!'), dict(step, raw_body='x')):
                with self.assertRaises(steps.Infra):
                    steps.api(runner.Run(FakeFleet(), None, tmp, target='gateway'), bad)
        # The guest helper sends the decoded bytes, not their text.
        received = []

        class Connection:
            def __init__(self, *args, **kwargs):
                pass

            def request(self, method, target, body=None, headers=None):
                received.append(body)

            def getresponse(self):
                class Response:
                    status = 201

                    def read(self):
                        return b'{}'

                    def getheaders(self):
                        return []
                return Response()

            def close(self):
                pass

        request = {'method': 'PUT', 'url': 'http://gateway.test/api/v1/annotations/1/screenshot', 'headers': {},
                   'raw_body_base64': encoded}
        with patch('http.client.HTTPConnection', Connection), patch('sys.stdin') as stdin, \
                patch('builtins.print'):
            stdin.read.return_value = json.dumps(request)
            exec(fleet_module.GUEST_HTTP_HELPER, {'__name__': 'helper'})
        self.assertEqual(received, [png])

    def test_a_failed_act_after_an_agent_pause_still_resumes_it_and_cancels_the_tasks(self):
        calls = []

        def reply(status, body=None, operation=None):
            return {'status': status, 'headers': {}, 'request_id': None, 'body': body, 'text': None, 'secs': 0.01,
                    'operation': operation, 'operation_error': None}

        def route(request):
            method, path = request.get('method', 'GET'), request['path']
            calls.append((method, path))
            if method == 'POST' and path.endswith('/projects'):
                return reply(201, {'data': {'slug': request['body']['slug'], 'id': 7}})
            if method == 'POST' and path.endswith('/instances'):
                return reply(202, {'data': {'id': 'op-create'}}, {'status': 'succeeded'})
            if method == 'GET' and path.endswith('/instances'):
                rows = [{'id': 3, 'name': 'default', 'node': 'app-dev', 'project': 'p', 'kind': 'development',
                         'default': True}]
                return reply(200, {'data': rows})
            if method == 'POST' and path.endswith('/tasks'):
                return reply(201, {'data': {'id': 10 + sum(1 for c in calls if c == ('POST', path))}})
            if method == 'PATCH' and '/tasks/' in path:
                self.assertEqual(request['body'], {'status': 'todo'})
                return reply(200, {'data': {'status': 'todo', 'brief_review': {'state': 'pending'}}})
            if method == 'POST' and path.endswith('/deploy'):
                return reply(500, {'error': {'code': 'internal'}})
            if method == 'POST' and path.endswith('/cancel'):
                return reply(202, {'data': {'id': 'op-cancel'}}, {'status': 'succeeded'})
            if method == 'GET' and '/projects/' in path:
                return reply(404)
            return reply(200, {'data': {}})

        fake = FakeFleet(responses=[route] * 40)
        loaded = spec_module.load(PROOF_ROOT / 'task' / 'start.cases.yaml', PROOF_ROOT / 'batches.yaml')
        case = loaded.case('start-waits-for-default-refresh-and-resumes')
        with tempfile.TemporaryDirectory() as tmp:
            result, _ = runner.execute(case, fake, loaded, Path(tmp) / 'ev')
        self.assertEqual(result['verdict'], 'failed', result)
        self.assertFalse(any(path.endswith('/brief-reviews') for _, path in calls))
        signals = [command for node, command, _ in fake.sh_calls if node == 'app-dev']
        self.assertEqual([c.split('--signal=')[1].split()[0] for c in signals], ['STOP', 'CONT'])
        cancels = [path for method, path in calls if path.endswith('/cancel')]
        self.assertEqual(sorted(cancels), ['/api/v1/tasks/11/cancel', '/api/v1/tasks/12/cancel'])
        # The tasks go before their Project, and nothing after the failed deploy ran.
        self.assertLess(calls.index(('POST', cancels[-1])), calls.index(next(c for c in calls if '/projects/' in c[1])))
        self.assertFalse(any(path.endswith('/start') for _, path in calls))

    def test_github_signed_delivery_signs_the_exact_body_or_withholds_a_valid_signature(self):
        import hashlib
        import hmac

        from step_ops import github_fixture

        def reply(status, handled):
            return {'status': status, 'headers': {}, 'request_id': None, 'body': {'data': {'event': 'push', 'handled': handled}},
                    'text': None, 'secs': 0.01, 'operation': None, 'operation_error': None}

        body = {'repository': {'full_name': 'orbit-proof/signed-push'}, 'ref': 'refs/heads/main', 'after': '1' * 40}
        with tempfile.TemporaryDirectory() as tmp:
            fake = FakeFleet(responses=[reply(202, 'ignored'), reply(401, 'x'), reply(401, 'x')])
            run = runner.Run(fake, None, tmp, target='gateway')
            ignored = {'status': 202, 'json': [{'path': 'data.handled', 'equals': 'ignored'}]}
            self.assertEqual(github_fixture.github_signed_delivery(
                run, {'event': 'push', 'delivery': 'guid-1', 'body': body, 'expect': ignored}), [])
            github_fixture.github_signed_delivery(run, {'event': 'push', 'signature': 'none', 'body': body})
            github_fixture.github_signed_delivery(run, {'event': 'push', 'signature': 'other_body', 'body': body})
            signed, unsigned, other = fake.api_calls
            raw = signed['raw_body'].encode()
            want = 'sha256=' + hmac.new(github_fixture.WEBHOOK_SECRET.encode(), raw, hashlib.sha256).hexdigest()
            self.assertEqual(json.loads(raw), body)
            self.assertEqual((signed['path'], signed['headers']['X-Hub-Signature-256']), ('/api/v1/github/webhook', want))
            self.assertEqual((signed['headers']['X-GitHub-Event'], signed['headers']['X-GitHub-Delivery']), ('push', 'guid-1'))
            self.assertNotIn('X-Hub-Signature-256', unsigned['headers'])
            self.assertNotIn('X-GitHub-Delivery', unsigned['headers'])
            self.assertNotEqual(other['headers']['X-Hub-Signature-256'], want)
            with self.assertRaises(steps.Infra):
                github_fixture.github_signed_delivery(run, {'event': 'push', 'signature': 'forged', 'body': body})

    def test_task_cleanup_waits_out_a_busy_provision_within_its_bound(self):
        def reply(status, code=None, op=None):
            body = {'error': {'code': code}} if code else {'data': {'id': 'op'}}
            return {'status': status, 'headers': {}, 'request_id': None, 'body': body, 'text': None,
                    'secs': 0.01, 'operation': op, 'operation_error': None}

        busy = reply(409, 'extension.busy')
        cancelled = reply(202, op={'status': 'succeeded'})
        now = [0.0]
        slept = []

        def sleep(seconds):
            slept.append(seconds)
            now[0] += seconds

        original = (steps.TaskCleanup.clock, steps.TaskCleanup.sleep)
        steps.TaskCleanup.clock = staticmethod(lambda: now[0])
        steps.TaskCleanup.sleep = staticmethod(sleep)
        try:
            with tempfile.TemporaryDirectory() as tmp:
                # Busy while the provision hands off the first turn, then the cancel goes through, once.
                fake = FakeFleet(responses=[busy, busy, cancelled])
                cleanup = steps.TaskCleanup(runner.Run(fake, None, tmp, target='gateway'), 11)
                cleanup.finish(30)
                cleanup.finish(30)
                self.assertEqual(len(fake.api_calls), 3)
                self.assertEqual(slept, [1, 2])

                # Still busy at the bound: cleanup fails visibly instead of waiting on.
                now[0], slept[:] = 0.0, []
                fake = FakeFleet(responses=[busy] * 100)
                with self.assertRaisesRegex(steps.Infra, 'still extension.busy after 120s'):
                    steps.TaskCleanup(runner.Run(fake, None, tmp, target='gateway'), 12).finish(30)
                self.assertLessEqual(sum(slept), steps.TASK_CANCEL_BUSY_SECONDS)
                self.assertGreater(len(fake.api_calls), 10)

                # Any other refusal is not retried.
                now[0], slept[:] = 0.0, []
                fake = FakeFleet(responses=[reply(409, 'operation.target_busy'), cancelled])
                with self.assertRaisesRegex(steps.Infra, 'HTTP 409 operation.target_busy'):
                    steps.TaskCleanup(runner.Run(fake, None, tmp, target='gateway'), 13).finish(30)
                self.assertEqual((len(fake.api_calls), slept), (1, []))
        finally:
            steps.TaskCleanup.clock, steps.TaskCleanup.sleep = (staticmethod(original[0]),
                                                                staticmethod(original[1]))

    def test_a_private_network_that_fails_halfway_is_removed_at_cleanup(self):
        from step_ops import private_network
        ran = []

        class Guests:
            nodes = {'app-dev': {'instance': 'app-dev', 'ip': '10.232.2.12'},
                     'app-prod': {'instance': 'app-prod', 'ip': '10.232.2.13'}}

            def refuse_write(self, _what):
                pass

            def sh(self, node, command, **_options):
                ran.append((node, command))
                return Mock(returncode=1 if node == 'app-prod' else 0, stderr='no such device')

        def incus(_fleet, *args, **_options):
            ran.append(args)

        run = Mock(fleet=Guests(), background=[])
        with patch.object(private_network, 'incus', incus):
            with self.assertRaises(steps.Infra):
                private_network.private_network(run, {'nodes': ['app-dev', 'app-prod']})
            self.assertIn(('app-dev', 'ip addr add 10.232.2.12/32 dev orbit && ip link set orbit up && '
                                      'ip route replace 10.232.2.13/32 dev orbit src 10.232.2.12'), ran)
            ran.clear()
            steps.cleanup(run)
        self.assertEqual(ran, [('config', 'device', 'remove', 'app-dev', 'orbit'),
                               ('config', 'device', 'remove', 'app-prod', 'orbit'),
                               ('network', 'delete', 'oe-private')])

    def test_agent_pause_resumes_once_and_a_failed_resume_is_retried_at_cleanup(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake = FakeFleet(sh_responses=[subprocess.CompletedProcess([], 0, '', '')] * 2)
            run = runner.Run(fake, None, tmp, target='gateway')
            self.assertEqual(steps.agent_pause(run, {'on': 'app-dev', 'paused': True}), [])
            self.assertEqual(steps.agent_pause(run, {'on': 'app-dev', 'paused': False}), [])
            steps.cleanup(run)
            self.assertEqual(len(fake.sh_calls), 2, fake.sh_calls)
            self.assertTrue(steps.agent_pause(run, {'on': 'app-dev', 'paused': False}))

            fake = FakeFleet(sh_responses=[subprocess.CompletedProcess([], 0, '', ''),
                                           subprocess.CompletedProcess([], 1, '', 'busy')])
            run = runner.Run(fake, None, tmp, target='gateway')
            steps.agent_pause(run, {'on': 'app-dev', 'paused': True})
            self.assertTrue(steps.agent_pause(run, {'on': 'app-dev', 'paused': False}))
            steps.cleanup(run)
            self.assertEqual([c.split('--signal=')[1].split()[0] for _, c, _ in fake.sh_calls],
                             ['STOP', 'CONT', 'CONT'])

    def test_read_only_rejects_writes_even_when_no_operation_is_expected(self):
        for method in ('POST', 'put', 'PATCH', 'DELETE'):
            step = spec_module.Step('api', {'method': method, 'path': 'github/app',
                                            'expect': {'request': 'none'}}, 'step')
            for stage in (spec_module.Stage([step], []), spec_module.Stage([], [step])):
                with self.subTest(method=method, stage=stage), self.assertRaisesRegex(spec_module.SpecError, 'read_only'):
                    spec_module.check_read_only('case', [], [stage], None)

    def test_read_only_rejects_mcp_steps_that_use_http_post(self):
        for name in ('mcp', 'mcp_list'):
            step = spec_module.Step(name, {'expect': {'request': 'none'}} if name == 'mcp' else {})
            with self.subTest(step=name), self.assertRaisesRegex(spec_module.SpecError, 'read_only'):
                spec_module.check_read_only('case', [], [spec_module.Stage([step], [])], None)

    def test_read_only_rejects_orbits_mutating_gets(self):
        for path in ('conn/environments/env-1/session', '/api/v1/conn/environments/${env}/session',
                     'github/app/callback', 'github/token', '/api/v1/github//token?project=x',
                     '/api/v1/github/%74oken', '/api/v1/nodes/../github/token'):
            for method in ('GET', 'HEAD'):
                step = spec_module.Step('api', {'method': method, 'path': path, 'expect': {'request': 'none'}}, 'step')
                with self.subTest(path=path, method=method):
                    self.assertFalse(spec_module.is_read_step(step))
                    with self.assertRaisesRegex(spec_module.SpecError, 'read_only'):
                        spec_module.check_read_only('case', [], [spec_module.Stage([step], [])], None)
        read = spec_module.Step('api', {'method': 'GET', 'path': 'github/app', 'expect': {'request': 'none'}}, 'step')
        self.assertTrue(spec_module.is_read_step(read))
        # The request runs before `expect` is checked, so a GET without the no-Operation assertion is no read step.
        self.assertFalse(spec_module.is_read_step(spec_module.Step('api', {'method': 'GET', 'path': 'github/app'}, 'step')))

    def test_route_loop_stop_writes_its_stop_file_so_it_is_no_read_step(self):
        self.assertNotIn('route_loop_stop', spec_module.registry.locked('read'))

    def test_read_only_fleet_refuses_writes_at_the_transport(self):
        transport = fleet_module.Fleet(FakeFleet().nodes)
        transport.read_only = True
        with patch.object(fleet_module.subprocess, 'run') as run:
            for request in ({'method': 'POST', 'path': '/api/v1/nodes'}, {'method': 'DELETE', 'path': '/api/v1/nodes/web'},
                            {'method': 'GET', 'path': '/api/v1/github/token'},
                            {'method': 'GET', 'path': '/api/v1/conn/environments/env-1/session'}):
                with self.subTest(request=request), self.assertRaises(fleet_module.ReadOnlyViolation):
                    transport.api(request)
            with self.assertRaises(fleet_module.ReadOnlyViolation):
                transport.sh('app-dev', 'touch /tmp/stop')
            with self.assertRaises(fleet_module.ReadOnlyViolation):
                transport.reset()
            run.assert_not_called()
            run.return_value = subprocess.CompletedProcess([], 0, '', '')
            transport.sh('app-dev', 'cat /etc/os-release', read=True)
            run.assert_called_once()

    def test_read_only_job_marks_its_fleet_read_only(self):
        fake = FakeFleet(responses=[
            {'status': 200, 'headers': {}, 'request_id': None, 'body': {'status': 'ok'}, 'text': None, 'secs': 0.01, 'operation': None, 'operation_error': None},
        ])
        with tempfile.TemporaryDirectory() as tmp:
            runner.run_job('hub:status', PROOF_ROOT / 'hub' / 'status.cases.yaml', PROOF_ROOT / 'batches.yaml',
                           case_filter=['health-unauthenticated'], read_only=True, evidence=tmp, fleet=fake)
        self.assertTrue(fake.read_only)

    def test_read_only_mode_skips_mutating_cases_and_never_resets(self):
        class GuardedFleet(FakeFleet):
            def reset(self, *a, **kw):
                raise AssertionError('read_only must never call fleet.reset')

            def enroll_node(self, *a, **kw):
                raise AssertionError('read_only must never run batch setup')

        fake = GuardedFleet(responses=[
            {'status': 200, 'headers': {}, 'request_id': None, 'body': {'status': 'ok'}, 'text': None, 'secs': 0.01, 'operation': None, 'operation_error': None},
        ])
        with tempfile.TemporaryDirectory() as tmp:
            verdict, _ = runner.run_job(
                'hub:status',
                PROOF_ROOT / 'hub' / 'status.cases.yaml',
                PROOF_ROOT / 'batches.yaml',
                case_filter=['health-unauthenticated'],
                read_only=True,
                evidence=tmp,
                fleet=fake,
            )
            self.assertTrue(verdict['ok'], verdict)
            self.assertTrue(verdict['read_only'])
            self.assertEqual(verdict['summary']['passed'], 1)

    def test_read_only_github_job_only_sends_the_status_request(self):
        fleet = FakeFleet([{'status': 404, 'body': {'error': {'code': 'github.app_missing'}}}])
        with tempfile.TemporaryDirectory() as tmp:
            verdict, _ = runner.run_job('github:app:show', PROOF_ROOT / 'github' / 'app.cases.yaml',
                                        runner.BATCHES, read_only=True, evidence=tmp, fleet=fleet)
        self.assertTrue(verdict['ok'], verdict)
        self.assertEqual([(call['method'], call['path']) for call in fleet.api_calls],
                         [('GET', '/api/v1/github/app')])

    def test_yaml_12_on_key_not_boolean(self):
        data = spec_module.read_yaml(PROOF_ROOT / 'env' / 'sync.cases.yaml')
        self.assertEqual(data['command'], 'env:sync')


class CheckJsonAndRedactionTest(unittest.TestCase):
    def test_check_json_operators(self):
        doc = {
            'data': {
                'id': 'op-1',
                'count': 5,
                'tags': ['a', 'b'],
                'nested': {'k': 'hello world', 'empty': None},
            }
        }
        failures = steps.check_json(doc, [
            {'path': 'data.id', 'equals': 'op-1', 'matches': '^op-\\d+$'},
            {'path': 'data.count', 'gte': 5, 'lte': 10, 'type': 'number'},
            {'path': 'data.tags', 'len': 2, 'contains': 'a', 'not_contains': 'z'},
            {'path': 'data.nested.k', 'contains': 'world'},
            {'path': 'data.nested.empty', 'is_null': True},
            {'path': 'data.missing_key', 'absent': True},
            {'path': 'data', 'has_keys': ['id', 'count'], 'lacks_keys': ['secret']},
        ])
        self.assertEqual(failures, [])

    def test_redaction_strips_credentials_from_evidence(self):
        cleaned = steps.redacted({
            'token': 'abc',
            'access_token': 'xyz',
            'headers': {'Authorization': 'Bearer test-credential'},
            'data': {'credentials': {'nats_seed': 'test-seed'}},
        })
        self.assertEqual(cleaned['token'], '[REDACTED]')
        self.assertEqual(cleaned['access_token'], '[REDACTED]')
        self.assertEqual(cleaned['headers']['Authorization'], '[REDACTED]')
        self.assertEqual(cleaned['data']['credentials']['nats_seed'], '[REDACTED]')


    def test_failed_json_assertion_omits_credential_values(self):
        failures = steps.check_json({'data': {'token': 'issued-proof-grant'}}, [
            {'path': 'data.token', 'absent': True},
            {'path': 'data.token', 'equals': 'expected-proof-grant'},
        ])
        self.assertEqual(len(failures), 2)
        self.assertNotIn('proof-grant', ' '.join(failures))

    def test_environment_value_is_checked_and_scrubbed_from_evidence(self):
        value = 'proof-secret-value'
        fleet = FakeFleet(responses=[{
            'status': 202, 'body': {'data': {'id': 'operation-id'}},
            'operation': {'status': 'succeeded', 'result': {'message': f'echoed {value}'}},
        }])
        with tempfile.TemporaryDirectory() as evidence:
            run = runner.Run(fleet, None, evidence, target='app-dev')
            failures = steps.api(run, {
                'method': 'PUT', 'path': 'instances/1/environment/APP_NAME',
                'body': {'value': value},
                'expect': {'status': 202, 'lacks_value': True,
                           'operation': [{'path': 'status', 'equals': 'succeeded'}]},
            })
            saved = (Path(evidence) / 'api-1.json').read_text()
        self.assertIn('exposes the supplied environment value', failures[0])
        self.assertNotIn(value, saved)
        self.assertIn('[REDACTED]', saved)


class StrictCheckJsonTest(unittest.TestCase):
    def test_every_colocated_matcher_runs_after_present_or_not_null(self):
        doc = {'data': {'id': 'op-1', 'tags': ['a']}}
        for flag in ('present', 'not_null'):
            with self.subTest(flag=flag):
                failures = steps.check_json(doc, [
                    {'path': 'data.id', flag: True, 'equals': 'op-2'},
                    {'path': 'data.id', flag: True, 'matches': '^x'},
                    {'path': 'data', flag: True, 'has_keys': ['missing']},
                    {'path': 'data.tags', flag: True, 'contains': 'z'},
                ])
                self.assertEqual(len(failures), 4, failures)
        self.assertEqual(len(steps.check_json(doc, [{'path': 'data.gone', 'present': True, 'equals': 1}])), 1)

    def test_booleans_never_equal_numbers(self):
        doc = {'yes': True, 'no': False, 'one': 1, 'zero': 0, 'list': [1, 0], 'flags': [True]}
        failures = steps.check_json(doc, [
            {'path': 'yes', 'equals': 1}, {'path': 'no', 'equals': 0}, {'path': 'one', 'equals': True},
            {'path': 'zero', 'equals': False}, {'path': 'yes', 'in': [1]}, {'path': 'list', 'contains': True},
            {'path': 'list', 'equals': [True, False]}, {'path': 'flags', 'contains': 1},
        ])
        self.assertEqual(len(failures), 8, failures)
        self.assertEqual(steps.check_json(doc, [
            {'path': 'yes', 'equals': True, 'not_equals': 1}, {'path': 'one', 'equals': 1.0, 'not_in': [True]},
            {'path': 'list', 'not_contains': False}, {'path': 'flags', 'not_contains': 1},
        ]), [])

    def test_not_contains_and_lacks_keys_fail_on_the_wrong_type(self):
        failures = steps.check_json({'n': 5, 's': 'text'}, [
            {'path': 'n', 'not_contains': 'x'}, {'path': 's', 'lacks_keys': ['secret']},
        ])
        self.assertEqual(len(failures), 2, failures)

    def test_unknown_or_missing_matchers_fail(self):
        failures = steps.check_json({'a': 1}, [{'path': 'a', 'equal': 2}, {'path': 'a'}, {'path': 'a', 'type': 'int'}])
        self.assertEqual(len(failures), 3, failures)
        self.assertIn('unknown matchers', failures[0])

    def test_validate_refuses_a_matcher_typo_in_any_assertion(self):
        for expect in ("{status: 200, json: [{path: data.id, equal: x}]}",
                       "{status: 202, operation: [{path: status, eqauls: succeeded}]}",
                       "{status: 200, text: {contain: x}}",
                       "{status: 200, headers: {content-type: {match: json}}}",
                       "{status: 200, json: [{path: data, absent: true, equals: 1}]}"):
            with self.subTest(expect=expect), tempfile.TemporaryDirectory() as tmp:
                cases_file = Path(tmp) / 'typo.cases.yaml'
                cases_file.write_text(
                    'command: hub:status\nchart: hub/status\ntarget: gateway\nsources: [gateway]\n'
                    'cases:\n  - id: typo\n    batch: fresh-fleet\n    covers: [main]\n    summary: typo\n'
                    f'    act:\n      - api: {{method: GET, path: hub/status, expect: {expect}}}\n    expect: []\n')
                with self.assertRaisesRegex(spec_module.SpecError, 'typo act'):
                    spec_module.load(cases_file, PROOF_ROOT / 'batches.yaml')

    def test_evidence_redacts_secret_like_keys_environment_values_and_embedded_json(self):
        cleaned = steps.redacted({
            'api_key': 'k1', 'secret_access_key': 's1', 'access_key_id': 'a1', 'webhook_secret': 'w1',
            'cliproxy_management_key': 'c1', 'nkey_seed': 'n1', 'ssh_passphrase': 'p1', 'refresh_token': 'r1',
            'Idempotency-Key': 'visible-key', 'name': 'visible-name',
            'environment': {'APP_KEY': 'base64:e1', 'DB_PASSWORD': 'e2', 'APP_NAME': 'visible-app'},
            'variables': [{'name': 'STRIPE_SECRET', 'value': 'e3'}, {'name': 'APP_ENV', 'value': 'visible-env'}],
            'result': {'content': [{'type': 'text', 'text': json.dumps({'data': {
                'token': 't1', 'environment': {'AWS_SECRET_ACCESS_KEY': 'e4'}, 'id': 'visible-id'}})}]},
        })
        text = json.dumps(cleaned)
        for secret in ('k1', 's1', 'a1', 'w1', 'c1', 'n1', 'p1', 'r1', 'e1', 'e2', 'e3', 'e4', 't1'):
            self.assertNotIn(secret, text)
        for kept in ('visible-key', 'visible-name', 'visible-app', 'visible-env', 'visible-id'):
            self.assertIn(kept, text)

    def test_mcp_evidence_never_holds_a_plaintext_secret_from_the_tool_reply(self):
        reply = {'jsonrpc': '2.0', 'id': 1, 'result': {'content': [{'type': 'text', 'text': json.dumps(
            {'data': {'api_key': 'sk-live-proof', 'webhook_secret': 'whsec-proof'}})}]}}
        fleet = FakeFleet(responses=[{'status': 200, 'headers': {}, 'request_id': None, 'body': reply,
                                      'tool': json.loads(reply['result']['content'][0]['text']), 'text': None,
                                      'secs': 0.01, 'operation': None, 'operation_error': None}])
        with tempfile.TemporaryDirectory() as evidence:
            run = runner.Run(fleet, None, evidence, target='gateway')
            self.assertEqual(steps.mcp(run, {'tool': 'analytics-credentials', 'expect': {
                'json': [{'path': 'data.api_key', 'not_null': True}]}}), [])
            saved = (Path(evidence) / 'mcp-1.json').read_text()
        self.assertNotIn('sk-live-proof', saved)
        self.assertNotIn('whsec-proof', saved)


class FleetTransportTest(unittest.TestCase):
    @staticmethod
    def response(status, body):
        stdout = json.dumps({'status': status, 'headers': {}, 'text': json.dumps(body), 'secs': 0.01})
        return subprocess.CompletedProcess([], 0, stdout, '')

    def assert_request(self, call, source, method, path):
        argv = call.args[0]
        self.assertEqual(argv[-6:-3], ['exec', source, '--'])
        payload = json.loads(call.kwargs['input'])
        self.assertEqual(payload['url'], 'http://10.232.2.11:8080' + path)
        self.assertEqual(payload['method'], method)
        self.assertNotIn('authorization', {name.lower() for name in payload['headers']})

    def test_reset_restores_attached_custom_volumes_before_starting_guests(self):
        transport = fleet_module.Fleet(FakeFleet().nodes)
        calls = []

        def run(argv, **kwargs):
            calls.append(argv)
            result = 'app-dev-instance-pool\n' if 'list' in argv else ''
            return subprocess.CompletedProcess(argv, 0, result, '')

        with patch.object(fleet_module.subprocess, 'run', side_effect=run), \
             patch.object(transport, 'wait_gateway_ready'), patch.object(transport, 'wait_nodes_online'):
            transport.reset()
        restore = ['incus', 'storage', 'volume', 'snapshot', 'restore', 'inner', 'app-dev-instance-pool', 'base']
        self.assertIn(restore, calls)
        self.assertLess(calls.index(restore), calls.index(['incus', 'start', 'app-dev']))

    def test_default_request_runs_from_gateway_without_authorization_in_both_clone_modes(self):
        for clone in ('', 'proof-clone'):
            with self.subTest(clone=clone):
                fleet = fleet_module.Fleet(FakeFleet().nodes, outer_clone=clone)
                with patch.object(fleet_module.subprocess, 'run', return_value=self.response(200, {})) as run:
                    fleet.api({'path': '/api/v1/hub/status'})
                self.assertEqual(run.call_count, 1)
                self.assert_request(run.call_args, 'gateway', 'GET', '/api/v1/hub/status')
                if clone:
                    self.assertIn(clone, run.call_args.args[0])

    def test_operation_polls_preserve_the_calling_peer_address(self):
        fleet = fleet_module.Fleet(FakeFleet().nodes, outer_clone='')
        with patch.object(fleet_module.subprocess, 'run', side_effect=[
            self.response(202, {'data': {'id': 'op-1'}}),
            self.response(200, {'data': {'status': 'running'}}),
            self.response(200, {'data': {'status': 'succeeded'}}),
        ]) as run, patch.object(fleet_module.time, 'sleep'):
            reply = fleet.api({'method': 'POST', 'path': '/api/v1/instances/5/setup', 'as': 'app-prod', 'follow': 'data.id'})
        self.assertEqual(reply['operation'], {'status': 'succeeded'})
        self.assertIsNone(reply['operation_error'])
        start, first_poll, second_poll = run.call_args_list
        self.assert_request(start, 'app-prod', 'POST', '/api/v1/instances/5/setup')
        for poll in (first_poll, second_poll):
            self.assert_request(poll, 'app-prod', 'GET', '/api/v1/operations/op-1')


class RunnerExecutionTest(unittest.TestCase):
    def test_project_fixture_destroys_dependents_before_releasing_repository(self):
        slug = 'proof-cleanup'
        instances = [
            {'id': 1, 'project': slug, 'kind': 'development', 'default': True},
            {'id': 2, 'project': slug, 'kind': 'development', 'default': False},
            {'id': 3, 'project': slug, 'kind': 'production', 'default': False},
        ]
        destroyed = {'status': 202, 'operation': {'status': 'succeeded'}}
        fleet = FakeFleet(responses=[
            {'status': 201, 'body': {'data': {'slug': slug}}},
            {'status': 200},
            {'status': 200, 'body': {'data': instances}},
            destroyed, destroyed, destroyed,
            {'status': 200},
        ])
        with tempfile.TemporaryDirectory() as evidence:
            run = runner.Run(fleet, None, evidence, target='app-dev')
            self.assertEqual(steps.project_fixture(run, {'as': 'proj', 'slug': slug}), [])
            steps.cleanup(run)
            self.assertTrue((Path(evidence) / 'fixture-cleanup-7.json').exists())
        deleted = [call['path'] for call in fleet.api_calls if call['method'] == 'DELETE']
        self.assertEqual(deleted, [
            '/api/v1/instances/3', '/api/v1/instances/2', '/api/v1/instances/1',
            f'/api/v1/projects/{slug}',
        ])

    def test_failed_act_precondition_stops_writes_in_this_and_later_stages(self):
        suite = spec_module.load(PROOF_ROOT / 'github' / 'app.cases.yaml', runner.BATCHES)
        case = suite.case('show-sync-destroy-and-webhook-refuse-when-unconfigured')
        for staged in (False, True):
            with self.subTest(staged=staged), tempfile.TemporaryDirectory() as tmp:
                if staged:
                    act = case.stages[0].act
                    case.stages = [spec_module.Stage(act[:2], []), spec_module.Stage(act[2:], [])]
                fleet = FakeFleet()  # The initial GET succeeds: an App already exists.
                result, _ = runner.execute(case, fleet, suite, Path(tmp))
                self.assertEqual((result['verdict'], result['cause']), ('failed', 'assertion'))
                self.assertIn('HTTP 200, expected 404', result['failed'][0])
                self.assertEqual([call['method'] for call in fleet.api_calls], ['GET'])

    def test_mcp_and_api_case_execution(self):
        fake = FakeFleet(responses=[
            {
                'status': 200,
                'headers': {'content-type': 'application/json'},
                'request_id': 'req-1',
                'body': {'jsonrpc': '2.0', 'id': 1, 'result': {'protocolVersion': '2025-11-25', 'capabilities': {'tools': {}}}},
                'text': None, 'secs': 0.02, 'operation': None, 'operation_error': None,
            },
        ])
        loaded = spec_module.load(PROOF_ROOT / 'mcp' / 'tools.cases.yaml', PROOF_ROOT / 'batches.yaml')
        case = loaded.case('initialize-protocol')
        with tempfile.TemporaryDirectory() as tmp:
            result, receipt = runner.execute(case, fake, loaded, Path(tmp) / 'ev')
            self.assertEqual(result['verdict'], 'passed', result)
            self.assertEqual(fake.api_calls[0]['path'], '/mcp')
            self.assertEqual(len(receipt['steps']), 2)

    def test_env_file_step_never_records_values(self):
        fake = FakeFleet(sh_responses=[
            subprocess.CompletedProcess([], 0, 'orbit orbit 640 regular file\nabcdef0123456789\nAPP_ENV\nPROOF_KEY\n', ''),
        ])
        loaded = spec_module.load(PROOF_ROOT / 'env' / 'sync.cases.yaml', PROOF_ROOT / 'batches.yaml')
        with tempfile.TemporaryDirectory() as tmp:
            run = runner.Run(fake, loaded, Path(tmp) / 'ev')
            failures = steps.env_file(run, {
                'on': 'app-dev',
                'path': '/srv/workspace/.env',
                'expect': [
                    {'path': 'mode', 'equals': '0640'},
                    {'path': 'keys', 'equals': ['APP_ENV', 'PROOF_KEY']},
                    {'path': 'has.PROOF_KEY', 'equals': True},
                ],
            })
            self.assertEqual(failures, [])
            saved = json.loads((Path(tmp) / 'ev' / 'env-file-1.json').read_text())
            self.assertEqual(saved['keys'], ['APP_ENV', 'PROOF_KEY'])

    def test_enroll_node_removes_offline_existing_node_with_offline_force(self):
        nodes = {
            'gateway': {'instance': 'gateway', 'name': 'gateway', 'ip': '10.232.2.11'},
            'app-dev': {'instance': 'app-dev', 'name': 'app-dev', 'ip': '10.232.2.12'},
            'app-prod': {'instance': 'app-prod', 'name': 'app-prod', 'ip': '10.232.2.13'},
        }
        fleet = fleet_module.Fleet(nodes, gateway_url='http://10.232.2.11:8080')
        calls = []
        responses = [
            {'status': 200, 'body': {'data': {'name': 'app-prod', 'online': False}}},
            {'status': 202, 'body': {'data': {'id': 'op-rem'}}, 'operation': {'status': 'succeeded'}},
            {'status': 202, 'body': {'data': {'id': 'op-add'}}, 'operation': {'status': 'succeeded'}},
            {'status': 200, 'body': {'data': {'name': 'app-prod', 'online': True, 'roles': []}}},
        ]
        fleet.api = lambda req, timeout=60: (calls.append(req), responses.pop(0))[1]
        sh_replies = [
            subprocess.CompletedProcess([], 0, 'SHA256:abc123\n', ''),
            subprocess.CompletedProcess([], 0, '', ''),
            subprocess.CompletedProcess([], 0, '', ''),
        ]
        fleet.sh = lambda node, cmd, timeout=60, stdin_text=None: sh_replies.pop(0)
        old_mono = fleet_module.time.monotonic
        ticks = iter([0.0, 30.0, 0.0, 1.0])
        fleet_module.time.monotonic = lambda: next(ticks)
        try:
            fleet.enroll_node('app-prod')
        finally:
            fleet_module.time.monotonic = old_mono
        delete_calls = [c for c in calls if c['method'] == 'DELETE']
        self.assertEqual(len(delete_calls), 1)
        self.assertEqual(delete_calls[0]['body'], {'offline': True, 'force': True})
        self.assertEqual(calls[2]['body']['wireguard_ip'], '10.232.2.13')

    def test_wait_nodes_online_waits_for_agents_and_ignores_the_serving_record(self):
        fleet = fleet_module.Fleet(FakeFleet().nodes)
        gateway = {'name': 'gateway', 'agent': {'state': 'agentless', 'since': None}, 'online': False}
        responses = [
            {'status': 200, 'body': {'data': [gateway, {'name': 'app-dev', 'agent': {'state': 'offline', 'since': None}, 'online': False}]}},
            {'status': 200, 'body': {'data': [gateway, {'name': 'app-dev', 'agent': {'state': 'online', 'since': None}, 'online': True}]}},
        ]
        with patch.object(fleet, 'api', side_effect=responses) as api, patch.object(fleet_module.time, 'sleep') as sleep:
            fleet.wait_nodes_online(seconds=5)
        self.assertEqual(api.call_count, 2)
        sleep.assert_called_once()


    def test_reset_restores_the_instance_pools_with_the_guests(self):
        fleet = fleet_module.Fleet(FakeFleet().nodes)
        calls = []

        def run(argv, **kwargs):
            calls.append(argv)
            out = 'app-dev-instance-pool\napp-prod-release-pool\n' if argv[1:4] == ['storage', 'volume', 'list'] else ''
            return subprocess.CompletedProcess(argv, 0, out, '')

        with patch.object(fleet_module.subprocess, 'run', side_effect=run), \
                patch.object(fleet, 'wait_gateway_ready', return_value={}), patch.object(fleet, 'wait_nodes_online'):
            fleet.reset()
        restores = [c[1:] for c in calls if c[1:3] in (['snapshot', 'restore'], ['storage', 'volume'])]
        self.assertIn(['storage', 'volume', 'snapshot', 'restore', 'inner', 'app-dev-instance-pool', 'base'], restores)
        self.assertIn(['storage', 'volume', 'snapshot', 'restore', 'inner', 'app-prod-release-pool', 'base'], restores)
        starts = [i for i, c in enumerate(calls) if c[1] == 'start']
        pools = [i for i, c in enumerate(calls) if c[1:5] == ['storage', 'volume', 'snapshot', 'restore']]
        self.assertLess(max(pools), min(starts))


class ApiExtensionBusyRetryTest(unittest.TestCase):
    @staticmethod
    def _reply(status, body=None, text=None, operation=None):
        return {'status': status, 'headers': {}, 'request_id': None, 'body': body, 'text': text,
                'secs': 0.01, 'operation': operation, 'operation_error': None}

    def _run(self, fake, step_args):
        with tempfile.TemporaryDirectory() as tmp:
            run = runner.Run(fake, None, tmp, target='gateway')
            run.names['web.id'] = 42
            slept = []
            with patch.object(steps.time, 'sleep', side_effect=slept.append):
                failures = steps.api(run, run.resolve(step_args))
            return failures, slept, sorted(p.name for p in Path(tmp).glob('api-*.json')), run

    def test_finish_late_turn_default_terminal_transient_and_op_snapshot(self):
        loaded = spec_module.load(PROOF_ROOT / 'task' / 'finish.cases.yaml', PROOF_ROOT / 'batches.yaml')
        opted = [s.args for c in loaded.cases for s in spec_module.case_steps(c) if s.args.get('retry_on_extension_busy')]
        self.assertEqual(len(opted), 1)
        late = opted[0]
        self.assertEqual((late['method'], late['path']), ('POST', 'tasks/${web.id}/turns'))
        busy = self._reply(409, {'error': {'code': 'extension.busy', 'message': 'Another request holds this extension resource.'}})
        finishing = self._reply(409, {'error': {'code': 'tasks.already_finishing', 'message': 'Already finishing.'}})

        # Default api (no opt-in) does not retry; terminal first attempt does not sleep.
        fake = FakeFleet(responses=[busy, finishing])
        failures, slept, evidence, _ = self._run(fake, {k: v for k, v in late.items() if k != 'retry_on_extension_busy'})
        self.assertEqual((len(fake.api_calls), slept, evidence), (1, [], ['api-1.json']))
        self.assertIn('extension.busy', failures[0])

        fake = FakeFleet(responses=[finishing])
        self.assertEqual(self._run(fake, late)[:3], ([], [], ['api-1.json']))
        self.assertEqual(len(fake.api_calls), 1)

        # Transient busy retries unchanged inputs with short bounded delays and per-attempt evidence.
        fake = FakeFleet(responses=[busy, busy, finishing])
        fake.ops = [{'id': 'op-check-1', 'kind': 'tasks.check'}]
        self.assertEqual(self._run(fake, late)[:3], ([], [0.1, 0.25], ['api-1.json', 'api-2.json', 'api-3.json']))
        self.assertEqual(len(fake.api_calls), 3)
        self.assertTrue(all(call == fake.api_calls[0] for call in fake.api_calls))

        # request: none snapshot spans all attempts: an Operation started on a retry fails.
        fake = FakeFleet()
        fake.ops = [{'id': 'op-check-1', 'kind': 'tasks.check'}]
        fake.responses = [busy, lambda _req: (fake.ops.append({'id': 'op-turn-c'}), finishing)[1]]
        failures, slept, _, _ = self._run(fake, late)
        self.assertEqual((len(fake.api_calls), slept), (2, [0.1]))
        self.assertTrue(any('started Operation(s)' in f and 'op-turn-c' in f for f in failures), failures)

    def test_busy_retry_rejects_unexpected_transport_errors_and_exhaustion(self):
        loaded = spec_module.load(PROOF_ROOT / 'task' / 'finish.cases.yaml', PROOF_ROOT / 'batches.yaml')
        late = [s.args for c in loaded.cases for s in spec_module.case_steps(c) if s.args.get('retry_on_extension_busy')][0]
        busy = self._reply(409, {'error': {'code': 'extension.busy', 'message': 'Another request holds this extension resource.'}})
        finishing = self._reply(409, {'error': {'code': 'tasks.already_finishing', 'message': 'Already finishing.'}})
        for label, reply in (
            ('other-409', self._reply(409, {'error': {'code': 'tasks.turn_in_progress', 'message': 'Refused.'}})),
            ('non-409-busy', self._reply(500, {'error': {'code': 'extension.busy', 'message': 'Refused.'}})),
            ('unexpected-202', self._reply(202, {'data': {'id': 'op-turn-c'}})),
            ('busy-with-op', self._reply(409, {'error': {'code': 'extension.busy', 'message': 'busy'}}, operation={'status': 'running'})),
            ('non-json-409', self._reply(409, None, text='409 conflict')),
            ('malformed-409', self._reply(409, {'error': {'code': 'extension.busy'}})),
        ):
            with self.subTest(case=label):
                fake = FakeFleet(responses=[reply, finishing])
                failures, slept, _, _ = self._run(fake, late)
                self.assertEqual((len(fake.api_calls), slept, bool(failures)), (1, [], True), label)

        fake = FakeFleet(responses=[busy, self._reply(202, {'data': {'id': 'op-turn-c'}}), finishing])
        failures, slept, _, _ = self._run(fake, late)
        self.assertEqual((len(fake.api_calls), slept, bool(failures)), (2, [0.1], True))

        def boom(_req):
            raise fleet_module.FleetError('connection reset')

        fake = FakeFleet(responses=[boom, finishing])
        with self.assertRaisesRegex(steps.Infra, 'connection reset'):
            self._run(fake, late)
        self.assertEqual(len(fake.api_calls), 1)

        # Exhaustion fails after the full bounded schedule (<4s), keeps all evidence, and never saves.
        fake = FakeFleet(responses=[busy] * 10)
        failures, slept, evidence, run = self._run(fake, {**late, 'save': {'error.code': 'saved_code'}})
        self.assertEqual(slept, list(steps.API_BUSY_BACKOFF))
        self.assertLess(sum(slept), 4.0)
        self.assertEqual((len(fake.api_calls), len(evidence)), (len(steps.API_BUSY_BACKOFF) + 1,) * 2)
        self.assertTrue(any('tasks.already_finishing' in f for f in failures), failures)
        self.assertTrue(any('still HTTP 409 extension.busy after 6 attempts' in f for f in failures), failures)
        self.assertNotIn('saved_code', run.names)


if __name__ == '__main__':
    unittest.main()


class BusySwapRetryFixtureTest(unittest.TestCase):
    """Fixtures of the busy agent swap proofs (hub/release-automation, node/converge)."""

    CASES = (
        'command: hub:status\n'
        'chart: hub/status\n'
        'target: gateway\n'
        'sources: [gateway]\n'
        'cases:\n'
        '  - id: transfer\n'
        '    batch: fresh-fleet\n'
        '{pending}'
        '    covers: [busy-swap]\n'
        '    summary: Holds a replica relay.\n'
        '    setup:\n'
        '      - replica_relay_hold: {{as: relay, on: app-dev, destination: app-dev-2}}\n'
        '    act:\n'
        '      - replica_relay_finish: {{relay: relay}}\n'
        '    expect: []\n'
    )

    def load(self, pending):
        with tempfile.TemporaryDirectory() as tmp:
            cases_file = Path(tmp) / 'busy.cases.yaml'
            cases_file.write_text(self.CASES.format(pending=pending))
            return spec_module.load(cases_file, PROOF_ROOT / 'batches.yaml')

    def test_an_unbuilt_fixture_runs_only_in_a_pending_case_that_names_it(self):
        with self.assertRaisesRegex(spec_module.SpecError, r"not built yet; mark the case pending"):
            self.load('')
        with self.assertRaisesRegex(spec_module.SpecError, r"must name the missing fixtures \['replica_relay_finish'\]"):
            self.load('    pending: replica_relay_hold needs a second app-dev node\n')
        loaded = self.load('    pending: replica_relay_hold and replica_relay_finish need app-dev-2\n')
        self.assertEqual(loaded.cases, [])
        self.assertEqual(list(loaded.pending), ['transfer'])

    def test_every_busy_swap_case_that_cannot_run_reports_its_missing_fixture(self):
        table = steps.registry.table()
        unbuilt = {name for name, item in table.items() if item.function is None}
        self.assertTrue({'replica_relay_hold', 'release_source_fixture'} <= unbuilt)
        names = set()
        for family, file in (('hub', 'release-automation-busy-swap'), ('node', 'converge-busy-swap'),
                             ('hub', 'release-automation'), ('node', 'converge'),
                             ('task', 'resolve-conflicts'), ('instance', 'transfer')):
            loaded = spec_module.load(PROOF_ROOT / family / f'{file}.cases.yaml', PROOF_ROOT / 'batches.yaml')
            for case in loaded.cases:
                self.assertFalse({s.name for s in spec_module.case_steps(case)} & unbuilt, case.id)
            for case in loaded.pending.values():
                used = {s.name for s in spec_module.case_steps(case)} & unbuilt
                names |= used
                self.assertTrue(all(name in case.pending for name in used), case.id)
        self.assertEqual(names, unbuilt)

    def rollout_db(self, tmp, latest):
        import sqlite3

        path = str(Path(tmp) / 'hub.db')
        with sqlite3.connect(path) as connection:
            connection.execute('CREATE TABLE hub_fleet_rollout (id INTEGER PRIMARY KEY, latest TEXT, '
                               'last_rolled_out_hub_sha TEXT, last_rolled_out_agent_sha TEXT)')
            connection.execute("INSERT INTO hub_fleet_rollout VALUES (1, ?, 'g0', 'a0')", (json.dumps(latest),))
        return path

    def read_rollout(self, path):
        import sqlite3

        with sqlite3.connect(path) as connection:
            latest, gateway_sha, agent_sha = connection.execute(
                'SELECT latest, last_rolled_out_hub_sha, last_rolled_out_agent_sha FROM hub_fleet_rollout').fetchone()
        return json.loads(latest), gateway_sha, agent_sha

    def test_the_unhealthy_release_reaches_the_switch(self):
        import re

        import step_ops.slice5 as slice5

        names = (PROOF_ROOT.parents[1] / 'crates/hub-core/src/db/hub_names.rs').read_text()
        marker = re.search(r'pub const MIGRATION: &str = "([^"]+)";', names)[1]
        self.assertIn(marker, slice5.UNHEALTHY)
        done = subprocess.run(['sh', '-c', slice5.UNHEALTHY, 'orbit-hub'], capture_output=True)
        self.assertEqual(done.returncode, 1)

    def test_retry_due_moves_only_the_wait_of_a_deferred_retry(self):
        from datetime import datetime, timezone

        import step_ops.slice5 as slice5

        deferred = {
            'status': 'deferred', 'gateway_sha': 'g1', 'agent_sha': 'a1', 'nodes': ['app-dev'],
            'operation_id': 'op-1', 'error_code': 'tool.agent_update_busy', 'retries': {'app-dev': 2},
            'attempts': [{'operation_id': 'op-0'}, {'operation_id': 'op-1'}],
            'next_retry_at': '2999-01-01T00:00:00Z',
        }
        with tempfile.TemporaryDirectory() as tmp:
            path = self.rollout_db(tmp, deferred)
            before = datetime.now(timezone.utc)
            done = subprocess.run([sys.executable, '-I', '-c', slice5.RETRY_DUE, path], capture_output=True, text=True)
            self.assertEqual(done.returncode, 0, done.stderr)
            latest, gateway_sha, agent_sha = self.read_rollout(path)
            due = datetime.fromisoformat(latest.pop('next_retry_at'))
            self.assertLessEqual(abs((due - before).total_seconds()), 5)
            self.assertEqual(latest, {k: v for k, v in deferred.items() if k != 'next_retry_at'})
            self.assertEqual((gateway_sha, agent_sha), ('g0', 'a0'))

    def test_retry_due_refuses_anything_but_a_stored_deferred_retry(self):
        import step_ops.slice5 as slice5

        for latest in ({'status': 'failed', 'error_code': 'tool.agent_update_busy', 'next_retry_at': None},
                       {'status': 'busy'},
                       {'status': 'deferred'}):
            with self.subTest(latest=latest), tempfile.TemporaryDirectory() as tmp:
                path = self.rollout_db(tmp, latest)
                done = subprocess.run([sys.executable, '-I', '-c', slice5.RETRY_DUE, path], capture_output=True, text=True)
                self.assertNotEqual(done.returncode, 0)
                self.assertIn('no deferred busy-swap retry is stored', done.stderr)
                self.assertEqual(self.read_rollout(path)[0], latest)

    def test_gateway_restart_makes_the_retry_due_while_the_gateway_is_stopped(self):
        import step_ops.slice5 as slice5

        with tempfile.TemporaryDirectory() as evidence:
            fleet = FakeFleet()
            with self.assertRaises(steps.Infra):
                slice5.gateway_restart(runner.Run(fleet, None, evidence, target='gateway'), {})
            fleet.slice5_clone = True
            run = runner.Run(fleet, None, evidence, target='gateway')
            self.assertEqual(slice5.gateway_restart(run, {'retry_due': True}), [])
            node, command, _ = fleet.sh_calls[0]
            self.assertEqual(node, 'gateway')
            stop, due, start = command.split(' && ')
            self.assertEqual((stop, start), ('systemctl stop orbit-hub.service', 'systemctl start orbit-hub.service'))
            self.assertIn('hub_fleet_rollout', due)
            self.assertTrue(due.endswith('/var/lib/orbit/hub.db'))

            fleet.sh_calls.clear()
            self.assertEqual(slice5.gateway_restart(run, {}), [])
            self.assertNotIn('hub_fleet_rollout', fleet.sh_calls[0][1])

            fleet.sh_calls.clear()
            fleet.sh_responses = [subprocess.CompletedProcess([], 1, '', 'no deferred busy-swap retry is stored')]
            failed = slice5.gateway_restart(run, {'retry_due': True})
            self.assertIn('no deferred busy-swap retry is stored', failed[0])
            self.assertEqual(fleet.sh_calls[-1][1], 'systemctl start orbit-hub.service')

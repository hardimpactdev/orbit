"""Unit tests for the Orbit Omega Swamp proof runner and all Slice 4 cases files."""
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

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
        self._token = 'super-secret-gateway-token'
        self.responses = list(responses or [])
        self.sh_responses = list(sh_responses or [])
        self.api_calls = []
        self.sh_calls = []
        self.ops = []
        self.enrolled = []

    def scrub(self, text):
        return text.replace(self._token, '[REDACTED]') if isinstance(text, str) else text

    def api(self, request, timeout=60):
        self.api_calls.append(request)
        if not self.responses:
            return {'status': 200, 'headers': {}, 'request_id': None, 'body': {'data': {}}, 'text': None, 'secs': 0.01, 'operation': None, 'operation_error': None}
        ans = self.responses.pop(0)
        return ans(request) if callable(ans) else ans

    def sh(self, node, command, timeout=60, stdin_text=None):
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


class CasesValidationTest(unittest.TestCase):
    def test_all_cases_files_load_and_plan(self):
        cases_files = sorted(PROOF_ROOT.glob('*/*.cases.yaml'))
        self.assertGreaterEqual(len(cases_files), 10, 'expected all Slice 4 cases files')
        commands = set()
        for path in cases_files:
            loaded = spec_module.load(path, PROOF_ROOT / 'batches.yaml')
            self.assertTrue(loaded.cases or loaded.pending, f'{path} has no cases or pending entries')
            planned = spec_module.plan(loaded)
            if loaded.cases:
                self.assertTrue(planned, f'{path} planned no batches')
            defs, _ = selection.definitions(path.read_text(), (PROOF_ROOT / 'batches.yaml').read_text())
            self.assertEqual(len(defs), len(loaded.cases))
            commands.add(loaded.command)
        for expected in (
            'mcp:tools', 'conn:environment:session', 'env:update', 'env:sync', 'github:token',
            'node:access:add', 'node:access:remove', 'instance:setup', 'project:source', 'project:detect',
            'firewall-rule:create', 'firewall-rule:destroy', 'firewall-rule:list',
            'schedule:create', 'schedule:list', 'schedule:show', 'schedule:enable',
            'schedule:disable', 'schedule:run', 'schedule:destroy', 'schedule:logs',
            'project:schedule:list', 'project:schedule:show', 'project:schedule:create',
            'project:schedule:update', 'project:schedule:destroy',
            'project:dev-deploy-step:list', 'project:dev-deploy-step:create',
            'project:dev-deploy-step:update', 'project:dev-deploy-step:destroy',
            'tool:list', 'tool:show', 'tool:install', 'tool:update', 'tool:remove',
            'tool:converge', 'tool:adopt', 'tool:scan', 'tool:manager:list',
            'tool:apt-repository-list', 'tool:apt-repository-show',
            'tool:apt-repository-add', 'tool:apt-repository-remove',
            'node:converge', 'node:update', 'node:role:relocate',
            'websocket:app:rotate',
            'gateway:status', 'gateway:release:deploy',
            'operation:list', 'operation:show',
            'node:add', 'node:list', 'node:show', 'node:remove',
            'node:role:add', 'node:role:list', 'node:role:remove', 'node:agent-rekey', 'node:base-inventory', 'node:metrics',
            'database:server:create', 'database:server:destroy', 'database:server:update',
            'database:create', 'database:destroy', 'database:user:create', 'database:query', 'database:write', 'database:import',
            'websocket:app:create', 'websocket:app:destroy', 'websocket:sync',
            'route:create', 'route:destroy', 'route:update',
            'process:create', 'process:destroy', 'process:start', 'process:stop', 'process:restart', 'process:update',
            'instance:create', 'instance:destroy', 'instance:clone', 'instance:deploy', 'instance:migrate',
            'instance:node-service:attach', 'instance:node-service:detach', 'instance:sleep', 'instance:wake',
            'instance:analytics:disable', 'instance:complete', 'instance:fleet', 'instance:mail:update',
            'instance:register', 'instance:unregister',
        ):
            self.assertIn(expected, commands)

    def test_pending_cases_load_and_skip_without_failing(self):
        loaded = spec_module.load(PROOF_ROOT / 'node' / 'metrics.cases.yaml', PROOF_ROOT / 'batches.yaml')
        self.assertEqual(loaded.cases, [])
        self.assertGreaterEqual(len(loaded.pending), 1)
        fake = FakeFleet()
        with tempfile.TemporaryDirectory() as tmp:
            verdict, _ = runner.run_job(
                'node:metrics',
                PROOF_ROOT / 'node' / 'metrics.cases.yaml',
                PROOF_ROOT / 'batches.yaml',
                read_only=True,
                evidence=tmp,
                fleet=fake,
            )
            self.assertTrue(verdict['ok'])
            self.assertEqual(verdict['summary']['total'], 0)
            self.assertEqual(verdict['summary']['pending'], len(loaded.pending))
            self.assertEqual(fake.api_calls, [])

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
                'gateway:status',
                PROOF_ROOT / 'gateway' / 'status.cases.yaml',
                PROOF_ROOT / 'batches.yaml',
                case_filter=['health-unauthenticated'],
                read_only=True,
                evidence=tmp,
                fleet=fake,
            )
            self.assertTrue(verdict['ok'], verdict)
            self.assertTrue(verdict['read_only'])
            self.assertEqual(verdict['summary']['passed'], 1)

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

    def test_redaction_strips_secrets_and_gateway_token(self):
        fake = FakeFleet()
        cleaned = steps.redacted({
            'token': 'abc',
            'access_token': 'xyz',
            'headers': {'Authorization': 'Bearer super-secret-gateway-token'},
            'note': 'leaked super-secret-gateway-token here',
        }, fake)
        self.assertEqual(cleaned['token'], '[REDACTED]')
        self.assertEqual(cleaned['access_token'], '[REDACTED]')
        self.assertEqual(cleaned['headers']['Authorization'], '[REDACTED]')
        self.assertNotIn('super-secret-gateway-token', cleaned['note'])


class RunnerExecutionTest(unittest.TestCase):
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
        fleet = fleet_module.Fleet(nodes, gateway_url='http://10.232.2.11:8080', token='tok')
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

    def test_wait_nodes_online_polls_until_all_enrolled_nodes_report_online(self):
        nodes = {
            'gateway': {'instance': 'gateway', 'name': 'gateway', 'ip': '10.232.2.11'},
            'app-dev': {'instance': 'app-dev', 'name': 'app-dev', 'ip': '10.232.2.12'},
            'app-prod': {'instance': 'app-prod', 'name': 'app-prod', 'ip': '10.232.2.13'},
        }
        fleet = fleet_module.Fleet(nodes, gateway_url='http://10.232.2.11:8080', token='tok')
        responses = [
            {'status': 200, 'body': {'data': {'nodes': {'total': 2, 'online': 1}}}},
            {'status': 200, 'body': {'data': {'nodes': {'total': 2, 'online': 2}}}},
        ]
        calls = []
        fleet.api = lambda req, timeout=60: (calls.append(req), responses.pop(0))[1]
        old_sleep = fleet_module.time.sleep
        fleet_module.time.sleep = lambda _: None
        try:
            data = fleet.wait_nodes_online(seconds=5)
        finally:
            fleet_module.time.sleep = old_sleep
        self.assertEqual(len(calls), 2)
        self.assertEqual(data['nodes'], {'total': 2, 'online': 2})


if __name__ == '__main__':
    unittest.main()

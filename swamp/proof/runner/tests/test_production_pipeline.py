"""Unit tests for Slice 6 production pipeline proof steps and case files."""
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

RUNNER_DIR = Path(__file__).resolve().parents[1]
PROOF_ROOT = RUNNER_DIR.parent
sys.path.insert(0, str(RUNNER_DIR))
sys.path.insert(0, str(Path(__file__).resolve().parent))

import fleet as fleet_module
import runner
import spec as spec_module
import steps
from step_ops import production
from test_runner import FakeFleet


class ProductionCasesSpecTest(unittest.TestCase):
    def test_production_cases_load_and_plan(self):
        for name, cmd, min_cases in [
            ('clone.cases.yaml', 'instance:clone', 5),
            ('deploy.cases.yaml', 'instance:deploy', 6),
            ('rollback.cases.yaml', 'instance:rollback', 2),
            ('release-list.cases.yaml', 'instance:release:list', 1),
            ('deploy-step.cases.yaml', 'instance:deploy-step:list', 1),
            ('deployment.cases.yaml', 'instance:deployment:list', 2),
            ('deployment-source.cases.yaml', 'instance:deployment-source:head', 1),
            ('auto-deploy.cases.yaml', 'instance:auto-deploy:enable', 2),
        ]:
            path = PROOF_ROOT / 'instance' / name
            loaded = spec_module.load(path, PROOF_ROOT / 'batches.yaml')
            self.assertEqual(loaded.command, cmd)
            self.assertGreaterEqual(len(loaded.cases), min_cases)
            planned = spec_module.plan(loaded)
            self.assertTrue(planned)


class ProductionStepsTest(unittest.TestCase):
    def test_prod_release_facts_verifies_live_old_and_clean_unused(self):
        c0 = 'a' * 40
        c1 = 'b' * 40
        c2 = 'c' * 40
        payload = {
            'inventory': {'live': c1, 'old': c0},
            'operation': {'retired': True, 'cleaned': False},
            'live_link': f'instance-7-{c1[:12]}',
            'upstream': 'reverse_proxy http://10.253.0.44:8080\n',
            'containers': {
                'prepare-instance-7': {'status': 'Stopped', 'autostart': 'false', 'snapshots': []},
                f'instance-7-{c1[:12]}': {'status': 'Running', 'autostart': 'true', 'ipv4': '10.253.0.44', 'snapshots': []},
                f'instance-7-{c0[:12]}': {'status': 'Stopped', 'autostart': 'false', 'ipv4': '10.253.0.43', 'snapshots': []},
            },
            'shared_volume': True,
            'unit_states': {'prod-worker': [{'unit': 'orbit-process-1-prod-worker.service', 'active': 'active'}]},
        }
        fake = FakeFleet(sh_responses=[subprocess.CompletedProcess([], 0, json.dumps(payload), '')])
        loaded = spec_module.load(PROOF_ROOT / 'instance' / 'deploy.cases.yaml', PROOF_ROOT / 'batches.yaml')
        with tempfile.TemporaryDirectory() as tmp:
            run = runner.Run(fake, loaded, Path(tmp) / 'ev')
            failures = production.prod_release_facts(run, {
                'on': 'app-prod',
                'instance_id': '7',
                'live': c1,
                'old': c0,
                'absent_commits': [c2],
                'operation_retired': True,
                'prep_stopped': True,
                'no_seals': True,
                'active_units': ['prod-worker'],
            })
            self.assertEqual(failures, [])

    def test_prod_release_facts_flags_leaked_candidate_and_seal(self):
        c0 = 'a' * 40
        c1 = 'b' * 40
        payload = {
            'inventory': {'live': c0, 'old': None},
            'operation': {'cleaned': False},
            'live_link': f'instance-7-{c0[:12]}',
            'upstream': 'reverse_proxy http://10.253.0.43:8080\n',
            'containers': {
                'prepare-instance-7': {'status': 'Running', 'autostart': 'false', 'snapshots': ['built-op1']},
                f'instance-7-{c0[:12]}': {'status': 'Running', 'autostart': 'true', 'ipv4': '10.253.0.43', 'snapshots': []},
                f'instance-7-{c1[:12]}': {'status': 'Running', 'autostart': 'false', 'ipv4': '10.253.0.44', 'snapshots': []},
            },
            'shared_volume': True,
            'unit_states': {},
        }
        fake = FakeFleet(sh_responses=[subprocess.CompletedProcess([], 0, json.dumps(payload), '')])
        loaded = spec_module.load(PROOF_ROOT / 'instance' / 'deploy.cases.yaml', PROOF_ROOT / 'batches.yaml')
        with tempfile.TemporaryDirectory() as tmp:
            run = runner.Run(fake, loaded, Path(tmp) / 'ev')
            failures = production.prod_release_facts(run, {
                'on': 'app-prod',
                'instance_id': '7',
                'live': c0,
                'absent_commits': [c1],
                'operation_cleaned': True,
                'prep_stopped': True,
                'no_seals': True,
            })
            joined = '\n'.join(failures)
            self.assertIn(f'instance-7-{c1[:12]}', joined)
            self.assertIn('built-op1', joined)
            self.assertIn('prepare-instance-7', joined)
            self.assertIn('cleaned', joined)

    def test_route_loop_stop_checks_zero_failures_and_observed_bodies(self):
        summary = {
            'domain': 'prod-test.orbit',
            'path': '/up',
            'total': 42,
            'ok': 42,
            'failures': 0,
            'statuses': {'200': 42},
            'bodies': {'release=aaa env=production': 20, 'release=bbb env=production': 22},
            'first_failures': [],
            'secs': 2.5,
        }
        fake = FakeFleet(sh_responses=[
            subprocess.CompletedProcess([], 0, '', ''),
            subprocess.CompletedProcess([], 0, json.dumps(summary), ''),
        ])
        loaded = spec_module.load(PROOF_ROOT / 'instance' / 'deploy.cases.yaml', PROOF_ROOT / 'batches.yaml')
        with tempfile.TemporaryDirectory() as tmp:
            run = runner.Run(fake, loaded, Path(tmp) / 'ev')
            run.names['__route_loop__cutover'] = {'node': 'app-prod', 'tag': 'cutover-1', 'stop': '/tmp/s', 'summary': '/tmp/sum', 'pid': '/tmp/p'}
            failures = production.route_loop_stop(run, {
                'loop': 'cutover',
                'min_requests': 10,
                'max_failures': 0,
                'expect_bodies': ['release=aaa', 'release=bbb'],
            })
            self.assertEqual(failures, [])

    def test_route_loop_stop_fails_on_any_failed_request(self):
        summary = {
            'domain': 'prod-test.orbit',
            'path': '/up',
            'total': 20,
            'ok': 19,
            'failures': 1,
            'statuses': {'200': 19, '502': 1},
            'bodies': {'release=aaa': 19},
            'first_failures': [{'ts': 1.2, 'status': 502, 'body': ''}],
            'secs': 1.5,
        }
        fake = FakeFleet(sh_responses=[
            subprocess.CompletedProcess([], 0, '', ''),
            subprocess.CompletedProcess([], 0, json.dumps(summary), ''),
        ])
        loaded = spec_module.load(PROOF_ROOT / 'instance' / 'deploy.cases.yaml', PROOF_ROOT / 'batches.yaml')
        with tempfile.TemporaryDirectory() as tmp:
            run = runner.Run(fake, loaded, Path(tmp) / 'ev')
            run.names['__route_loop__cutover'] = {'node': 'app-prod', 'tag': 'cutover-1', 'stop': '/tmp/s', 'summary': '/tmp/sum', 'pid': '/tmp/p'}
            failures = production.route_loop_stop(run, {
                'loop': 'cutover',
                'min_requests': 10,
                'max_failures': 0,
                'expect_bodies': ['release=aaa', 'release=bbb'],
            })
            self.assertEqual(len(failures), 2)
            self.assertIn('1/20 requests failed', failures[0])
            self.assertIn('never observed', failures[1])

    def test_api_save_supports_operation_fields(self):
        fake = FakeFleet(responses=[
            {
                'status': 202,
                'headers': {},
                'request_id': 'req-1',
                'body': {'data': {'id': 'op-99', 'kind': 'instance.deploy'}},
                'text': None,
                'secs': 0.05,
                'operation': {'id': 'op-99', 'status': 'succeeded', 'result': {'live': 'a' * 40}},
                'operation_error': None,
            },
        ])
        loaded = spec_module.load(PROOF_ROOT / 'instance' / 'deploy.cases.yaml', PROOF_ROOT / 'batches.yaml')
        with tempfile.TemporaryDirectory() as tmp:
            run = runner.Run(fake, loaded, Path(tmp) / 'ev')
            failures = steps.api(run, {
                'method': 'POST',
                'path': 'instances/1/deploy',
                'body': {},
                'save': {'operation.result.live': 'live_sha'},
                'expect': {'status': 202, 'operation': [{'path': 'status', 'equals': 'succeeded'}]},
            })
            self.assertEqual(failures, [])
            self.assertEqual(run.names['live_sha'], 'a' * 40)


class CapacityFaultTest(unittest.TestCase):
    def test_held_memory_makes_a_deploy_need_more_than_is_left(self):
        from step_ops import production
        gib = 1024 ** 3
        for available in (4 * gib, 25 * gib, 60 * gib):
            live, node = production.capacity_fault_bytes(available)
            self.assertGreater(2 * live + gib, available - live - node)
            self.assertLessEqual(live, production.CAPACITY_FAULT_LIVE_MAX)
            self.assertGreater(available - live - node, 0)

if __name__ == '__main__':
    unittest.main()


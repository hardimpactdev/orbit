"""The production release fixture: a production Instance on app-prod made through the public CLI only (clone, deploy steps, deploy),
whose Route must answer 200 from app-prod and app-dev; and its read-back step."""
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import fleet
import runner
import spec
import steps
from fakes import NODE_IDS, FakeFleet, completed

PROOF = Path(__file__).resolve().parents[2]
BATCHES = PROOF / 'batches.yaml'


class ProductionFleet(FakeFleet):
    """The CLI answers a production clone and deploy as the nested Gateway does; curl answers `pages` per Node."""

    def __init__(self):
        super().__init__()
        self.instances = [{'id': 2, 'project_id': 2, 'name': 'default', 'node_id': NODE_IDS['app-dev'], 'status': 'active'}]
        self.deployments = []           # the deployment history of Instance 4, newest first
        self.timeout = None             # a command whose CLI times out
        self.deploy = {'status': 'succeeded', 'result': {'release': 'f32d7019cbd0', 'commit': 'f' * 40}}
        self.clone_status = 'succeeded'
        self.pages = {'app-prod': completed(out='200'), 'app-dev': completed(out='200')}

    def cli_timeout(self, args):
        return fleet.COPY_OPERATION_SECONDS if fleet.release_operation(args) else fleet.CLI_SECONDS

    def cli(self, args, timeout=240, form='json', node=None):
        self.cli_calls.append(args)
        if args[0] == self.timeout:
            raise subprocess.TimeoutExpired(['orbit', *args], timeout)
        document, code = {}, 0
        if args[0] == 'instance:list':
            document = {'instances': self.instances}
        elif args[0] == 'instance:clone':
            document = {'id': 432, 'status': self.clone_status, 'result': {'instance_id': 4}}
            if self.clone_status == 'succeeded':
                self.instances = [*self.instances, {'id': 4, 'project_id': 2, 'name': args[3], 'node_id': int(args[2]), 'status': 'active'}]
        elif args[0] == 'instance:deployment:list':
            document = {'deployments': self.deployments}
        elif args[0] == 'instance:deploy-step:create':
            document = {'name': args[2], 'phase': 'before_activation'}
        elif args[0] == 'instance:deploy':
            document = {'id': 435, **self.deploy}
            code = 0 if self.deploy['status'] == 'succeeded' else 1
            if code == 0:
                self.deployments.insert(0, {'status': 'succeeded', 'release': self.deploy['result']['release'],
                                            'selected_release': self.deploy['result']['release'], 'commit': self.deploy['result']['commit']})
        elif args[0] == 'instance:show':
            document = {'id': 4, 'status': 'active', 'domain': 'preview.nested-prod', 'production_home': '/home/orbit-app-2'}
        else:
            raise AssertionError('the fake fleet does not know: ' + ' '.join(args))
        return {'rc': code, 'json': document, 'stdout': json.dumps(document), 'stderr': '', 'secs': 0.1, 'args': ['orbit', *args, '--json']}

    def sh(self, node, command, timeout=60, stdin_text=None):
        self.commands.append((node, command))
        if command.startswith('curl '):
            return self.pages[node]
        return completed()


class ProductionReleaseTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.fleet = ProductionFleet()
        self.run = runner.Run(self.fleet, spec.Spec('instance:deploy', 'instance/deploy', 'app-prod', ['gateway'], ['operations'], []), directory.name)

    def test_clones_the_default_records_composer_deploys_and_reads_the_route_from_both_nodes(self):
        self.assertEqual(steps.production_release(self.run, {'as': 'prod'}), [])
        self.assertEqual([call[0] for call in self.fleet.cli_calls],
                         ['instance:list', 'instance:clone', 'instance:deploy-step:create', 'instance:deploy', 'instance:show'])
        self.assertEqual(self.fleet.cli_calls[1], ['instance:clone', '2', str(NODE_IDS['app-prod']), 'production', '--preview-name=preview'])
        step = self.fleet.cli_calls[2]
        self.assertEqual(step[:3], ['instance:deploy-step:create', '4', 'composer'])
        self.assertIn('--command=composer install --no-dev --no-interaction --prefer-dist --no-progress --optimize-autoloader', step)
        self.assertIn('--timeout=600', step)
        self.assertEqual(self.fleet.cli_calls[3], ['instance:deploy', '4'])
        curls = [(node, command) for node, command in self.fleet.commands if command.startswith('curl ')]
        self.assertEqual([node for node, _ in curls], ['app-prod', 'app-dev'])
        self.assertTrue(all("--noproxy '*'" in command and command.endswith('https://preview.nested-prod/up') for _, command in curls))
        self.assertEqual({key: self.run.names[f'prod.{key}'] for key in ('instance', 'domain', 'release', 'commit', 'home')},
                         {'instance': 4, 'domain': 'preview.nested-prod', 'release': 'f32d7019cbd0', 'commit': 'f' * 40, 'home': '/home/orbit-app-2'})
        evidence = json.loads((self.run.evidence / 'production-release-prod.json').read_text())
        self.assertEqual((evidence['clone_operation'], evidence['deploy_operation'], evidence['steps']), (432, 435, ['composer']))

    def test_a_named_candidate_and_its_own_steps_keep_their_name_preview_and_phase(self):
        steps.production_release(self.run, {'as': 'p', 'candidate': 7, 'name': 'primary', 'preview': 'shop', 'health': '/',
                                            'steps': [{'name': 'warm', 'command': 'php artisan optimize', 'phase': 'after_activation'}]})
        self.assertEqual(self.fleet.cli_calls[1], ['instance:clone', '7', str(NODE_IDS['app-prod']), 'primary', '--preview-name=shop'])
        self.assertEqual(self.fleet.cli_calls[2], ['instance:deploy-step:create', '4', 'warm', '--command=php artisan optimize', '--timeout=300',
                                                   '--phase=after_activation'])
        self.assertTrue(self.fleet.commands[-1][1].endswith('https://preview.nested-prod/'))

    def test_a_failed_deploy_fails_the_case_with_its_step_and_code(self):
        self.fleet.deploy = {'status': 'failed', 'error_code': 'deployment.not_ready', 'failed_step': 'Check the Instance candidate', 'result': {}}
        with self.assertRaisesRegex(steps.Failed, r'instance:deploy: exit 1, status failed, code deployment.not_ready \(Check the Instance candidate\)'):
            steps.production_release(self.run, {'as': 'prod'})
        self.assertEqual(self.run.failed_calls[0]['code'], 'deployment.not_ready')

    def test_an_operation_that_did_not_succeed_fails_even_with_exit_0(self):
        self.fleet.clone_status = 'cancelled'
        with self.assertRaisesRegex(steps.Failed, r'instance:clone: exit 0, status cancelled'):
            steps.production_release(self.run, {'as': 'prod'})

    def test_a_route_that_does_not_answer_200_from_a_node_is_a_failure(self):
        self.fleet.pages['app-dev'] = completed(out='500')
        self.fleet.pages['app-prod'] = completed(6, err='curl: (6) Could not resolve host')
        failures = steps.production_release(self.run, {'as': 'prod'})
        self.assertEqual(len(failures), 2)
        self.assertIn('from app-prod answered curl exit 6', failures[0])
        self.assertIn('from app-dev answered 500, not 200', failures[1])

    def test_the_fleet_needs_exactly_one_active_default_on_app_dev(self):
        for instances in ([], [{'id': 2, 'name': 'default', 'node_id': NODE_IDS['app-dev'], 'status': 'active'},
                               {'id': 3, 'name': 'default', 'node_id': NODE_IDS['app-dev'], 'status': 'active'}],
                          [{'id': 2, 'name': 'default', 'node_id': NODE_IDS['app-prod'], 'status': 'active'}]):
            self.fleet.instances = instances
            with self.assertRaises(steps.Infra):
                steps.production_release(self.run, {'as': 'prod'})

    def test_a_second_use_in_the_batch_binds_the_serving_instance_and_changes_nothing(self):
        self.assertEqual(steps.production_release(self.run, {'as': 'first'}), [])
        self.fleet.cli_calls.clear()
        self.assertEqual(steps.production_release(self.run, {'as': 'again'}), [])
        self.assertEqual([call[0] for call in self.fleet.cli_calls], ['instance:list', 'instance:deployment:list', 'instance:show'])
        self.assertEqual({key: self.run.names[f'again.{key}'] for key in ('instance', 'release', 'commit', 'domain')},
                         {key: self.run.names[f'first.{key}'] for key in ('instance', 'release', 'commit', 'domain')})
        evidence = json.loads((self.run.evidence / 'production-release-again.json').read_text())
        self.assertTrue(evidence['bound'])
        self.assertNotIn('deploy_operation', evidence)

    def test_a_bound_instance_must_serve_and_another_name_is_a_placement_conflict(self):
        prod = {'id': 4, 'project_id': 2, 'name': 'production', 'node_id': NODE_IDS['app-prod'], 'status': 'active'}
        self.fleet.instances = [*self.fleet.instances, prod]
        with self.assertRaisesRegex(steps.Failed, 'exists but serves no release'):
            steps.production_release(self.run, {'as': 'prod'})
        with self.assertRaisesRegex(steps.Failed, "already holds this Project's production Instance 'production', not 'primary'"):
            steps.production_release(self.run, {'as': 'prod', 'name': 'primary'})
        self.fleet.instances[-1] = {**prod, 'status': 'removing'}
        with self.assertRaisesRegex(steps.Failed, 'is removing, not active'):
            steps.production_release(self.run, {'as': 'prod'})
        self.assertFalse(any(call[0] in ('instance:clone', 'instance:deploy') for call in self.fleet.cli_calls))

    def test_clone_and_deploy_get_the_long_cli_limit_and_a_timeout_stops_the_batch(self):
        self.assertEqual(self.fleet.cli_timeout(['instance:clone', '2']), 600)
        self.assertEqual(self.fleet.cli_timeout(['instance:deploy', '4']), 600)
        self.assertEqual(self.fleet.cli_timeout(['instance:show', '4']), 240)
        for command in ('instance:clone', 'instance:deploy'):
            fleet_ = ProductionFleet()
            fleet_.timeout = command
            loaded = spec.load(PROOF / 'instance' / 'deploy.cases.yaml', BATCHES)
            with tempfile.TemporaryDirectory() as directory:
                result = runner.execute(loaded.case('production-release-serves'), fleet_, loaded, directory)[0]
            self.assertTrue(result.get('stop_batch'), result)
            self.assertEqual((result['verdict'], result['cause']), ('failed', 'infrastructure'))
            self.assertIn(f'{command} CLI timed out after 600 seconds', str(result['failed']))

    def test_production_route_reads_the_bound_release_again(self):
        with self.assertRaises(steps.Infra):
            steps.production_route(self.run, {'release': 'prod'})
        steps.production_release(self.run, {'as': 'prod'})
        self.assertEqual(steps.production_route(self.run, {'release': 'prod'}), [])
        self.fleet.pages['app-prod'] = completed(out='502')
        self.assertEqual(steps.production_route(self.run, {'release': 'prod'}),
                         ['production_route prod: preview.nested-prod/up from app-prod answered 502, not 200'])


class ProductionReleaseSpecTest(unittest.TestCase):
    def test_the_deploy_cases_load_bind_the_names_and_run_alone(self):
        loaded = spec.load(PROOF / 'instance' / 'deploy.cases.yaml', BATCHES)
        case = loaded.case('production-release-serves')
        self.assertEqual([step.name for step in case.stages[0].act], ['production_release', 'cli'])
        self.assertEqual([step.name for step in case.stages[0].expect], ['production_route'])
        self.assertEqual(spec.lock_of(case, 'app-prod'), 'all')
        self.assertIn('prod.instance', spec.bound_names(spec.case_steps(case), set()))

    def test_production_route_is_a_read_and_production_release_sets_up_or_acts(self):
        self.assertIn('production_route', spec.READ_STEPS)
        self.assertIn('production_release', spec.GLOBAL_STEPS)
        with self.assertRaisesRegex(spec.SpecError, 'not allowed in expect'):
            spec.parse_step({'production_release': {'as': 'prod'}}, 'expect', 'x')
        with self.assertRaisesRegex(spec.SpecError, 'not allowed in setup'):
            spec.parse_step({'production_route': {'release': 'prod'}}, 'setup', 'x')


if __name__ == '__main__':
    unittest.main()

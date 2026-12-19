"""Offline tests of the post-reset running-binary and role-placement attestation, the fixture digest and the
role-preserving matched control of a negative proof."""
import copy
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

RUNNER_DIR = Path(__file__).resolve().parents[1]
PROOF_ROOT = RUNNER_DIR.parent
sys.path.insert(0, str(RUNNER_DIR))

import fleet as fleet_module  # noqa: E402
import runner  # noqa: E402
import spec as spec_module  # noqa: E402

GATEWAY_SHA = 'a' * 64
AGENT_SHA = 'b' * 64
STALE_SHA = 'c' * 64
STATUS_FILE = PROOF_ROOT / 'gateway' / 'status.cases.yaml'
CASE = 'health-unauthenticated'


class GuestFleet(fleet_module.Fleet):
    """The real Fleet's attestation over in-memory guests: staged files, unit MainPIDs, /proc/<pid>/exe and nodes."""

    def __init__(self):
        super().__init__({role: {'instance': role, 'name': role, 'ip': ip} for role, ip in
                          zip(fleet_module.ROLES, ('10.232.2.11', '10.232.2.12', '10.232.2.13'), strict=True)},
                         gateway_url='http://10.232.2.11:8080')
        # A matching `current` symlink: both staged builds are the expected ones.
        self.files = {('gateway', fleet_module.GATEWAY_STAGED): GATEWAY_SHA, ('gateway', fleet_module.AGENT_STAGED): AGENT_SHA}
        self.pids = {('gateway', fleet_module.GATEWAY_UNIT): 101, ('app-dev', fleet_module.AGENT_UNIT): 201,
                     ('app-prod', fleet_module.AGENT_UNIT): 301}
        self.exes = {('gateway', 101): GATEWAY_SHA, ('app-dev', 201): AGENT_SHA, ('app-prod', 301): AGENT_SHA}
        self.roles = {'gateway': [], 'app-dev': ['app-dev', 'database'], 'app-prod': ['app-prod']}
        self.requests = []

    def sh(self, node, command, timeout=60, stdin_text=None, read=False):
        words = command.split()
        if words[0] == 'sha256sum':
            path = words[1]
            if path.startswith('/proc/'):
                digest = self.exes.get((node, int(path.split('/')[2])))
            else:
                digest = self.files.get((node, path))
            if digest is None:
                return subprocess.CompletedProcess([], 1, '', f'sha256sum: {path}: No such file or directory')
            return subprocess.CompletedProcess([], 0, f'{digest}  {path}\n', '')
        if words[:4] == ['systemctl', 'show', '-p', 'MainPID']:
            return subprocess.CompletedProcess([], 0, f'{self.pids.get((node, words[-1]), 0)}\n', '')
        raise AssertionError(f'unexpected guest command on {node}: {command}')

    def api(self, request, timeout=60):
        self.requests.append((request.get('method', 'GET'), request['path']))
        if request['path'] == '/api/v1/nodes':
            nodes = [{'name': name, 'online': True, 'agent': {'state': 'agentless' if name == 'gateway' else 'running'},
                      'roles': [{'role': role, 'status': 'active'} for role in roles]}
                     for name, roles in self.roles.items()]
            return {'status': 200, 'headers': {}, 'body': {'data': nodes}}
        return {'status': 200, 'headers': {}, 'request_id': None, 'body': {'status': 'ok'}, 'text': None, 'secs': 0.01,
                'operation': None, 'operation_error': None}

    def operations(self, limit=200):
        return []

    def wait_gateway_ready(self, seconds=120):
        return {'database_ok': True, 'nats_connected': True}

    def fingerprint(self):
        return {}

    def case_requests(self):
        return [r for r in self.requests if r[1] != '/api/v1/nodes']


def negative_case():
    """The status case with a negative key: no definition in the catalog carries one yet."""
    loaded = spec_module.load(STATUS_FILE, runner.BATCHES)
    case = copy.deepcopy(loaded.case(CASE))
    case.negative = {'do': [], 'must_fail': ['api']}
    return case, loaded


class AttestationTest(unittest.TestCase):
    def test_matching_processes_record_binaries_participants_and_roles(self):
        placement = GuestFleet().attest_placement()
        self.assertTrue(placement['ok'], placement)
        self.assertEqual(placement['participating'], ['app-dev', 'app-prod'])
        self.assertEqual(placement['roles'], {'app-dev': ['app-dev', 'database'], 'app-prod': ['app-prod'], 'gateway': []})
        self.assertEqual(runner.running_digests(placement), {
            'gateway orbit-gateway.service': GATEWAY_SHA,
            'app-dev orbit-agent.service': AGENT_SHA,
            'app-prod orbit-agent.service': AGENT_SHA,
        })

    def test_stale_running_process_despite_matching_symlink_is_refused(self):
        fleet = GuestFleet()
        fleet.exes[('app-dev', 201)] = STALE_SHA  # `current` still points at the expected build.
        placement = fleet.attest_placement()
        self.assertFalse(placement['ok'])
        self.assertEqual(placement['failure'], 'a running process executes a stale binary')
        stale = [p for p in placement['processes'] if p['status'] == 'stale']
        self.assertEqual([(p['node'], p['running_sha256'], p['expected_sha256']) for p in stale], [('app-dev', STALE_SHA, AGENT_SHA)])

    def test_stale_hub_refuses_every_case_of_a_job_as_infrastructure(self):
        fleet = GuestFleet()
        fleet.exes[('gateway', 101)] = STALE_SHA
        with tempfile.TemporaryDirectory() as tmp:
            verdict, _ = runner.run_job('gateway:status', STATUS_FILE, runner.BATCHES, case_filter=[CASE],
                                        read_only=True, evidence=tmp, fleet=fleet)
            receipts = list(Path(tmp).rglob('receipt.json'))
            self.assertEqual(len(receipts), 1)
            receipt = json.loads(receipts[0].read_text())
        self.assertFalse(verdict['ok'])
        self.assertEqual([(c['verdict'], c['cause']) for c in verdict['cases']], [('unrun', 'infrastructure')])
        self.assertIn('stale binary', verdict['cases'][0]['failed'][0])
        self.assertFalse(verdict['batches'][0]['placement']['ok'])
        self.assertEqual(fleet.case_requests(), [], 'no case runs on a stale fleet')
        self.assertEqual(receipt['proof']['placement']['processes'][0]['running_sha256'], STALE_SHA)

    def test_missing_process_evidence_is_unobservable_infrastructure(self):
        for broken in ('main-pid-0', 'unreadable-exe', 'no-staged-build'):
            with self.subTest(broken=broken):
                fleet = GuestFleet()
                if broken == 'main-pid-0':
                    fleet.pids[('app-prod', fleet_module.AGENT_UNIT)] = 0
                elif broken == 'unreadable-exe':
                    del fleet.exes[('gateway', 101)]
                else:
                    del fleet.files[('gateway', fleet_module.AGENT_STAGED)]
                placement = fleet.attest_placement()
                self.assertFalse(placement['ok'])
                self.assertEqual(placement['failure'], 'running-binary or role-placement evidence unobservable')
                with tempfile.TemporaryDirectory() as tmp:
                    verdict, _ = runner.run_job('gateway:status', STATUS_FILE, runner.BATCHES, case_filter=[CASE],
                                                read_only=True, evidence=tmp, fleet=fleet)
                self.assertEqual([(c['verdict'], c['cause']) for c in verdict['cases']], [('unrun', 'infrastructure')])
                self.assertEqual(fleet.case_requests(), [])
        placement = runner.attest(object())  # A fleet that offers no evidence at all.
        self.assertFalse(placement['ok'])

    def test_a_passing_job_records_fixture_digest_binaries_roles_and_identity(self):
        fleet = GuestFleet()
        with tempfile.TemporaryDirectory() as tmp:
            verdict, _ = runner.run_job('gateway:status', STATUS_FILE, runner.BATCHES, case_filter=[CASE],
                                        read_only=True, evidence=tmp, fleet=fleet)
            receipt = json.loads(next(Path(tmp).rglob('receipt.json')).read_text())
        self.assertTrue(verdict['ok'], verdict)
        digest = runner.fixture_digests(STATUS_FILE, runner.BATCHES)[CASE]
        self.assertEqual(verdict['fixture_digests'], {CASE: digest})
        self.assertEqual(verdict['fixture_digest'], runner.selection_digest({CASE: digest}))
        self.assertEqual(receipt['proof']['fixture_digest'], digest)
        self.assertEqual(receipt['proof']['identity']['role'], 'positive')
        self.assertEqual(receipt['proof']['identity']['case'], CASE)
        self.assertEqual(receipt['proof']['placement']['roles']['app-prod'], ['app-prod'])


class FixtureDigestTest(unittest.TestCase):
    def test_digest_is_deterministic_and_follows_the_definition_and_runner_inputs(self):
        first = runner.fixture_digests(STATUS_FILE, runner.BATCHES)
        self.assertEqual(first, runner.fixture_digests(STATUS_FILE, runner.BATCHES))
        with tempfile.TemporaryDirectory() as tmp:
            moved = Path(tmp) / 'elsewhere.cases.yaml'
            moved.write_text(STATUS_FILE.read_text())
            self.assertEqual(runner.fixture_digests(moved, runner.BATCHES), first, 'the path is no input')
            moved.write_text(STATUS_FILE.read_text().replace('path: /health', 'path: /health?x=1', 1))
            changed = runner.fixture_digests(moved, runner.BATCHES)
        self.assertNotEqual(changed[CASE], first[CASE])
        inputs = runner.runner_inputs()
        self.assertIn('runner.py', inputs)
        self.assertFalse(any(name.startswith('tests/') for name in inputs))
        altered = runner.fixture_digests(STATUS_FILE, runner.BATCHES, {**inputs, 'steps.py': '0' * 64})
        self.assertNotEqual(altered[CASE], first[CASE])


class MatchedControlTest(unittest.TestCase):
    def setUp(self):
        self.case, self.spec = negative_case()
        self.digest = runner.fixture_digests(STATUS_FILE, runner.BATCHES)[CASE]
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)

    def control(self, fleet, **changes):
        proof = runner.proof_record(CASE, self.digest, fleet.attest_placement(), 'control', 'f' * 40)
        proof.update(changes)
        return {'id': CASE, 'verdict': 'passed', 'proof': proof}

    def assert_refused(self, result, fleet, reason):
        self.assertEqual((result['verdict'], result['cause']), ('unrun', 'infrastructure'), result)
        self.assertTrue(result.get('negative'))
        self.assertTrue(any(reason in line for line in result['failed']), result['failed'])
        self.assertEqual(fleet.case_requests(), [], 'the candidate never runs beside an unmatched control')

    def test_matched_control_runs_the_candidate(self):
        fleet = GuestFleet()
        result = runner.run_negative(self.case, fleet, self.spec, self.root, self.digest, 'f' * 40)
        self.assertNotEqual(result['verdict'], 'unrun', result)
        self.assertNotEqual(result.get('cause'), 'infrastructure', result)
        self.assertTrue(result.get('negative'))
        receipts = {json.loads(p.read_text())['proof']['identity']['role']: json.loads(p.read_text())
                    for p in self.root.rglob('receipt.json')}
        self.assertEqual(set(receipts), {'control', 'candidate'})
        self.assertEqual(receipts['control']['verdict'], 'passed')
        self.assertEqual(receipts['candidate']['proof']['control']['fixture_digest'], self.digest)
        self.assertEqual(receipts['candidate']['proof']['placement']['roles'], receipts['control']['proof']['placement']['roles'])
        self.assertEqual(len(fleet.case_requests()), 2, 'control and candidate each sent the case request')

    def test_recorded_matched_control_runs_the_candidate(self):
        fleet = GuestFleet()
        result = runner.run_negative(self.case, fleet, self.spec, self.root, self.digest, 'f' * 40, self.control(fleet))
        self.assertNotEqual(result['verdict'], 'unrun', result)
        self.assertEqual(len(fleet.case_requests()), 1)

    def test_wrong_fixture_digest_is_refused(self):
        fleet = GuestFleet()
        control = self.control(fleet, fixture_digest='0' * 64)
        result = runner.run_negative(self.case, fleet, self.spec, self.root, self.digest, 'f' * 40, control)
        self.assert_refused(result, fleet, 'fixture digest mismatch')

    def test_role_drift_is_refused(self):
        fleet = GuestFleet()
        control = self.control(fleet)
        fleet.roles['app-dev'] = ['app-dev']  # The database role moved away between control and candidate.
        result = runner.run_negative(self.case, fleet, self.spec, self.root, self.digest, 'f' * 40, control)
        self.assert_refused(result, fleet, 'role drift')

    def test_changed_participants_or_running_binaries_are_refused(self):
        fleet = GuestFleet()
        control = self.control(fleet)
        control['proof']['placement']['participating'] = ['app-dev']
        self.assertTrue(any('participating nodes differ' in m for m in runner.match_control(
            control, runner.proof_record(CASE, self.digest, fleet.attest_placement(), 'candidate'))))
        control = self.control(fleet)
        control['proof']['placement']['processes'][1]['running_sha256'] = STALE_SHA
        self.assertTrue(any('running binaries differ' in m for m in runner.match_control(
            control, runner.proof_record(CASE, self.digest, fleet.attest_placement(), 'candidate'))))

    def test_stale_candidate_fleet_is_refused_even_with_a_matched_control(self):
        fleet = GuestFleet()
        control = self.control(fleet)
        fleet.exes[('app-prod', 301)] = STALE_SHA
        result = runner.run_negative(self.case, fleet, self.spec, self.root, self.digest, 'f' * 40, control)
        self.assert_refused(result, fleet, 'stale binary')

    def test_missing_or_unobservable_control_evidence_is_refused(self):
        fleet = GuestFleet()
        for name, control in (
            ('no receipt', None),
            ('no proof', {'id': CASE, 'verdict': 'passed'}),
            ('failed control', {**self.control(fleet), 'verdict': 'failed'}),
            ('candidate identity', self.control(fleet, identity={'role': 'candidate', 'case': CASE})),
            ('other case', self.control(fleet, identity={'role': 'control', 'case': 'status-authenticated-shape'})),
        ):
            with self.subTest(name=name):
                problems = runner.match_control(control, runner.proof_record(CASE, self.digest, fleet.attest_placement(), 'candidate'))
                self.assertTrue(problems)
        unobservable = GuestFleet()
        unobservable.pids[('gateway', fleet_module.GATEWAY_UNIT)] = 0
        control = self.control(unobservable)
        self.assertFalse(control['proof']['placement']['ok'])
        result = runner.run_negative(self.case, fleet, self.spec, self.root, self.digest, 'f' * 40, control)
        self.assert_refused(result, fleet, 'MainPID 0')

    def test_inline_control_on_an_unobservable_fleet_never_runs(self):
        fleet = GuestFleet()
        fleet.pids[('app-dev', fleet_module.AGENT_UNIT)] = 0
        result = runner.run_negative(self.case, fleet, self.spec, self.root, self.digest, 'f' * 40)
        self.assert_refused(result, fleet, 'MainPID 0')


if __name__ == '__main__':
    unittest.main()

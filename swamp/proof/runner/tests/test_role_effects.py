"""Role proof must reject a missing effect or incomplete/changed Ansible recap."""
import json
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from contextlib import closing
from pathlib import Path
from unittest.mock import Mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import runner
import spec
import steps
from fakes import FakeFleet


class RoleEffectsTest(unittest.TestCase):
    def test_role_cases_read_the_named_assignment_and_refuse_missing_or_duplicate_roles(self):
        root = Path(__file__).resolve().parents[4]
        loaded = spec.load(root / 'swamp/proof/node/role-add.cases.yaml', runner.BATCHES)
        active = [{'id': 7, 'role': 'app-dev', 'status': 'active'}, {'id': 9, 'role': 'database', 'status': 'active'}]
        failed = [active[0], {**active[1], 'status': 'failed', 'failed_step': 'converge:Open the firewall'}]
        for case_id in ['required-only', 'application-repeat', 'failure-after-partial-change']:
            # application-repeat waits for the ID map window; it still loads.
            for index, stage in enumerate((loaded.waiting.get(case_id) or loaded.case(case_id)).stages):
                assignments = failed if case_id == 'failure-after-partial-change' and index == 0 else active
                for step in stage.act:
                    if step.name != 'cli' or step.args['run'][0] != 'node:role:list':
                        continue
                    wanted = step.args['expect']['json']
                    self.assertEqual(steps.check_json({'assignments': list(reversed(assignments))}, wanted), [])
                    self.assertTrue(steps.check_json({'assignments': []}, wanted))
                    self.assertTrue(steps.check_json({'assignments': assignments * 2}, wanted))

    def test_role_firewall_fault_only_changes_new_database_add_input_until_cleared(self):
        with closing(sqlite3.connect(':memory:')) as db, tempfile.TemporaryDirectory() as directory:
            db.execute('CREATE TABLE operations (id INTEGER PRIMARY KEY, node_id INTEGER, kind TEXT, input TEXT)')
            run = runner.Run(FakeFleet(), spec.Spec('node:role:add', 'node/role-add', 'app-dev', [], [], []), directory)
            node = run.fleet.nodes['app-dev']['node_id']

            def on_gateway(guest, argv):
                self.assertEqual((guest, argv[0]), ('gateway', 'sqlite3'))
                db.execute(argv[-1])
                return subprocess.CompletedProcess(argv, 0, '', '')

            def admitted(target, kind, role):
                row = db.execute("INSERT INTO operations (node_id, kind, input) VALUES (?, ?, '{}')", (target, kind)).lastrowid
                intent = {'native_role': {'role': role, 'firewall': {'desired': [['ufw', 'status']]}}}
                db.execute('UPDATE operations SET input = ? WHERE id = ?', (json.dumps(intent), row))
                stored, = db.execute('SELECT input FROM operations WHERE id = ?', (row,)).fetchone()
                return json.loads(stored)['native_role']['firewall']['desired']

            run.fleet.incus_exec = on_gateway
            original = [['ufw', 'status']]
            for remove in (lambda: steps.fault(run, {'clear': True}), lambda: steps.cleanup(run)):
                steps.fault(run, {'on': 'app-dev', 'phase': 'role-firewall'})
                self.assertEqual(admitted(node, 'node.role_add', 'database'), [*original, ['ufw', 'allow', '65536/tcp']])
                self.assertEqual(admitted(node + 1, 'node.role_add', 'database'), original)
                self.assertEqual(admitted(node, 'node.role_add', 'app-dev'), original)
                self.assertEqual(admitted(node, 'node.role_converge', 'database'), original)
                remove()
                self.assertEqual(admitted(node, 'node.role_add', 'database'), original)

    def test_zero_change_check_rejects_changed_failed_missing_and_empty_phase(self):
        args = {'phases': ['tools'], 'changed': 0}
        good = {'status': 'succeeded', 'hosts': [{'host': 'n7', 'changed': 0, 'failed': 0, 'unreachable': 0}]}
        self.assertEqual(steps.check_ansible_changes({'tools': good}, args), [])
        for bad in ({}, {'tools': {'status': 'skipped', 'hosts': []}}, {'tools': {'status': 'succeeded', 'hosts': []}}):
            self.assertTrue(steps.check_ansible_changes(bad, args))
        for key in ['changed', 'failed', 'unreachable']:
            host = {**good['hosts'][0], key: 1}
            self.assertTrue(steps.check_ansible_changes({'tools': {**good, 'hosts': [host]}}, args))

    def test_a_missing_service_or_package_fails_even_when_the_operation_succeeded(self):
        with tempfile.TemporaryDirectory() as directory:
            run = runner.Run(FakeFleet(), spec.Spec('node:role:add', 'node/role-add', 'app-dev', [], [], []), directory)
            run.fleet.sh = Mock(return_value=subprocess.CompletedProcess([], 3, 'inactive\n', ''))
            self.assertTrue(steps.service(run, {'on': 'app-dev', 'name': 'docker.service', 'state': 'active'}))
            self.assertTrue(steps.package(run, {'on': 'app-dev', 'any': ['docker.io', 'docker-ce']}))
            run.fleet.sh.return_value = subprocess.CompletedProcess([], 0, 'active\n', '')
            self.assertEqual(steps.service(run, {'on': 'app-dev', 'name': 'docker.service', 'state': 'active'}), [])
            run.fleet.sh.return_value = subprocess.CompletedProcess([], 0, 'installed', '')
            self.assertEqual(steps.package(run, {'on': 'app-dev', 'any': ['docker.io', 'docker-ce']}), [])

    def test_role_success_cases_assert_effects_and_only_new_refusals_replay_on_base(self):
        root = Path(__file__).resolve().parents[4]
        loaded = spec.load(root / 'swamp/proof/node/role-add.cases.yaml', root / 'swamp/proof/batches.yaml')
        self.assertEqual((len(loaded.cases), list(loaded.waiting)), (17, ['application-repeat']))
        for case_id in ['required-only', 'application-repeat', 'failure-after-partial-change']:
            case = loaded.waiting.get(case_id) or loaded.case(case_id)
            checks = [step.name for stage in case.stages for step in stage.expect]
            self.assertIn('service', checks)
        for case_id in ['required-only', 'application-repeat']:
            self.assertIn('ansible_changes', [step.name for stage in (loaded.waiting.get(case_id) or loaded.case(case_id)).stages for step in stage.expect])
        self.assertEqual([case.id for case in loaded.cases if case.fails_on_base], [
            'analytics-option-on-other-role[postgres]',
            'analytics-option-on-other-role[clickhouse]', 'shared-node-authority'])


if __name__ == '__main__':
    unittest.main()

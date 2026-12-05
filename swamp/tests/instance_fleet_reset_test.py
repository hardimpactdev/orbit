"""The shared fleet-reset callable (swamp/ansible/instance_fleet_reset.py) against a fake copy (_support/fleet_copy.py): the Club key,
the restore, the start, the recovery, the migrate and the program the Ansible reset calls. The proof job's whole reset, with its waits,
is tested in swamp/proof/runner/tests/test_fleet_reset.py.
"""
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import types
import unittest
import unittest.mock
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent / '_support'))
from fleet_copy import GUESTS, KEY, FakeCopy, reset_module  # noqa: E402

ANSIBLE = Path(__file__).resolve().parents[1] / 'ansible'


class RestoreTest(unittest.TestCase):
    def test_a_restore_stops_in_one_call_restores_each_and_clears_the_pid_files_of_the_stopped_disks(self):
        copy = FakeCopy()
        result = reset_module.restore(copy.host())
        stops = copy.incus('stop')
        self.assertEqual([call[call.index('stop'):] for call in stops], [['stop', '--force', *GUESTS]])
        self.assertEqual(sorted(call[-2:] for call in copy.incus('snapshot')), sorted([name, 'base'] for name in GUESTS))
        self.assertEqual(copy.incus('start'), [])   # the caller starts the fleet: the job at once, the Ansible reset after its rules check
        secs = result.pop('secs')
        self.assertEqual(result, {'running': GUESTS, 'restored': GUESTS, 'pids_removed': [f'{name}/orbitinst0' for name in GUESTS]})
        self.assertEqual(set(secs), {'stop', 'restore', 'restore_each', 'pids'})
        self.assertEqual(list(secs['restore_each']), GUESTS)   # one time a container, in the order of the names
        # The pid files are cleared as root in the copy, the inner Incus is called as the user.
        clear = next(call for call in copy.calls if 'python3' in call)
        self.assertEqual(clear[:4], ['timeout', '60', 'sudo', '-n'])
        self.assertLess(copy.calls.index(copy.incus('snapshot')[-1]), copy.calls.index(clear))
        self.assertEqual(stops[0][:3], ['timeout', '60', 'incus'])

    def test_the_snapshot_name_is_the_callers(self):
        copy = FakeCopy(snapshots=('base-20261204',))
        reset_module.restore(copy.host(), snapshot='base-20261204')
        self.assertEqual({call[-1] for call in copy.incus('snapshot')}, {'base-20261204'})

    def test_a_stopped_fleet_is_restored_without_a_stop(self):
        copy = FakeCopy(running=[])
        self.assertEqual(reset_module.restore(copy.host())['running'], [])
        self.assertEqual(copy.incus('stop'), [])

    def test_the_restores_run_at_once(self):
        copy = FakeCopy()
        together = threading.Barrier(len(GUESTS), timeout=5)
        original = copy.run

        def restore_waits_for_the_others(argv, **kwargs):
            if 'snapshot' in argv and 'restore' in argv:
                together.wait()   # breaks, and fails the restore, unless the three restores are in flight together
            return original(argv, **kwargs)
        copy.run = restore_waits_for_the_others
        self.assertEqual(reset_module.restore(copy.host())['restored'], GUESTS)
        self.assertFalse(together.broken)

    def test_every_restore_runs_to_its_end_and_the_error_names_each_failed_container_in_name_order(self):
        copy = FakeCopy()
        copy.fail['restore:nested-app-prod'] = 'Error: prod busy'
        copy.fail['restore:nested-gateway'] = 'Error: gateway busy'
        with self.assertRaises(reset_module.ResetError) as raised:
            reset_module.restore(copy.host())
        self.assertEqual(str(raised.exception), 'nested-gateway, nested-app-prod did not restore base: Error: gateway busy; Error: prod busy')
        self.assertEqual(len(copy.incus('snapshot')), 3)   # the failure of one never cancels another
        self.assertTrue(all(state == 'RUNNING' for state in copy.state.values()))

    def test_a_restore_that_fails_after_the_stop_starts_the_ones_that_ran_and_names_the_first_reason(self):
        copy = FakeCopy(running=['nested-gateway', 'nested-app-dev'])
        copy.fail['restore:nested-app-dev'] = 'Error: Failed to restore snapshot'
        with self.assertRaises(reset_module.ResetError) as raised:
            reset_module.restore(copy.host())
        self.assertEqual(str(raised.exception), 'nested-app-dev did not restore base: Error: Failed to restore snapshot')
        self.assertEqual([call[call.index('start'):] for call in copy.incus('start')],
                         [['start', 'nested-gateway'], ['start', 'nested-app-dev']])
        self.assertEqual(copy.state['nested-app-prod'], 'STOPPED')   # it was stopped before and stays stopped

    def test_a_pid_clear_that_fails_fails_the_restore_and_the_fleet_runs_again(self):
        copy = FakeCopy()
        copy.fail['pids'] = 'Traceback: PermissionError'
        with self.assertRaisesRegex(reset_module.ResetError, 'cannot clear the network pid files: exit 1, Traceback: PermissionError'):
            reset_module.restore(copy.host())
        self.assertTrue(all(state == 'RUNNING' for state in copy.state.values()))

    def test_a_missing_nested_container_is_refused_before_the_stop(self):
        copy = FakeCopy()
        del copy.state['nested-app-prod']
        with self.assertRaisesRegex(reset_module.ResetError, 'no nested container nested-app-prod'):
            reset_module.restore(copy.host())
        self.assertEqual(copy.incus('stop'), [])

    def test_start_boots_the_stopped_ones_in_one_call_and_names_a_failure(self):
        copy = FakeCopy(running=['nested-gateway'])
        self.assertEqual(reset_module.start(copy.host()), ['nested-app-dev', 'nested-app-prod'])
        copy = FakeCopy(running=[])
        copy.fail['start'] = 'Error: nested-app-dev: Failed to start device'
        with self.assertRaisesRegex(reset_module.ResetError, f'{", ".join(GUESTS)} did not start: exit 1, Error: nested-app-dev'):
            reset_module.start(copy.host())


    def test_a_project_goes_to_every_inner_incus_call_and_to_the_pid_clear_since_sudo_drops_incus_project(self):
        copy = FakeCopy()
        reset_module.restore(copy.host(project='proofs'))
        reset_module.start(copy.host(project='proofs'))
        inner = [call for call in copy.calls if 'incus' in call]
        self.assertTrue(inner)
        self.assertTrue(all(call[call.index('incus') + 1:call.index('incus') + 3] == ['--project', 'proofs'] for call in inner), inner)
        clear = next(call for call in copy.calls if 'python3' in call)
        self.assertEqual(clear[clear.index('-c') + 2:clear.index(reset_module.POOLS)], ['--project', 'proofs'])
        # Without a project nothing names one: the client's current project.
        copy = FakeCopy()
        reset_module.restore(copy.host())
        self.assertFalse(any('--project' in call for call in copy.calls))


class ClubKeyTest(unittest.TestCase):
    def test_a_missing_key_fails_and_says_how_to_give_it(self):
        copy = FakeCopy()
        copy.key_present = False
        with self.assertRaises(reset_module.ResetError) as raised:
            reset_module.ensure_club_key(copy.host())
        self.assertIn('Club key is missing: /run/orbit-club/swamp-club-api-key is absent or empty', str(raised.exception))
        self.assertIn('--club-key-file', str(raised.exception))

    def test_a_present_key_is_only_tested_as_root(self):
        copy = FakeCopy()
        self.assertEqual(reset_module.ensure_club_key(copy.host()), 'present')
        self.assertEqual(copy.calls, [['sudo', '-n', 'test', '-s', '/run/orbit-club/swamp-club-api-key']])

    def test_a_given_key_goes_only_on_stdin_owned_as_orbit_delivers_it_and_never_in_an_argument_or_error(self):
        with tempfile.NamedTemporaryFile('w', suffix='.key') as key:
            key.write(KEY)
            key.flush()
            copy = FakeCopy()
            copy.key_present = False
            self.assertEqual(reset_module.ensure_club_key(copy.host(), key_file=key.name), 'given')
        self.assertEqual(copy.stdin, [KEY])
        self.assertFalse(any(KEY in word for call in copy.calls for word in call))
        write = copy.calls[0]
        self.assertEqual(write[:4], ['sudo', '-n', 'sh', '-c'])
        self.assertIn('umask 077', write[-1])
        self.assertIn('chown 1000:1000', write[-1])
        self.assertIn('chmod 0600', write[-1])
        self.assertIn('mv -f /run/orbit-club/.swamp-club-api-key.next /run/orbit-club/swamp-club-api-key', write[-1])
        # A write that fails names the path, never the key.
        copy = FakeCopy()
        copy.fail['club'] = 'sh: 1: cannot create /run/orbit-club/.swamp-club-api-key.next: Permission denied'
        with self.assertRaises(reset_module.ResetError) as raised:
            reset_module.ensure_club_key(copy.host(), key_text=KEY)
        self.assertNotIn(KEY, str(raised.exception))
        self.assertIn('cannot write /run/orbit-club/swamp-club-api-key', str(raised.exception))

    def test_an_empty_unreadable_or_doubly_given_key_is_refused(self):
        copy = FakeCopy()
        with self.assertRaisesRegex(reset_module.ResetError, 'the given key is empty'):
            reset_module.ensure_club_key(copy.host(), key_text='  \n')
        with self.assertRaisesRegex(reset_module.ResetError, 'cannot read the file /nonexistent/key: FileNotFoundError'):
            reset_module.ensure_club_key(copy.host(), key_file='/nonexistent/key')
        with self.assertRaisesRegex(reset_module.ResetError, 'not both'):
            reset_module.ensure_club_key(copy.host(), key_file='/x', key_text=KEY)
        self.assertEqual(copy.calls, [])

    def test_another_key_path_is_used_as_given(self):
        copy = FakeCopy()
        reset_module.ensure_club_key(copy.host(), key_text=KEY, path='/run/other/key')
        self.assertIn('mv -f /run/other/.key.next /run/other/key', copy.calls[0][-1])


class MigrateTest(unittest.TestCase):
    def test_an_applied_migration_restarts_the_gateway_services_and_none_restarts_nothing(self):
        copy = FakeCopy()
        copy.migrate_out = '   INFO  Running migrations.\n  2026_12_04_000000_x ... DONE\n'
        self.assertTrue(reset_module.migrate(copy.host(), 'nested-gateway'))
        restart = [call for call in copy.calls if 'restart' in call]
        self.assertEqual([call[call.index('restart') + 1:] for call in restart], [list(reset_module.GATEWAY_SERVICES)])
        migrate = next(call for call in copy.calls if 'artisan' in call)
        self.assertEqual(migrate[migrate.index('--cwd') + 1], '/home/orbit/orbit/apps/gateway')
        self.assertEqual(migrate[migrate.index('--') + 1:migrate.index('--') + 5], ['runuser', '-u', 'orbit', '--'])
        copy = FakeCopy()
        self.assertFalse(reset_module.migrate(copy.host(), 'nested-gateway'))
        self.assertFalse(any('restart' in call for call in copy.calls))

    def test_a_failed_migration_names_its_reason(self):
        copy = FakeCopy()
        copy.fail['migrate'] = 'SQLSTATE[HY000] database is locked'
        with self.assertRaisesRegex(reset_module.ResetError, 'cannot migrate the nested Gateway: exit 1, SQLSTATE'):
            reset_module.migrate(copy.host(), 'nested-gateway')


class ProgramTest(unittest.TestCase):
    """The Ansible reset calls `restore` and `recover` as a program, through the outer prefix into the copy."""

    def program(self, argv, copy):
        out = []
        original = reset_module.Host.__init__

        def init(host, root, incus, run=None, **kwargs):
            original(host, root, incus, run=copy.run, **kwargs)
        with unittest.mock.patch.object(reset_module.Host, '__init__', init), \
                unittest.mock.patch('builtins.print', side_effect=out.append):
            code = reset_module.main(argv)
        return code, json.loads(out[-1])

    def test_restore_runs_every_command_through_the_outer_prefix_and_prints_the_ones_that_ran(self):
        copy = FakeCopy(running=['nested-gateway'])
        prefix = ['incus', '--project', 'orbit-instances-nested', 'exec', 'instance-7', '--']
        copy.prefix = prefix
        code, line = self.program(['restore', '--outer-json', json.dumps(prefix), '--snapshot', 'base', '--', *GUESTS], copy)
        self.assertEqual(code, 0)
        self.assertEqual(set(line.pop('secs')), {'stop', 'restore', 'restore_each', 'pids'})
        self.assertEqual(line, {'running': ['nested-gateway'], 'restored': GUESTS,
                                'pids_removed': [f'{name}/orbitinst0' for name in GUESTS]})
        for call in copy.calls:
            words = call[2:] if call[0] == 'timeout' else call
            self.assertEqual(words[:len(prefix)], prefix, call)
        self.assertTrue(all(state == 'STOPPED' for state in copy.state.values()))   # the Ansible start starts them, after its rules check

    def test_a_failed_restore_prints_the_error_and_exits_1(self):
        copy = FakeCopy()
        code, line = self.program(['restore', '--snapshot', 'gone', '--', *GUESTS], copy)
        self.assertEqual(code, 1)
        self.assertIn('did not restore gone', line['error'])
        self.assertTrue(all(state == 'RUNNING' for state in copy.state.values()))

    def test_recover_starts_each_named_container_one_by_one(self):
        copy = FakeCopy(running=[])
        code, line = self.program(['recover', '--', 'nested-gateway', 'nested-app-dev'], copy)
        self.assertEqual((code, line), (0, {'recovered': ['nested-gateway', 'nested-app-dev']}))
        self.assertEqual([call[call.index('start'):] for call in copy.incus('start')], [['start', 'nested-gateway'], ['start', 'nested-app-dev']])

    def test_the_program_never_runs_the_orbit_cli_or_a_proof_operation(self):
        copy = FakeCopy()
        self.program(['restore', '--', *GUESTS], copy)
        self.program(['recover', '--', *GUESTS], copy)
        for call in copy.calls:
            self.assertNotIn('apps/cli/orbit', ' '.join(call))
            self.assertNotIn('proof', ' '.join(call))
            self.assertNotEqual(call[0], 'curl')


    def test_run_as_python3_c_the_program_needs_no_file_beside_it_and_clears_with_the_given_runtime_source(self):
        """The Ansible reset runs on the copy's Node, where neither file exists: it sends this file's source with `python3 -I -c` and the
        runtime's in --runtime-source."""
        module = types.ModuleType('instance_fleet_reset_c')   # as `python3 -c` loads it: no __file__
        exec(compile((ANSIBLE / 'instance_fleet_reset.py').read_text(), '<string>', 'exec'), module.__dict__)  # noqa: S102
        self.assertIsNone(module.RUNTIME_SCRIPT)
        copy = FakeCopy()
        out = []
        original = module.Host.__init__

        def init(host, root, incus, run=None, **kwargs):
            original(host, root, incus, run=copy.run, **kwargs)
        with unittest.mock.patch.object(module.Host, '__init__', init), unittest.mock.patch('builtins.print', side_effect=out.append):
            self.assertEqual(module.main(['restore', '--runtime-source', 'RUNTIME SOURCE', '--', *GUESTS]), 0)
            clear = next(call for call in copy.calls if 'python3' in call)
            self.assertEqual(clear[clear.index('-c') + 1], 'RUNTIME SOURCE')
            # Without it the program is refused before any command, so the fleet keeps running.
            copy = FakeCopy()
            self.assertEqual(module.main(['restore', '--', *GUESTS]), 1)
            self.assertEqual(module.main(['recover', '--', *GUESTS]), 1)
        self.assertIn('needs --runtime-source', json.loads(out[-1])['error'])
        self.assertEqual(copy.calls, [])
        # A recovery never fails on it: its clear is best effort.
        host = module.Host.local(run=FakeCopy(running=[]).run)
        self.assertEqual(module.clear_pid_files(host, GUESTS, best_effort=True), [])
        with self.assertRaisesRegex(module.ResetError, 'needs --runtime-source'):
            module.clear_pid_files(host, GUESTS)

    def test_the_program_runs_from_its_source_in_a_folder_without_the_files_through_a_real_python3(self):
        with tempfile.TemporaryDirectory() as folder:
            outer = Path(folder) / 'outer.py'
            # A copy reached through the outer prefix: it answers the inner Incus and the pid clear, and logs every command.
            outer.write_text(
                'import json, sys\n'
                'words = sys.argv[1:]\n'
                'open(sys.argv[0] + ".log", "a").write(json.dumps(words) + "\\n")\n'
                'while words[0] in ("timeout",) or words[0].isdigit():\n'
                '    words = words[1:]\n'
                'if words[0] == "python3":\n'
                '    names = words[words.index("/var/lib/incus/storage-pools") + 1:]\n'
                '    print(json.dumps({"removed": [n + "/orbitinst0" for n in names], "skipped": [], "unsafe": []}))\n'
                'elif words[1] == "list":\n'
                '    print("nested-gateway,RUNNING\\nnested-app-dev,RUNNING\\nnested-app-prod,STOPPED")\n')
            prefix = [sys.executable, str(outer)]
            log = Path(str(outer) + '.log')
            work = Path(folder) / 'elsewhere'
            work.mkdir()
            done = subprocess.run([sys.executable, '-I', '-c', (ANSIBLE / 'instance_fleet_reset.py').read_text(), 'restore',
                                   '--runtime-source', 'RUNTIME SOURCE', '--outer-json', json.dumps(prefix), '--snapshot', 'base', '--',
                                   *GUESTS], check=False, capture_output=True, text=True, cwd=work, env={'PATH': os.environ.get('PATH', '')}, timeout=60)
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            printed = json.loads(done.stdout.strip().splitlines()[-1])
            self.assertEqual(list(printed.pop('secs')['restore_each']), GUESTS)
            self.assertEqual(printed,
                             {'running': ['nested-gateway', 'nested-app-dev'], 'restored': GUESTS,
                              'pids_removed': [f'{name}/orbitinst0' for name in GUESTS]})
            calls = [json.loads(line) for line in log.read_text().splitlines()]
            clear = next(call for call in calls if 'python3' in call)
            self.assertEqual(clear[clear.index('-c') + 1], 'RUNTIME SOURCE')

    def test_the_ansible_reset_reads_its_programs_on_the_controller_and_never_runs_a_controller_path_on_the_node(self):
        """The fleet_reset phase runs on the copy's Node over SSH: a `playbook_dir` path is a controller path there. Every helper of the fleet
        tasks is read with `lookup` and sent as source."""
        for tasks in sorted((ANSIBLE / 'tasks').glob('instance-fleet*.yml')):
            for number, line in enumerate(tasks.read_text().splitlines(), 1):
                for found in re.finditer(r'playbook_dir', line):
                    with self.subTest(file=tasks.name, line=number):
                        self.assertRegex(line[:found.start()], r"lookup\('ansible\.builtin\.file',\s*$", line)
        reset = (ANSIBLE / 'tasks/instance-fleet-reset.yml').read_text()
        self.assertIn("lookup('ansible.builtin.file', playbook_dir ~ '/instance_fleet_reset.py')", reset)
        self.assertIn("lookup('ansible.builtin.file', playbook_dir ~ '/instance_fleet_runtime.py')", reset)
        self.assertNotIn('ansible_playbook_python', reset)


if __name__ == '__main__':
    unittest.main()

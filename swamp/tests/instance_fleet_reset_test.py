"""The shared fleet-reset callable (swamp/ansible/instance_fleet_reset.py) against a fake copy (_support/fleet_copy.py): the Club key,
the restore, the start, the recovery, the migrate and the program the Ansible reset calls. The proof job's whole reset, with its waits,
is tested in swamp/proof/runner/tests/test_fleet_reset.py.
"""
import json
import sys
import tempfile
import unittest
import unittest.mock
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent / '_support'))
from fleet_copy import GUESTS, KEY, FakeCopy, reset_module  # noqa: E402


class RestoreTest(unittest.TestCase):
    def test_a_restore_stops_in_one_call_restores_each_and_clears_the_pid_files_of_the_stopped_disks(self):
        copy = FakeCopy()
        result = reset_module.restore(copy.host())
        stops = copy.incus('stop')
        self.assertEqual([call[call.index('stop'):] for call in stops], [['stop', '--force', *GUESTS]])
        self.assertEqual([call[-2:] for call in copy.incus('snapshot')], [[name, 'base'] for name in GUESTS])
        self.assertEqual(copy.incus('start'), [])   # the caller starts the fleet: the job at once, the Ansible reset after its rules check
        self.assertEqual(result, {'running': GUESTS, 'restored': GUESTS, 'pids_removed': [f'{name}/orbitinst0' for name in GUESTS]})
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

        def init(host, root, incus, run=None):
            original(host, root, incus, run=copy.run)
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


if __name__ == '__main__':
    unittest.main()

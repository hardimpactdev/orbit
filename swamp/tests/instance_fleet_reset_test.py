"""The fleet-reset callable (swamp/ansible/instance_fleet_reset.py) against a fake copy: every Incus call is recorded, none runs.

The copy holds three nested containers. `run` answers `incus list`, `stop`, `snapshot restore`, `start`, `exec` and the pid-file clear,
the Club key commands as root, and the nested Gateway's health reads over curl.
"""
import json
import subprocess
import sys
import tempfile
import unittest
import unittest.mock
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'ansible'))
import instance_fleet_reset as reset_module  # noqa: E402

GUESTS = list(reset_module.GUESTS)
KEY = 'club-secret-value-0123456789'


def done(argv, code=0, out='', err=''):
    return subprocess.CompletedProcess(argv, code, out, err)


class FakeCopy:
    """A copy whose inner Incus runs the three nested containers. `fail` maps a step name to the stderr it fails with."""

    def __init__(self, running=GUESTS, snapshots=('base',)):
        self.state = {name: 'RUNNING' if name in running else 'STOPPED' for name in GUESTS}
        self.snapshots = set(snapshots)
        self.calls, self.stdin = [], []
        self.fail = {}
        self.key_present = True
        self.migrate_out = '   INFO  Nothing to migrate.\n'
        self.doctor = '{"data":{"healthy":true,"nodes":[]}}'
        self.nodes = [{'name': role, 'agent': {'state': 'online'}} for role in reset_module.ROLES] + [
            {'name': 'operator', 'wireguard_public_key': 'k' * 43 + '='}]
        self.clock = 0.0
        self.prefix = []   # the outer prefix the program gets, stripped before the fake reads a command

    def run(self, argv, capture_output=True, text=True, timeout=None, input=None, stdin=None):
        self.calls.append(list(argv))
        if input is not None:
            self.stdin.append(input)
        words = list(argv)
        while words and words[0] in ('timeout', 'sudo', '-n') or (words and words[0].isdigit()):
            words = words[1:]
        if self.prefix and words[:len(self.prefix)] == self.prefix:
            words = words[len(self.prefix):]
            while words and words[0] in ('timeout',) or (words and words[0].isdigit()):
                words = words[1:]
        if words[:1] == ['curl']:
            if any(word.endswith('/api/v1/doctor') for word in words):
                return done(argv, 0, self.doctor)
            return done(argv, 0, json.dumps({'data': self.nodes}))
        if words[:1] == ['test']:
            return done(argv, 0 if self.key_present else 1)
        if words[:2] == ['sh', '-c']:
            if 'club' in self.fail:
                return done(argv, 1, '', self.fail['club'])
            self.key_present = True
            return done(argv)
        if words[:1] == ['python3']:
            if 'pids' in self.fail:
                return done(argv, 1, '', self.fail['pids'])
            names = words[words.index(reset_module.POOLS) + 1:]
            skipped = [name for name in names if self.state[name] != 'STOPPED']
            return done(argv, 0, json.dumps({'removed': [f'{name}/orbitinst0' for name in names if name not in skipped],
                                              'skipped': skipped, 'unsafe': []}))
        assert words[0] == 'incus', argv
        verb = words[1]
        if verb == 'list':
            return done(argv, 0, ''.join(f'{name},{state}\n' for name, state in self.state.items()))
        if verb == 'stop':
            for name in words[3:]:
                self.state[name] = 'STOPPED'
            return done(argv)
        if verb == 'snapshot':
            name, snapshot = words[3], words[4]
            if f'restore:{name}' in self.fail or snapshot not in self.snapshots:
                return done(argv, 1, '', self.fail.get(f'restore:{name}', f'Snapshot "{snapshot}" not found'))
            return done(argv)
        if verb == 'start':
            if 'start' in self.fail and len(words) > 3:
                return done(argv, 1, '', self.fail['start'])
            for name in words[2:]:
                self.state[name] = 'RUNNING'
            return done(argv)
        if verb == 'exec':
            rest = words[words.index('--') + 1:]
            if rest[:2] == ['systemctl', 'is-active']:
                return done(argv, 0, 'active\n' * (len(rest) - 2))
            if 'artisan' in rest:
                if 'migrate' in self.fail:
                    return done(argv, 1, '', self.fail['migrate'])
                return done(argv, 0, self.migrate_out)
            if rest[:2] == ['systemctl', 'restart']:
                return done(argv)
        raise AssertionError(f'the fake copy does not know {argv}')

    def host(self):
        return reset_module.Host.local(run=self.run, sleep=self.tick, clock=lambda: self.clock)

    def tick(self, seconds):
        self.clock += seconds

    def incus(self, verb):
        def inner(call):
            return len(call) - 1 - call[::-1].index('incus')
        return [call for call in self.calls if 'incus' in call and call[inner(call) + 1] == verb]


class ResetTest(unittest.TestCase):
    def test_a_reset_stops_in_one_call_restores_each_clears_pids_starts_together_migrates_and_waits_for_readiness(self):
        copy = FakeCopy()
        result = reset_module.reset(copy.host())
        stops, starts = copy.incus('stop'), copy.incus('start')
        self.assertEqual([call[call.index('stop'):] for call in stops], [['stop', '--force', *GUESTS]])
        self.assertEqual([call[-2:] for call in copy.incus('snapshot')], [[name, 'base'] for name in GUESTS])
        self.assertEqual([call[call.index('start'):] for call in starts], [['start', *GUESTS]])
        order = [next(word for word in call if word in ('test', 'stop', 'snapshot', 'python3', 'start', 'is-active', 'artisan', 'curl'))
                 for call in copy.calls if 'list' not in call]
        self.assertEqual(order[0], 'test')   # the Club key before any change
        self.assertLess(order.index('python3'), order.index('start'))
        self.assertLess(order.index('start'), order.index('is-active'))
        self.assertLess(order.index('is-active'), order.index('artisan'))
        self.assertLess(order.index('artisan'), order.index('curl'))
        self.assertEqual(result['snapshot'], 'base')
        self.assertEqual(result['club_key'], 'present')
        self.assertFalse(result['migrated'])
        self.assertEqual(set(result['secs']), {'club_key', 'restore', 'start', 'mounts', 'migrate', 'ready', 'total'})
        # The pid files are cleared as root in the copy, the inner Incus is called as the user.
        clear = next(call for call in copy.calls if 'python3' in call)
        self.assertEqual(clear[:4], ['timeout', '60', 'sudo', '-n'])
        self.assertEqual(stops[0][:3], ['timeout', '60', 'incus'])

    def test_the_snapshot_name_is_the_callers(self):
        copy = FakeCopy(snapshots=('base-20261204',))
        reset_module.reset(copy.host(), snapshot='base-20261204')
        self.assertEqual({call[-1] for call in copy.incus('snapshot')}, {'base-20261204'})

    def test_a_stopped_fleet_is_restored_without_a_stop_and_started(self):
        copy = FakeCopy(running=[])
        reset_module.reset(copy.host())
        self.assertEqual(copy.incus('stop'), [])
        self.assertEqual(len(copy.incus('start')), 1)

    def test_a_missing_club_key_fails_before_any_change_and_says_how_to_give_it(self):
        copy = FakeCopy()
        copy.key_present = False
        with self.assertRaises(reset_module.ResetError) as raised:
            reset_module.reset(copy.host())
        self.assertIn('Club key is missing', str(raised.exception))
        self.assertIn('--club-key-file', str(raised.exception))
        self.assertEqual(copy.incus('stop') + copy.incus('snapshot'), [])

    def test_a_given_key_goes_only_on_stdin_owned_as_orbit_delivers_it_and_never_in_an_argument_or_error(self):
        with tempfile.NamedTemporaryFile('w', suffix='.key') as key:
            key.write(KEY)
            key.flush()
            copy = FakeCopy()
            copy.key_present = False
            result = reset_module.reset(copy.host(), club_key_file=key.name)
            self.assertEqual(result['club_key'], 'given')
            self.assertEqual(copy.stdin, [KEY])
            self.assertFalse(any(KEY in word for call in copy.calls for word in call))
            write = next(call for call in copy.calls if call[2:4] == ['sh', '-c'])
            self.assertEqual(write[:2], ['sudo', '-n'])
            self.assertIn('chown 1000:1000', write[-1])
            self.assertIn('chmod 0600', write[-1])
            self.assertIn('mv -f /run/orbit-club/.swamp-club-api-key.next /run/orbit-club/swamp-club-api-key', write[-1])
            # A write that fails names the path, never the key.
            copy = FakeCopy()
            copy.fail['club'] = 'sh: 1: cannot create /run/orbit-club/.swamp-club-api-key.next: Permission denied'
            with self.assertRaises(reset_module.ResetError) as raised:
                reset_module.reset(copy.host(), club_key_text=KEY)
            self.assertNotIn(KEY, str(raised.exception))
            self.assertEqual(copy.incus('stop'), [])

    def test_an_empty_or_unreadable_key_is_refused(self):
        copy = FakeCopy()
        with self.assertRaisesRegex(reset_module.ResetError, 'the given key is empty'):
            reset_module.reset(copy.host(), club_key_text='  \n')
        with self.assertRaisesRegex(reset_module.ResetError, 'cannot read the file /nonexistent/key: FileNotFoundError'):
            reset_module.reset(copy.host(), club_key_file='/nonexistent/key')
        with self.assertRaisesRegex(reset_module.ResetError, 'not both'):
            reset_module.reset(copy.host(), club_key_file='/x', club_key_text=KEY)

    def test_a_restore_that_fails_after_the_stop_starts_the_ones_that_ran_and_names_the_first_reason(self):
        copy = FakeCopy(running=['nested-gateway', 'nested-app-dev'])
        copy.fail['restore:nested-app-dev'] = 'Error: Failed to restore snapshot'
        with self.assertRaises(reset_module.ResetError) as raised:
            reset_module.reset(copy.host())
        self.assertIn('nested-app-dev did not restore base: Error: Failed to restore snapshot', str(raised.exception))
        self.assertEqual([call[call.index('start'):] for call in copy.incus('start')],
                         [['start', 'nested-gateway'], ['start', 'nested-app-dev']])
        self.assertEqual(copy.state['nested-app-prod'], 'STOPPED')   # it was stopped before and stays stopped

    def test_a_readiness_that_never_comes_fails_with_what_the_last_read_got_and_the_fleet_runs_again(self):
        copy = FakeCopy()
        copy.doctor = '{"data":{"healthy":false}}'
        with self.assertRaises(reset_module.ResetError) as raised:
            reset_module.reset(copy.host(), ready_seconds=10)
        self.assertIn("readiness check 'doctor' failed after 10 s", str(raised.exception))
        self.assertIn('"healthy":false', str(raised.exception))
        self.assertTrue(all(state == 'RUNNING' for state in copy.state.values()))

    def test_an_offline_agent_or_an_unknown_operator_fails_readiness(self):
        copy = FakeCopy()
        copy.nodes[1]['agent'] = {'state': 'offline'}
        with self.assertRaisesRegex(reset_module.ResetError, "'agents' failed: the agent of app-dev is not online"):
            reset_module.reset(copy.host())
        copy = FakeCopy()
        copy.nodes = copy.nodes[:3]
        with self.assertRaisesRegex(reset_module.ResetError, "'operator' failed"):
            reset_module.reset(copy.host())

    def test_an_applied_migration_restarts_the_gateway_services_and_none_restarts_nothing(self):
        copy = FakeCopy()
        copy.migrate_out = '   INFO  Running migrations.\n  2026_12_04_000000_x ... DONE\n'
        self.assertTrue(reset_module.reset(copy.host())['migrated'])
        restart = [call for call in copy.calls if 'restart' in call]
        self.assertEqual([call[call.index('restart') + 1:] for call in restart], [list(reset_module.GATEWAY_SERVICES)])
        migrate = next(call for call in copy.calls if 'artisan' in call)
        self.assertEqual(migrate[migrate.index('--cwd') + 1], '/home/orbit/orbit/apps/gateway')
        self.assertEqual(migrate[migrate.index('--') + 1:migrate.index('--') + 5], ['runuser', '-u', 'orbit', '--'])
        copy = FakeCopy()
        reset_module.reset(copy.host())
        self.assertFalse(any('restart' in call for call in copy.calls))

    def test_a_failed_migration_fails_the_reset_and_the_fleet_runs_again(self):
        copy = FakeCopy()
        copy.fail['migrate'] = 'SQLSTATE[HY000] database is locked'
        with self.assertRaisesRegex(reset_module.ResetError, 'cannot migrate the nested Gateway: exit 1, SQLSTATE'):
            reset_module.reset(copy.host())
        self.assertTrue(all(state == 'RUNNING' for state in copy.state.values()))

    def test_a_missing_nested_container_is_refused_before_the_stop(self):
        copy = FakeCopy()
        del copy.state['nested-app-prod']
        with self.assertRaisesRegex(reset_module.ResetError, 'no nested container nested-app-prod'):
            reset_module.reset(copy.host())
        self.assertEqual(copy.incus('stop'), [])

    def test_the_reset_never_runs_the_orbit_cli_or_a_proof_operation(self):
        copy = FakeCopy()
        reset_module.reset(copy.host())
        for call in copy.calls:
            text = ' '.join(call)
            self.assertNotIn('apps/cli/orbit', text)
            self.assertNotIn('proof', text)
            if call[0] == 'curl':
                self.assertIn(call[call.index('-X') + 2], ('https://10.45.0.1/api/v1/doctor', 'https://10.45.0.1/api/v1/nodes'))


class ProgramTest(unittest.TestCase):
    """The Ansible reset calls `restore` and `recover` as a program, through the outer prefix into the copy."""

    def program(self, argv, copy):
        out = []
        original = reset_module.Host.__init__

        def init(host, root, incus, run=None, sleep=None, clock=None):
            original(host, root, incus, run=copy.run, sleep=copy.tick, clock=lambda: copy.clock)
        reset_module.Host.__init__ = init
        try:
            printed = unittest.mock.patch('builtins.print', side_effect=lambda line: out.append(line))
            with printed:
                code = reset_module.main(argv)
        finally:
            reset_module.Host.__init__ = original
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


if __name__ == '__main__':
    unittest.main()

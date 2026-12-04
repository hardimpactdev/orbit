"""The proof job's whole fleet reset (tools/swamp-proof-guest/fleet_reset.py) against a fake copy: the order of the Club key, the restore,
the start, the waits, the migrate and the readiness, and what a failure leaves. Every Incus call is recorded, none runs; the fake copy
is swamp/tests/_support/fleet_copy.py, which the shared callable's own tests use too."""
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT / 'tools/swamp-proof-guest'))
sys.path.insert(0, str(ROOT / 'swamp/tests/_support'))
import fleet_reset  # noqa: E402
from fleet_copy import GUESTS, KEY, FakeCopy  # noqa: E402


def reset(copy, **options):
    return fleet_reset.reset(copy.host(), clock=fleet_reset.Clock(copy.now, copy.tick), **options)


class FleetResetTest(unittest.TestCase):
    def test_a_reset_checks_the_key_restores_starts_together_waits_for_mounts_migrates_and_waits_for_readiness(self):
        copy = FakeCopy()
        result = reset(copy)
        order = [next(word for word in call if word in ('test', 'stop', 'snapshot', 'python3', 'start', 'is-active', 'artisan', 'curl'))
                 for call in copy.calls if 'list' not in call]
        self.assertEqual(order[0], 'test')   # the Club key before any change
        self.assertEqual(order.index('stop'), 1)
        self.assertLess(order.index('python3'), order.index('start'))
        self.assertLess(order.index('start'), order.index('is-active'))
        self.assertLess(order.index('is-active'), order.index('artisan'))
        self.assertLess(order.index('artisan'), order.index('curl'))
        self.assertEqual([call[call.index('start'):] for call in copy.incus('start')], [['start', *GUESTS]])
        self.assertEqual((result['snapshot'], result['club_key'], result['migrated']), ('base', 'present', False))
        self.assertEqual(set(result['secs']), {'club_key', 'restore', 'restore_split', 'start', 'mounts', 'migrate', 'ready', 'total'})
        self.assertEqual(set(result['secs']['restore_split']), {'stop', 'restore', 'restore_each', 'pids'})
        # The nested Gateway's mounts include its Swamp state: the reset holds the Club key.
        gateway = next(call for call in copy.calls if 'is-active' in call and 'nested-gateway' in call)
        self.assertIn('home-orbit-orbit-swamp-.swamp.mount', gateway)

    def test_the_snapshot_and_a_given_key_reach_the_shared_callable(self):
        copy = FakeCopy(snapshots=('base-20261204',))
        copy.key_present = False
        result = reset(copy, snapshot='base-20261204', club_key_text=KEY)
        self.assertEqual((result['snapshot'], result['club_key']), ('base-20261204', 'given'))
        self.assertEqual({call[-1] for call in copy.incus('snapshot')}, {'base-20261204'})
        self.assertEqual(copy.stdin, [KEY])

    def test_a_missing_key_fails_before_any_change(self):
        copy = FakeCopy()
        copy.key_present = False
        with self.assertRaisesRegex(fleet_reset.ResetError, 'Club key is missing'):
            reset(copy)
        self.assertEqual(copy.incus('stop') + copy.incus('snapshot'), [])

    def test_a_readiness_that_never_comes_fails_with_what_the_last_read_got_and_the_fleet_runs_again(self):
        copy = FakeCopy()
        copy.doctor = '{"data":{"healthy":false}}'
        with self.assertRaises(fleet_reset.ResetError) as raised:
            reset(copy, ready_seconds=10)
        self.assertEqual(str(raised.exception), 'readiness check \'doctor\' failed after 10 s: {"data":{"healthy":false}}')
        self.assertTrue(all(state == 'RUNNING' for state in copy.state.values()))
        self.assertEqual(sum(1 for call in copy.calls if '/api/v1/doctor' in ' '.join(call)), 11)   # polled every second within 10 s

    def test_an_offline_agent_or_an_unknown_operator_fails_readiness(self):
        copy = FakeCopy()
        copy.nodes[1]['agent'] = {'state': 'offline'}
        with self.assertRaisesRegex(fleet_reset.ResetError, "'agents' failed: the agent of app-dev is not online"):
            reset(copy)
        copy = FakeCopy()
        copy.nodes = copy.nodes[:3]
        with self.assertRaisesRegex(fleet_reset.ResetError, "'operator' failed"):
            reset(copy)

    def test_mounts_that_never_come_up_fail_with_the_bound_and_the_container(self):
        copy = FakeCopy()
        original = copy.run

        def activating(argv, **kwargs):
            if 'is-active' in argv and 'nested-app-dev' in argv:
                copy.calls.append(list(argv))
                return fleet_reset.shared.subprocess.CompletedProcess(argv, 3, 'active\nactivating\nactive\n', '')
            return original(argv, **kwargs)
        copy.run = activating
        with self.assertRaisesRegex(fleet_reset.ResetError, 'the state mounts are not active after 60 s in nested-app-dev'):
            reset(copy)
        self.assertTrue(all(state == 'RUNNING' for state in copy.state.values()))

    def test_a_failed_migration_fails_the_reset_and_the_fleet_runs_again(self):
        copy = FakeCopy()
        copy.fail['migrate'] = 'SQLSTATE[HY000] database is locked'
        with self.assertRaisesRegex(fleet_reset.ResetError, 'cannot migrate the nested Gateway: exit 1, SQLSTATE'):
            reset(copy)
        self.assertTrue(all(state == 'RUNNING' for state in copy.state.values()))

    def test_the_reset_never_runs_the_orbit_cli_or_a_proof_operation(self):
        copy = FakeCopy()
        reset(copy)
        for call in copy.calls:
            text = ' '.join(call)
            self.assertNotIn('apps/cli/orbit', text)
            self.assertNotIn('proof', text)
            if call[0] == 'curl':
                self.assertIn(call[call.index('-X') + 2], ('https://10.45.0.1/api/v1/doctor', 'https://10.45.0.1/api/v1/nodes'))


if __name__ == '__main__':
    unittest.main()

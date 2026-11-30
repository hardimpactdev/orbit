"""The clone-destroy proof rejects each predating Route action, and the deleted `instance.destroy`, in a declared step, a failure-only step, or either Node's journal."""
import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent / 'swamp-proof-guest'))
import route_lifecycle  # noqa: E402

CLEAN_STEPS = [{'name': 'dns-0', 'action': 'config.apply'}, {'name': 'caddyback-3', 'action': 'config.apply'}, {'name': 'delete', 'action': 'incus.instance.ensure'}]
CLEAN_JOURNAL = [{'operation': '7:dns-0', 'action': 'config.apply'}, {'operation': '7:delete', 'action': 'incus.instance.ensure'}]


class ForbiddenActionsTest(unittest.TestCase):
    def test_the_composed_path_has_none(self):
        self.assertEqual(route_lifecycle.forbidden_actions(CLEAN_STEPS, CLEAN_JOURNAL), [])

    def test_each_forbidden_action_is_rejected_in_a_step_a_failure_only_step_and_the_journal(self):
        for action in ('dns.publish_records', 'instance.destroy', 'route.publish_site', 'route.withdraw_site'):
            with self.subTest(action=action):
                declared = CLEAN_STEPS + [{'name': 'dns-1', 'action': action}]
                failure_only = CLEAN_STEPS + [{'name': 'caddyback-4', 'action': action, 'on_failure': True}]
                journaled = CLEAN_JOURNAL + [{'operation': '7:withdraw-3', 'action': action}]
                self.assertEqual(route_lifecycle.forbidden_actions(declared, CLEAN_JOURNAL), [f'step dns-1: {action}'])
                self.assertEqual(route_lifecycle.forbidden_actions(failure_only, CLEAN_JOURNAL), [f'step caddyback-4: {action}'])
                self.assertEqual(route_lifecycle.forbidden_actions(CLEAN_STEPS, journaled), [f'journal 7:withdraw-3: {action}'])


class RemovalSkipsTest(unittest.TestCase):
    def test_the_plan_explains_each_skipped_slot_and_nothing_else(self):
        read = {'state': 'present', 'status': 'Running', 'ephemeral': False,
                'disks': [{'key': 'root', 'pool': 'p', 'source': None, 'origin': 'instance'}, {'key': 'inner-pool', 'pool': 'p', 'source': 'inner-7', 'origin': 'instance'}]}
        steps = [{'name': 'read', 'output': json.dumps(read)}, {'name': 'stop', 'output': None}, {'name': 'detach-0', 'output': None},
                 {'name': 'detach-1', 'output': None}, {'name': 'delete', 'output': None}, {'name': 'rules', 'output': json.dumps({'rules': [{}]})},
                 {'name': 'rule-0', 'output': None}, {'name': 'rule-1', 'output': None}]
        self.assertEqual(route_lifecycle.removal_skips(steps), {'detach-1', 'rule-1'})
        steps[0]['output'] = json.dumps({'state': 'absent'})
        self.assertEqual(route_lifecycle.removal_skips(steps), {'stop', 'detach-0', 'detach-1', 'delete', 'rule-1'})

    def test_a_predating_action_is_listed_from_the_repository(self):
        self.assertIn('instance.start', route_lifecycle.PREDATING)
        self.assertNotIn('incus.instance.ensure', route_lifecycle.PREDATING)


if __name__ == '__main__':
    unittest.main()

"""CloneLane's real-copy shapes against stand-ins: the legacy task-VM rule built from the clone's T3 rule, and the three readers of a
shaped clone, which must agree and leave the shape as it was."""
import sys
import threading
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parents[4] / 'tools/swamp-proof-guest'))
from clone_lifecycle import CloneLane, ProofFailure  # noqa: E402

COPY, NODE = 7, 2
T3 = "ufw route allow in on orbit out on orbitinst0 to 10.253.0.7 port 3773 proto tcp comment 'orbit:instance-7-t3'"


def answer(state):
    return {'instance_id': COPY, 'state': state, 'reason': None, 'read_at': 'now', 'duration_ms': 5, 'head': 'main', 'uncommitted': 0}


class Rules(CloneLane):
    def __init__(self, lines):
        self.node, self.lines = 'app-dev', lines

    def guest(self, node, *argv, stdin=None, timeout=45):
        return '\n'.join(self.lines)


class Lane(CloneLane):
    """Conn answers by the reader the Node reports and the workspace's phase; the bus records the orders each reader sends."""

    def __init__(self, disagree=None, changes=None):
        self.clones = {'owned': {'instance': COPY, 'shape': {'shape': 'foreign-git'}}}
        self.node_id, self.bus, self.bus_lock, self.records = NODE, [], threading.Lock(), {}
        self.conn_before, self.via, self.phase, self.disagree, self.changes, self.reads = None, None, 'clean', disagree, changes, 0
        self.capability = self.composed_state = None

    def api(self, method, path, body=None, key=None):
        return 200, {'conn': True}, {}

    def watch_reads(self):
        pass

    def stop_watch(self):
        pass

    def record(self, name, data):
        self.records[name] = data

    def switch_reader(self, via):
        self.via = via

    def shape_state(self, instance):
        changed = self.changes is not None and self.reads > 0
        return {'git_owner': 'orbit 1000', 'foreign_in_git': ['root index'] if changed else [], 'hook_markers': []}

    def workspace(self, instance, script):
        self.phase = 'dirty' if 'orbit-proof-untracked' in script and 'rm ' not in script else 'clean'

    def conn(self, method, path, body=None, key=None):
        time.sleep(0.003)
        actions = {'composed': ['git.worktree.read', 'incus.instance.read'], 'work_read': ['instance.work_read'], 'ssh': []}[self.via]
        with self.bus_lock:
            for action in actions:
                self.bus.append({'event': 'order', 'target': str(NODE), 'action': action, 'at_ms': int(time.time() * 1000)})
        time.sleep(0.003)
        self.reads += 1
        state = 'unknown' if self.via == self.disagree and self.phase == 'clean' else self.phase
        return 200, {**answer(state), 'reason': 'not_a_repository' if state == 'unknown' else None}, {}, 9


class RealCopyShapesTest(unittest.TestCase):
    def setUp(self):
        self.grace = sys.modules['clone_lifecycle'].WORK_REPLY_GRACE
        sys.modules['clone_lifecycle'].WORK_REPLY_GRACE = 0

    def tearDown(self):
        sys.modules['clone_lifecycle'].WORK_REPLY_GRACE = self.grace

    def test_the_legacy_rule_is_t3s_rule_as_a_deny_from_the_task_vm_network(self):
        spec, comment = Rules(["ufw allow 22/tcp comment 'orbit:ssh'", T3]).legacy_rule(COPY)

        self.assertEqual(spec, ['route', 'deny', 'in', 'on', 'orbit', 'out', 'on', 'orbitinst0', 'from', '10.44.0.128/25',
                                'to', '10.253.0.7', 'port', '3773', 'proto', 'tcp'])
        self.assertEqual(comment, 'orbit:instance-7-t3-task-vms')
        with self.assertRaises(ProofFailure):
            Rules([]).legacy_rule(COPY)

    def test_the_three_readers_agree_on_every_state_of_a_shaped_clone(self):
        lane = Lane()
        lane.work_shapes(['owned'])

        states = lane.records['work-read-shapes']['states']
        self.assertEqual([row['state'] for row in states], ['clean', 'dirty', 'clean again'])
        self.assertEqual([row['reads']['owned']['composed']['answer']['state'] for row in states], ['clean', 'dirty', 'clean'])
        self.assertEqual(states[0]['reads']['owned']['ssh']['actions'], [])

    def test_a_reader_that_cannot_read_a_foreign_owned_git_fails_the_case(self):
        lane = Lane(disagree='composed')

        with self.assertRaisesRegex(ProofFailure, 'owned clean: the readers disagree'):
            lane.work_shapes(['owned'])
        self.assertIn('owned-shape-disagreement', lane.records)

    def test_a_read_that_leaves_a_foreign_file_in_git_fails_the_case(self):
        with self.assertRaisesRegex(ProofFailure, 'a read changed a shaped clone'):
            Lane(changes=True).work_shapes(['owned'])


if __name__ == '__main__':
    unittest.main()

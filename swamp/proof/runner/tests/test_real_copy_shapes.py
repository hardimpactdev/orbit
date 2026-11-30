"""CloneLane's real-copy shapes against stand-ins: the legacy task-VM rule built from the clone's T3 rule, the three readers of a
shaped clone, Conn's Remove and its own work read, the hook folder after a removal, and the owned SQLite file's recorded path."""
import sys
import threading
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parents[4] / 'tools/swamp-proof-guest'))
import clone_lifecycle  # noqa: E402
from clone_lifecycle import CloneLane, ProofFailure  # noqa: E402

COPY, SIBLING, NODE, OPERATION = 7, 8, 2, 90
T3 = "ufw route allow in on orbit out on orbitinst0 to 10.253.0.7 port 3773 proto tcp comment 'orbit:instance-7-t3'"
ON_NODE = '/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_instance-7/rootfs/srv/workspace'


def answer(state):
    return {'instance_id': COPY, 'state': state, 'reason': None, 'read_at': 'now', 'duration_ms': 5, 'head': 'main', 'uncommitted': 0}


class Rules(CloneLane):
    def __init__(self, lines):
        self.node, self.lines = 'app-dev', lines

    def guest(self, node, *argv, stdin=None, timeout=45):
        return '\n'.join(self.lines)


class Lane(CloneLane):
    """Conn answers by the reader the Node reports and the workspace's phase; the bus records the orders each reader sends. A Conn
    destroy POST sends the read `post_read` names; the removal then succeeds on the engine."""

    def __init__(self, disagree=None, changes=None, post_read='instance.work_read', post_state='clean', markers=(), folder='readable',
                 read_of=COPY, features=CloneLane.GIT_FEATURES):
        self.node, self.prefix = 'app-dev', 'proof-clones-test'
        shaped = {'git_owner': 'orbit 1000', 'foreign_in_git': [], 'hook_markers': []}
        self.clones = {'owned': {'instance': COPY, 'shape': {'shape': 'foreign-git', 'state': shaped}},
                       'hooked': {'instance': COPY, 'shape': {'shape': 'hooks', 'state': shaped}}, 'sibling': {'instance': SIBLING}}
        self.node_id, self.bus, self.bus_lock, self.records = NODE, [], threading.Lock(), {}
        self.conn_before, self.via, self.phase, self.disagree, self.changes, self.reads = None, None, 'clean', disagree, changes, 0
        self.capability = self.composed_state = None
        self.post_read, self.post_state, self.markers, self.removed, self.guests, self.rows = post_read, post_state, list(markers), False, [], []
        self.folder, self.read_of, self.features, self.puts, self.restarts = folder, read_of, list(features), [], []

    def api(self, method, path, body=None, key=None):
        return 200, {'conn': True}, {}

    def watch_reads(self):
        self.bus = []

    def stop_watch(self):
        pass

    def record(self, name, data):
        self.records[name] = data

    def switch_reader(self, via):
        self.via = via

    def put(self, node, path, content):
        self.puts.append((node, path, content))
        self.via = 'composed'

    def systemctl(self, node, *args):
        self.restarts.append(args)
        return ''

    def helper(self, *args):
        """The executor's capability report after the switch wrote the composed families with the removal's."""
        return {'actions': [*self.COMPOSED, *self.REMOVAL_ALSO], 'features': self.features}

    def set_capability(self, enabled):
        self.via = 'work_read'
        return {'actions': ['instance.work_read']}

    def shape_state(self, instance):
        return {'git_owner': 'orbit 1000', 'foreign_in_git': ['root index'] if self.changes and self.reads else [], 'hook_markers': []}

    def reachable(self, instance):
        return True

    def resources(self, instance):
        return {'incus': [] if self.removed and instance == COPY else ['Running']}

    def runtime(self, instance):
        return None if self.removed else {'status': 'active'}

    def workspace(self, instance, script):
        self.phase = 'dirty' if 'orbit-proof-untracked' in script and 'rm ' not in script else 'clean'

    def order(self, action, state=None):
        # A git read targets the Node and names the container it reads; `instance.work_read` targets the Instance.
        target = str(self.read_of) if action == 'instance.work_read' else str(NODE)
        at = f'instance-{self.read_of}' if action.startswith('git.') else None
        with self.bus_lock:
            send = len(self.bus) + 1
            self.bus.append({'event': 'order', 'send': send, 'target': target, 'action': action, 'at': at, 'at_ms': int(time.time() * 1000)})
            self.bus.append({'event': 'reply', 'send': send, 'status': 'output', 'state': state, 'at_ms': int(time.time() * 1000)})

    def conn(self, method, path, body=None, key=None):
        time.sleep(0.003)
        if method == 'POST':
            for action in ([self.post_read] if isinstance(self.post_read, str) else self.post_read or []):
                self.order(action, self.post_state if action == 'instance.work_read' else None)
            time.sleep(0.003)
            if self.post_state != 'clean':
                return 409, None, {'code': 'instance.unsaved_work'}, 9
            self.removed = True
            return 202, {'id': OPERATION}, {}, 9
        composed = self.post_read if isinstance(self.post_read, list) else ['git.worktree.read', 'incus.instance.read']
        for action in {'composed': composed, 'work_read': ['instance.work_read'], 'ssh': []}[self.via]:
            self.order(action)
        time.sleep(0.003)
        self.reads += 1
        state = 'unknown' if self.via == self.disagree and self.phase == 'clean' else self.phase
        return 200, {**answer(state), 'reason': 'not_a_repository' if state == 'unknown' else None}, {}, 9

    def terminal(self, operation, expect='succeeded', seconds=140):
        return {'status': 'succeeded', 'result': {'removed': True}}

    def db(self, sql):
        self.rows.append(sql)
        if 'swamp_run_id' in sql:
            return [{'run': f'engine-{OPERATION}'}]
        if 'checkout_path' in sql:
            return [{'checkout_path': ON_NODE}]
        return [{'id': 31}] if 'SELECT id' in sql else []

    def operation(self, operation, via):
        return {'id': operation, 'via': via}

    def removal(self, operation):
        return {'removal_status': 'completed'}

    def hook_markers(self, instance):
        return self.markers

    def guest(self, node, *argv, stdin=None, timeout=45):
        self.guests.append(argv)
        if argv[0] == 'sh' and 'test -d' in argv[2]:
            return '\n'.join([self.folder, *(self.markers if self.folder == 'readable' else [])])
        return 'proof hook ran' if argv[0] == 'cat' else ''

    def node_has(self, path):
        return path.startswith(ON_NODE + '/')


class RealCopyShapesTest(unittest.TestCase):
    def setUp(self):
        self.grace = clone_lifecycle.WORK_REPLY_GRACE
        clone_lifecycle.WORK_REPLY_GRACE = 0

    def tearDown(self):
        clone_lifecycle.WORK_REPLY_GRACE = self.grace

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

    def test_the_conn_destroy_counts_only_after_its_own_clean_read(self):
        lane = Lane()
        lane.conn_destroy('hooked', 'sibling')

        receipt = lane.records['hooked-conn-destroy']
        self.assertEqual((receipt['read']['reader'], receipt['read']['reply_states'], receipt['read']['answer'], receipt['via']),
                         ('work_read', ['clean'], 'clean', 'engine'))
        self.assertEqual(lane.records['hooked-hooks-after-removal']['markers'], [])

    def test_the_composed_conn_destroy_runs_the_real_switch_and_is_read_by_the_composed_reader(self):
        lane = Lane(post_read='git.worktree.read')
        lane.conn_destroy('owned', 'sibling', reader='composed')

        self.assertEqual(lane.records['owned-conn-destroy']['read']['reader'], 'composed')
        self.assertEqual(lane.puts, [('app-dev', '/etc/orbit/executor/enabled', CloneLane.COMPOSED_FAMILIES + 'firewall\n' + CloneLane.FAMILIES)])
        self.assertIn(('restart', clone_lifecycle.EXECUTOR_UNIT), lane.restarts)
        self.assertEqual(lane.records['owned-conn-destroy']['advertisement']['features'], list(CloneLane.GIT_FEATURES))

    def test_the_removal_switch_waits_for_every_git_feature(self):
        wait = clone_lifecycle.wait_for
        clone_lifecycle.wait_for = lambda read, message, seconds, interval=0.25: wait(read, message, 0.05, 0.01)
        try:
            with self.assertRaisesRegex(ProofFailure, 'did not advertise the composed read with the removal primitives'):
                Lane(features=CloneLane.GIT_FEATURES[:1]).set_composed_removal()
        finally:
            clone_lifecycle.wait_for = wait

    def test_a_file_read_alone_is_no_fresh_read_of_the_target(self):
        with self.assertRaisesRegex(ProofFailure, 'did not send its own answered work read by the composed reader'):
            Lane(post_read=['file.read']).conn_destroy('owned', 'sibling', reader='composed')
        with self.assertRaisesRegex(ProofFailure, 'owned clean: the composed read sent'):
            Lane(post_read=['file.read', 'incus.instance.read']).work_shapes(['owned'])

    def test_a_read_of_another_clone_is_no_fresh_read_of_the_target(self):
        with self.assertRaisesRegex(ProofFailure, 'did not send its own answered work read by the composed reader'):
            Lane(post_read='git.worktree.read', read_of=SIBLING).conn_destroy('owned', 'sibling', reader='composed')
        with self.assertRaisesRegex(ProofFailure, 'did not send its own answered work read by the default reader'):
            Lane(read_of=SIBLING).conn_destroy('owned', 'sibling')
        with self.assertRaisesRegex(ProofFailure, 'owned clean: the composed read sent'):
            Lane(read_of=SIBLING).work_shapes(['owned'])

        with self.assertRaisesRegex(ProofFailure, 'did not send its own answered work read by the composed reader'):
            Lane(post_read='instance.work_read').conn_destroy('owned', 'sibling', reader='composed')

    def test_a_conn_destroy_without_its_own_read_fails_before_the_removal_counts(self):
        lane = Lane(post_read=None)

        with self.assertRaisesRegex(ProofFailure, 'did not send its own answered work read'):
            lane.conn_destroy('owned', 'sibling')
        self.assertNotIn('owned-conn-destroy', lane.records)

    def test_a_hook_marker_left_on_the_node_after_the_removal_fails_the_case(self):
        lane = Lane(markers=['orbit-proof-hook-ran'])

        with self.assertRaisesRegex(ProofFailure, 'a hook ran for hooked through its removal'):
            lane.conn_destroy('hooked', 'sibling')
        self.assertEqual(lane.records['hooked-hooks-after-removal']['content'], 'proof hook ran')

    def test_a_hook_folder_gone_or_unreadable_after_the_removal_fails_the_case(self):
        for folder in ('missing', 'unreadable'):
            lane = Lane(folder=folder)
            with self.assertRaisesRegex(ProofFailure, f'is {folder} after its removal'):
                lane.conn_destroy('hooked', 'sibling')
            self.assertEqual(lane.records['hooked-hooks-after-removal']['folder_status'], folder)

    def test_the_owned_sqlite_file_is_recorded_beneath_the_node_visible_checkout(self):
        lane = Lane()
        lane.own_database('owned')

        path = ON_NODE + '/database/orbit-proof.sqlite'
        self.assertEqual(lane.clones['owned']['database'], {'connection': 31, 'path': path})
        self.assertTrue(any(f"'{path}'" in sql for sql in lane.rows if sql.lstrip().startswith('INSERT')))


if __name__ == '__main__':
    unittest.main()

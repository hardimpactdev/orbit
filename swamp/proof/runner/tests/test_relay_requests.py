"""Unit tests for the relay proof steps (step_ops/relay_requests.py) and the Station helper (task/station_requests.py).

The steps run against a fake fleet that answers the guest commands from a scripted stream, so a whole case's
transitions run here without a clone: the green shape passes, and the shape the relay produces when it loses the
hidden question's resolution fails at the reconnect transition.
"""
import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

RUNNER_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(RUNNER_DIR))

import registry  # noqa: E402
import runner  # noqa: E402
import steps  # noqa: E402,F401
from step_ops import relay_requests as rr  # noqa: E402

STATION = Path(__file__).resolve().parents[2] / 'task' / 'station_requests.py'
SPEC = importlib.util.spec_from_file_location('station_requests', STATION)
sr = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(sr)

INSTANCE = 42
THREAD = 'thread-1'
RUN = f'run:{THREAD}:1'
Q, A = 'toolu_proof_q', 'toolu_proof_a'
WAIT_Q, WAIT_A = f'{THREAD}:waiting_for_input:{Q}', f'{THREAD}:waiting_for_input:{A}'
CLEAR_Q = f'{THREAD}:input_resolved:{Q}'
GATEWAY_IP = '10.232.2.11'
MARKER = 'FANOUT_CONTAINER=orbit-2d6-proof-x\nFANOUT_BASE=orbit-base\nFANOUT_FROM=orbit-base/base-1\nFANOUT_HOST=beast\n'
SERVER = 'N' + 'A' * 55


def observation(kind, request=None, instance=INSTANCE):
    event = {'input': WAIT_Q, 'approval': WAIT_A}.get(kind) if kind != 'cleared' else f'{THREAD}:input_resolved:{request}'
    if kind in ('input', 'approval') and request is not None:
        event = f'{THREAD}:waiting_for_input:{request}'
    body = {'instance_id': instance, 'event_id': event, 'thread_id': THREAD, 'project_id': 'p', 'delegated': False,
            'occurred_at': '2026-12-17T00:00:00Z', 'initial': False, 'type': kind}
    if kind in ('input', 'approval'):
        body.update(request_id=request, run_id=RUN)
    else:
        body['request_id'] = request
    return body


class Done:
    def __init__(self, stdout='', returncode=0, stderr=''):
        self.stdout, self.returncode, self.stderr = stdout, returncode, stderr


class FakeFleet:
    """Answers the guest commands the relay steps send. `stored` is the stream: (seq, observation) pairs."""

    def __init__(self):
        self.outer_clone = self.incus_project = None
        self.nodes = {'gateway': {'ip': GATEWAY_IP}, 'app-dev': {'ip': '10.232.2.12'}}
        self.gateway_url = f'http://{GATEWAY_IP}:8080'
        self.stored = []
        self.links = True
        self.commands = []
        self.station_open = []

    def store(self, *observations):
        for item in observations:
            self.stored.append((len(self.stored) + 1, item))

    def api(self, request, timeout=60):
        return {'status': 200, 'body': {'data': {'container': 'task-42-abc'}}}

    def sh(self, node, command, timeout=60, stdin_text=None, read=False):
        self.commands.append((node, command))
        if 'server_id' in command:
            return Done(SERVER)
        if 'ORBIT_NATS_URL' in command:
            return Done('nats://127.0.0.1:4222\n' if node == 'gateway' else f'nats://{GATEWAY_IP}:4222\n')
        if 'relay_stream.py check' in command:
            return Done(json.dumps({'server_id': SERVER, 'stream': 'ORBIT_CONN_OBSERVATIONS', 'messages': 0}))
        if 'relay_stream.py read' in command:
            argv = command.split()
            after = int(argv[argv.index('--after-seq') + 1])
            instance = int(argv[argv.index('--instance') + 1]) if '--instance' in argv else None
            records = [{'seq': seq, 'msg_id': None, 'observation': item} for seq, item in self.stored
                       if seq > after and (instance is None or item['instance_id'] == instance)]
            last = max([seq for seq, _ in self.stored if seq > after] or [after])
            return Done(json.dumps({'stream': 'S', 'subject': 's', 'last_seq': last, 'records': records}))
        if 'conn listen' in command:
            return Done('tcp:10.232.2.12:4801\n')
        if command.startswith('ss -Htnp'):
            return Done('ESTAB 0 0 10.232.2.12:5000 10.232.2.12:4801 users:(("orbit-agent",pid=9,fd=12))\n'
                        if self.links else '')
        if command.startswith('ss -Htn -K'):
            self.links = False
            return Done()
        if 'signal=CONT' in command:
            self.links = True
            return Done()
        if 'station_requests.py open' in command:
            return Done(json.dumps({'open': self.station_open}))
        if 'station_requests.py answer' in command:
            self.station_open = [row for row in self.station_open if row['kind'] != 'input']
            return Done(json.dumps({'answered': Q, 'questions': 1}))
        return Done()


class FakeRun:
    def __init__(self, fleet, folder):
        self.fleet, self.names, self.background, self.calls = fleet, {}, [], 0
        self.folder = Path(folder)

    def evidence_text(self, name, text):
        (self.folder / name).write_text(text)


class PureChecks(unittest.TestCase):
    def test_isolation_accepts_the_clone_own_nats(self):
        self.assertEqual(rr.isolation_problems(MARKER, 'orbit-2d6-proof-x', f'http://{GATEWAY_IP}:8080',
                                               '', f'nats://{GATEWAY_IP}:4222', GATEWAY_IP), [])
        self.assertEqual(rr.isolation_problems(MARKER, 'orbit-2d6-proof-x', f'http://{GATEWAY_IP}:8080',
                                               '"nats://127.0.0.1:4222"', f'nats://{GATEWAY_IP}:4222',
                                               GATEWAY_IP), [])

    def test_isolation_refuses_each_unsafe_setup(self):
        good = (MARKER, 'orbit-2d6-proof-x', f'http://{GATEWAY_IP}:8080', '', f'nats://{GATEWAY_IP}:4222', GATEWAY_IP)
        cases = {
            'not inside a fan-out clone': (None,) + good[1:],
            'does not name this clone': (MARKER, 'sabre') + good[2:],
            'private address': good[:2] + ('http://8.8.8.8:8080', '', 'nats://8.8.8.8:4222',
                                                 '8.8.8.8'),
            'runner does not talk': good[:2] + ('http://10.9.9.9:8080',) + good[3:],
            'does not name this clone ': (MARKER.replace('orbit-2d6-proof-x', 'orbit-base'), 'orbit-base') + good[2:],
            'source snapshot': (MARKER.replace('orbit-base/base-1', 'another/base-1'),) + good[1:],
            'proof host': (MARKER.replace('beast', 'sabre'),) + good[1:],
            'Gateway NATS URL ': good[:3] + ('nats://127.0.0.1:4333',) + good[4:],
            'Gateway NATS URL': good[:3] + ('nats://nats.example.net:4222',) + good[4:],
            'Technician NATS URL': good[:4] + ('nats://10.0.0.99:4222', GATEWAY_IP),
            'Technician NATS URL ': good[:4] + (f'tls://{GATEWAY_IP}:4222', GATEWAY_IP),
        }
        for needle, args in cases.items():
            with self.subTest(needle):
                problems = rr.isolation_problems(*args)
                self.assertTrue(any(needle.strip() in problem for problem in problems), problems)

    def test_hub_requests_from_the_workflow_state(self):
        state = {'work': 1, 'step': {'Agent': {'id': 3, 'turn': {'Accepted': {
            'run_id': RUN, 'terminal': False, 'ended': False,
            'requests': [{'id': Q, 'reason': 'agent_question'}, {'id': A, 'reason': 'approval'}]}}}}}
        self.assertEqual(rr.hub_open_requests(json.dumps(state)), {Q: 'input', A: 'approval'})
        with self.assertRaisesRegex(ValueError, 'accepted run'):
            rr.hub_open_requests(json.dumps(state), 'run:other:2')
        pending = {'step': {'Agent': {'turn': {'Pending': {'request_id': 'u', 'event_id': None}}}}}
        with self.assertRaisesRegex(ValueError, '0 accepted turns'):
            rr.hub_open_requests(json.dumps(pending))
        twice = json.loads(json.dumps(state))
        twice['step']['Agent']['turn']['Accepted']['requests'].append({'id': Q, 'reason': 'agent_question'})
        with self.assertRaisesRegex(ValueError, 'twice'):
            rr.hub_open_requests(json.dumps(twice))
        odd = json.loads(json.dumps(state))
        odd['step']['Agent']['turn']['Accepted']['requests'][0]['reason'] = 'turn_failed'
        with self.assertRaisesRegex(ValueError, 'unreadable'):
            rr.hub_open_requests(json.dumps(odd))

    def test_open_map_and_problems(self):
        self.assertEqual(rr.open_map([[Q, 'input'], [A, 'approval']]), {Q: 'input', A: 'approval'})
        self.assertEqual(rr.open_map({Q: 'input'}), {Q: 'input'})
        self.assertEqual(rr.open_map([]), {})
        for bad in ([[Q, 'question']], [[Q, 'input'], [Q, 'approval']], [Q], 'x'):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                rr.open_map(bad)
        self.assertEqual(rr.open_problems('hub', {Q: 'input'}, {Q: 'input'}), [])
        problems = rr.open_problems('hub', {Q: 'input', A: 'input'}, {A: 'approval', 'x': 'input'})
        self.assertEqual(len(problems), 3)
        self.assertTrue(any(f'request {Q} (input) is open but not expected' in p for p in problems))

    def test_station_pair(self):
        rows = [{'thread_id': THREAD, 'request_id': A, 'kind': 'approval', 'run_id': RUN, 'event_id': WAIT_A},
                {'thread_id': THREAD, 'request_id': Q, 'kind': 'input', 'run_id': RUN, 'event_id': WAIT_Q}]
        pair, problems = rr.station_pair(rows)
        self.assertEqual(problems, [])
        self.assertEqual(pair, {'thread': THREAD, 'run': RUN, 'input': Q, 'approval': A, 'first': WAIT_Q,
                                'second': WAIT_A})
        self.assertIn('not one question and one approval', rr.station_pair(rows[:1])[1][0])
        other = [dict(rows[0], run_id='run:other:1'), rows[1]]
        self.assertIn('one thread and run', rr.station_pair(other)[1][0])

    def test_guest_output_parsers(self):
        self.assertEqual(rr.parse_listen('tcp:10.44.0.10:4801\n'), ('10.44.0.10', 4801))
        for bad in ('udp:1.2.3.4:5', 'tcp:host:80', 'tcp:1.2.3.4:0', ''):
            self.assertIsNone(rr.parse_listen(bad))
        lines = ('ESTAB 0 0 a:1 b:2 users:(("orbit-agent",pid=1,fd=3))\n'
                 'ESTAB 0 0 a:1 b:2 users:(("python3",pid=2,fd=3))\n')
        self.assertEqual(len(rr.socket_lines(lines)), 1)
        ids, bad = rr.tap_ids(json.dumps({'observation': {'event_id': WAIT_A}}) + '\nnot json\n')
        self.assertEqual((ids, bad), ([WAIT_A], 1))
        self.assertIsNone(rr.nats_host('nats://user:pw@10.0.0.1:4222'))
        self.assertIsNone(rr.nats_host('tls://10.0.0.1:4222'))


class Scenario(unittest.TestCase):
    """The case's transitions through the real step functions, against the fake fleet."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.fleet = FakeFleet()
        self.run_ = FakeRun(self.fleet, self.tmp.name)
        patches = [mock.patch.object(rr.time, 'sleep', lambda _s: None),
                   mock.patch.object(rr, 'MARKER', mock.Mock(is_file=lambda: True, read_text=lambda: MARKER)),
                   mock.patch.object(rr.socket, 'gethostname', lambda: 'orbit-2d6-proof-x')]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)

    def step(self, name, **args):
        return registry.table()[name].function(self.run_, args)

    def transition(self, name, expect_new, expect_open, **extra):
        args = {'relay': 'relay', 'transition': name, 'expect_new': expect_new, 'expect_open': expect_open,
                'settle_seconds': 0, 'until_seconds': 0}
        if extra.get('instance', True):
            args.update(instance=INSTANCE, thread=THREAD)
        args.update({k: v for k, v in extra.items() if k != 'instance'})
        return self.step('relay_transition', **args)

    def drive(self, relay_resolves):
        self.fleet.store(observation('turn_finished', instance=7))  # another Instance before the guard
        self.assertEqual(self.step('relay_guard', **{'as': 'relay'}), [])
        self.assertEqual(self.transition('filing', [], [], instance=None), [])
        both = [[Q, 'input'], [A, 'approval']]
        # Snapshot order may differ from the actual publication order.
        self.fleet.store(observation('input', Q), observation('approval', A))
        self.fleet.station_open = [
            {'thread_id': THREAD, 'request_id': A, 'kind': 'approval', 'run_id': RUN, 'event_id': WAIT_A},
            {'thread_id': THREAD, 'request_id': Q, 'kind': 'input', 'run_id': RUN, 'event_id': WAIT_Q}]
        self.assertEqual(self.step('station_requests', relay='relay', instance=INSTANCE, **{'as': 'req'}), [])
        self.assertEqual(self.run_.names['req.first'], WAIT_Q)
        self.assertEqual(self.transition('start', [WAIT_Q, WAIT_A], both), [])
        self.assertEqual(self.step('relay_cut', relay='relay', instance=INSTANCE), [])
        self.assertEqual(self.step('station_answer', relay='relay', instance=INSTANCE, thread=THREAD, request=Q), [])
        self.assertEqual(self.step('station_requests', relay='relay', instance=INSTANCE,
                                   expect_open=[[A, 'approval']]), [])
        self.assertEqual(self.transition('offline-answer', [], both), [])
        self.assertEqual(self.step('relay_restore', relay='relay'), [])
        if relay_resolves:
            self.fleet.store(observation('cleared', Q))
        return self.transition('reconnect', [CLEAR_Q], [[A, 'approval']])

    def test_job_refuses_reset_and_wrong_target_before_fleet_setup(self):
        cases = rr.TASK / 'relay-requests.cases.yaml'
        for no_reset, hostname, reason in ((False, 'orbit-2d6-proof-x', '--no-reset'),
                                            (True, 'orbit-base', 'fan-out marker')):
            with self.subTest(no_reset=no_reset), mock.patch.object(rr.socket, 'gethostname', return_value=hostname):
                self.fleet.reset = mock.Mock()
                self.fleet.wait_gateway_ready = mock.Mock()
                self.fleet.api = mock.Mock()
                with self.assertRaisesRegex(runner.spec_module.SpecError, reason):
                    runner.run_job('task:relay-requests', cases, runner.BATCHES, no_reset=no_reset,
                                   evidence=self.tmp.name, fleet=self.fleet)
                self.fleet.reset.assert_not_called()
                self.fleet.wait_gateway_ready.assert_not_called()
                self.fleet.api.assert_not_called()
                self.assertEqual(self.fleet.commands, [])

    def test_wait_from_another_run_is_refused(self):
        self.step('relay_guard', **{'as': 'relay'})
        self.fleet.store(observation('input', Q))
        problems = self.transition('start', [WAIT_Q], [[Q, 'input']], run='run:other:2')
        self.assertTrue(any('did not belong to run' in problem for problem in problems), problems)

    def test_wrong_order_cannot_hide_a_lost_question(self):
        self.step('relay_guard', **{'as': 'relay'})
        self.fleet.store(observation('approval', A), observation('input', Q))
        problems = self.transition('start', [WAIT_Q, WAIT_A], [[Q, 'input'], [A, 'approval']])
        self.assertTrue(any('out of order' in problem for problem in problems), problems)

    def test_guard_rejects_base_and_redirect_before_guest_commands(self):
        with mock.patch.object(rr.socket, 'gethostname', return_value='orbit-base'):
            with self.assertRaisesRegex(steps.Infra, 'does not name'):
                rr.preflight(self.fleet)
        self.fleet.outer_clone = 'some-other-fleet'
        with self.assertRaisesRegex(steps.Infra, 'overrides'):
            rr.preflight(self.fleet)
        self.assertFalse(self.fleet.commands)

    def test_different_nats_server_ids_fail_before_any_write(self):
        original = self.fleet.sh

        def split(node, command, **kwargs):
            self.assertTrue(kwargs['read'])
            if 'server_id' in command and node == 'app-dev':
                return Done('N' + 'B' * 55)
            return original(node, command, **kwargs)
        self.fleet.sh = split
        with self.assertRaisesRegex(steps.Infra, 'different NATS'):
            self.step('relay_guard', **{'as': 'relay'})

    def test_wire_requires_one_resolution_then_one_approval_and_successful_exit(self):
        state = {'tap': ('tap-unit', '/proof/out')}
        for expected, observed, finish in [([CLEAR_Q], [], False), ([CLEAR_Q], [CLEAR_Q, CLEAR_Q], False),
                                           ([CLEAR_Q, WAIT_A], [CLEAR_Q], True),
                                           ([CLEAR_Q, WAIT_A], [CLEAR_Q, WAIT_A], True)]:
            with self.subTest(observed=observed):
                raw = ''.join(json.dumps({'observation': {'event_id': eid}}) + '\n' for eid in observed)
                self.fleet.sh = lambda node, cmd, **kw: Done(raw if cmd.startswith('cat ') else '')
                problems = rr.check_wire(self.run_, state, 'wire', expected, finish)
                self.assertEqual(bool(problems), expected != observed)
        self.fleet.sh = lambda node, cmd, **kw: Done(returncode=2 if '.done' in cmd else 0)
        with self.assertRaisesRegex(steps.Infra, 'failed before done'):
            rr.check_wire(self.run_, state, 'wire', [CLEAR_Q, WAIT_A], True)

    def test_unready_subscription_aborts_before_resuming_the_agent(self):
        self.step('relay_guard', **{'as': 'relay'})
        self.step('relay_cut', relay='relay', instance=INSTANCE)
        state = self.run_.relays['relay']
        state['instance'] = INSTANCE
        original = self.fleet.sh
        self.fleet.sh = lambda node, cmd, **kw: Done(returncode=2) if '.ready' in cmd else original(node, cmd, **kw)
        with self.assertRaisesRegex(steps.Infra, 'failed before ready'):
            self.step('relay_restore', relay='relay')
        self.assertFalse(self.fleet.links)
        state['cut']['resume'].finish()
        self.assertTrue(self.fleet.links)

    def test_green_relay_passes_every_transition_and_the_selftest(self):
        self.assertEqual(self.drive(relay_resolves=True), [])
        self.assertEqual(self.transition('replay', [], [[A, 'approval']]), [])
        self.assertEqual(self.transition('stop', [], [[A, 'approval']]), [])
        self.assertEqual(self.step('relay_selftest', relay='relay', drop=CLEAR_Q, duplicate=WAIT_A), [])
        result = json.loads(max(Path(self.tmp.name).glob('relay-selftest-*.json')).read_text())['results']
        self.assertEqual(result['unchanged'], [])
        self.assertTrue(result['drop'] and result['duplicate'])

    def test_lost_resolution_fails_at_reconnect_naming_the_question(self):
        problems = self.drive(relay_resolves=False)
        self.assertTrue(problems)
        self.assertTrue(all(problem.startswith('reconnect') or 'reconnect' in problem for problem in problems),
                        problems)
        self.assertTrue(any(CLEAR_Q in problem for problem in problems), problems)
        self.assertTrue(any(Q in problem for problem in problems if CLEAR_Q not in problem), problems)
        # The selftest cannot pass on red records either.
        self.assertTrue(self.step('relay_selftest', relay='relay', drop=CLEAR_Q, duplicate=WAIT_A))

    def test_resolution_stored_twice_fails_at_replay(self):
        self.assertEqual(self.drive(relay_resolves=True), [])
        self.fleet.store(observation('cleared', Q))
        self.assertTrue(any('duplicat' in problem for problem in self.transition('replay', [], [[A, 'approval']])))

    def test_an_event_before_the_instance_fails_the_transition(self):
        self.assertEqual(self.step('relay_guard', **{'as': 'relay'}), [])
        self.fleet.store(observation('turn_finished', instance=9))
        self.assertTrue(self.transition('rename', [], [], instance=None))

    def test_cut_refuses_without_a_link_and_cleanup_resumes(self):
        self.assertEqual(self.step('relay_guard', **{'as': 'relay'}), [])
        self.fleet.links = False
        self.assertIn('no link', self.step('relay_cut', relay='relay', instance=INSTANCE)[0])
        self.fleet.links = True
        self.assertEqual(self.step('relay_cut', relay='relay', instance=INSTANCE), [])
        resume = [item for item in self.run_.background if 'signal=CONT' in item.stop_cmd]
        self.assertEqual(len(resume), 1)
        resume[0].finish()
        self.assertTrue(self.fleet.links)

    def test_guard_refuses_foreign_nats_before_installing_anything(self):
        original = self.fleet.sh

        def foreign(node, command, **kwargs):
            if 'ORBIT_NATS_URL' in command and node == 'app-dev':
                return Done('nats://nats.example.net:4222\n')
            return original(node, command, **kwargs)
        self.fleet.sh = foreign
        with self.assertRaisesRegex(steps.Infra, 'Technician NATS URL'):
            self.step('relay_guard', **{'as': 'relay'})
        self.assertFalse(any('cat >' in command for _, command in self.fleet.commands))

    def test_hub_requests_step(self):
        state = {'step': {'Agent': {'turn': {'Accepted': {'run_id': RUN, 'requests': [
            {'id': A, 'reason': 'approval'}]}}}}}
        original = self.fleet.sh
        rows = [[{'state': json.dumps(state)}]]
        self.fleet.sh = lambda node, command, **kw: (Done(json.dumps(rows[0])) if 'task_workflows' in command
                                                     else original(node, command, **kw))
        self.assertEqual(self.step('hub_requests', task=5, expect_open=[[A, 'approval']]), [])
        self.assertTrue(self.step('hub_requests', task=5, expect_open=[[Q, 'input'], [A, 'approval']]))
        rows[0] = []
        self.assertEqual(self.step('hub_requests', task=5, expect_open=[], ended=True), [])
        rows[0] = [{'state': json.dumps(state)}]
        self.assertTrue(self.step('hub_requests', task=5, expect_open=[], ended=True))

    def test_steps_are_registered_for_their_phases(self):
        table = registry.table()
        for name, phases in (('relay_guard', ('setup',)), ('relay_transition', ('setup', 'act', 'expect')),
                             ('relay_selftest', ('expect',)), ('relay_cut', ('act',)), ('relay_restore', ('act',)),
                             ('technician_restart', ('act',)), ('station_requests', ('act', 'expect')),
                             ('station_answer', ('act',)), ('hub_requests', ('expect',))):
            self.assertEqual(table[name].phases, phases)
        self.assertEqual(table['station_requests'].binds({'as': 'req'}),
                         tuple(f'req.{key}' for key in rr.STATION_NAMES))


class StationHelper(unittest.TestCase):
    def test_initial_state_up_to_synchronized(self):
        lines = [
            'event: orbit',
            'data: ' + json.dumps({'type': 'waiting_for_input', 'initial': True, 'threadId': THREAD, 'requestId': A,
                                   'kind': 'approval', 'runId': RUN, 'eventId': WAIT_A}),
            'data: ' + json.dumps({'type': 'turn_started', 'initial': True, 'threadId': THREAD}),
            'data: ' + json.dumps({'type': 'waiting_for_input', 'initial': True, 'threadId': THREAD, 'requestId': Q,
                                   'kind': 'input', 'runId': RUN, 'eventId': WAIT_Q}),
            'data: not json',
            'data: ' + json.dumps({'type': 'synchronized'}),
            'data: ' + json.dumps({'type': 'waiting_for_input', 'initial': False, 'requestId': 'later'}),
        ]
        rows = sr.read_events(iter(lines))
        self.assertEqual([row['request_id'] for row in rows], [A, Q])
        self.assertEqual(rows[0], {'thread_id': THREAD, 'request_id': A, 'kind': 'approval', 'run_id': RUN,
                                   'event_id': WAIT_A})
        with self.assertRaises(sr.Refused):
            sr.read_events(iter(lines[:3]))

    def test_first_answers_and_listen(self):
        questions = [{'id': 'Which?', 'options': [{'label': 'Keep A'}, {'label': 'Keep B'}]}]
        self.assertEqual(sr.first_answers(questions), {'Which?': 'Keep A'})
        for bad in ([], [{'id': 'x', 'options': []}], [{'options': [{'label': 'a'}]}], None):
            with self.subTest(bad=bad), self.assertRaises(sr.Refused):
                sr.first_answers(bad)
        self.assertEqual(sr.parse_listen('tcp:10.0.0.1:4801'), ('10.0.0.1', 4801))
        with self.assertRaises(sr.Refused):
            sr.parse_listen('unix:/x')

    def test_rpc_reply_reads_sse_and_json(self):
        sse = b'event: message\ndata: {"jsonrpc":"2.0","method":"notifications/tools/list_changed"}\n' \
              b'data: {"jsonrpc":"2.0","id":1,"result":{"isError":false}}\n'
        self.assertEqual(sr.rpc_reply('text/event-stream', sse)['result'], {'isError': False})
        self.assertEqual(sr.rpc_reply('application/json', b'{"id":1,"result":{}}')['result'], {})
        with self.assertRaises(sr.Refused):
            sr.rpc_reply('text/event-stream', b'data: {"method":"x"}\n')

    def test_session_token_never_reaches_output(self):
        secret = 'tok-SECRET-123'
        answers = {('auth', 'session', 'list'): '[{"subject":"orbit-proof-relay","sessionId":"s-old"}]',
                   ('auth', 'session', 'issue'): json.dumps({'sessionId': 's-new', 'token': secret})}
        calls = []

        def cli(_project, _container, _instance, args):
            calls.append(list(args))
            return answers.get(tuple(args[:3]), '')
        with mock.patch.object(sr, 'station_cli', cli):
            session = sr.Session('p', 'c', 1)
            self.assertEqual(session.token, secret)
            session.close()
        self.assertIn(['auth', 'session', 'revoke', 's-old'], calls)
        self.assertNotIn(secret, json.dumps(calls))
        self.assertIsNone(session.token)

    def test_cli_refuses_without_printing_on_incus_failure(self):
        failed = subprocess.CompletedProcess([], 1, '', 'Error: not found')
        with mock.patch.object(sr.subprocess, 'run', return_value=failed), \
                mock.patch('sys.stdout') as out, mock.patch('sys.stderr'):
            self.assertEqual(sr.main(['open', '--instance', '1', '--container', 'c']), 2)
        out.write.assert_not_called()


if __name__ == '__main__':
    unittest.main()

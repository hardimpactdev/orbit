"""Offline tests of the Station -> Technician -> Hub event path proof (`swamp/proof/conn/event-path.cases.yaml`).

The checker is proved on a valid recorded event sequence, then on two negative controls that change only the
checker's recorded input: one event dropped, one event duplicated. Nothing here reaches a fleet, a Station or NATS.
"""
import copy
import importlib.util
import json
import shlex
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

RUNNER_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(RUNNER_DIR))

import fleet as fleet_module  # noqa: E402
import registry  # noqa: E402
import runner  # noqa: E402
import spec as spec_module  # noqa: E402
import steps  # noqa: E402
from step_ops import conn_event_path as path  # noqa: E402
from step_ops import nats_observations as reader  # noqa: E402
from step_ops import scripted_model as stub_step  # noqa: E402

CASES = RUNNER_DIR.parent / 'conn' / 'event-path.cases.yaml'
BATCHES = RUNNER_DIR.parent / 'batches.yaml'
SPEC = importlib.util.spec_from_file_location('scripted_model_server', stub_step.SERVER)
model = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(model)

THREAD = 'thread:7f2c'
QUESTION = 'request:claudeAgent:q1'
APPROVAL = 'request:claudeAgent:a1'
EXPECTED = [
    {'id': f'{THREAD}:waiting_for_input:{QUESTION}', 'type': 'input'},
    {'id': f'{THREAD}:waiting_for_input:{APPROVAL}', 'type': 'approval'},
    {'id': f'{THREAD}:input_resolved:{QUESTION}', 'type': 'cleared'},
    {'id': f'{THREAD}:input_resolved:{APPROVAL}', 'type': 'cleared'},
]


def observation(event_id, kind, request_id, instance=41):
    """One observation as the Technician stores it in the stream (`orbit_proto::conn::Observation`)."""
    return {'instance_id': instance, 'event_id': event_id, 'thread_id': THREAD, 'project_id': 'project:1',
            'delegated': False, 'occurred_at': '2026-12-17T10:00:00Z', 'initial': False, 'type': kind,
            'request_id': request_id, 'run_id': None}


def recorded():
    """The valid recorded sequence, read through the stream reader's own summary of each stored observation."""
    stored = [
        observation(EXPECTED[0]['id'], 'input', QUESTION),
        observation('thread:other:waiting_for_input:x', 'input', 'x', instance=99),
        observation(EXPECTED[1]['id'], 'approval', APPROVAL),
        observation(EXPECTED[2]['id'], 'cleared', QUESTION),
        observation(EXPECTED[3]['id'], 'cleared', APPROVAL),
    ]
    found = [reader.summary(document, 41) for document in stored]
    return [{'seq': seq, **event} for seq, event in enumerate(found, 1) if event is not None]


class CheckerTest(unittest.TestCase):
    def test_a_valid_recorded_sequence_passes(self):
        events = recorded()
        self.assertEqual([event['event_id'] for event in events], [item['id'] for item in EXPECTED])
        self.assertEqual(path.check_events(events, EXPECTED), [])

    def test_each_prefix_passes_at_its_own_transition(self):
        events = recorded()
        for size in range(1, len(EXPECTED) + 1):
            self.assertEqual(path.check_events(events[:size], EXPECTED[:size]), [])

    def test_negative_control_one_dropped_event_fails(self):
        events = recorded()
        del events[2]  # the question's resolution, as the base relay lost it
        problems = path.check_events(events, EXPECTED)
        self.assertEqual(problems, [f'dropped event {THREAD}:input_resolved:{QUESTION}'])

    def test_negative_control_one_duplicated_event_fails(self):
        events = recorded()
        events.insert(3, copy.deepcopy(events[2]))
        problems = path.check_events(events, EXPECTED)
        self.assertEqual(problems, [f'duplicated event {THREAD}:input_resolved:{QUESTION}: received 2 times'])

    def test_an_unexpected_mistyped_or_reordered_event_fails(self):
        events = recorded()
        extra = events + [{**events[0], 'event_id': f'{THREAD}:turn_finished:run-1', 'type': 'turn_finished'}]
        self.assertEqual(path.check_events(extra, EXPECTED), [f'unexpected event {THREAD}:turn_finished:run-1'])
        mistyped = copy.deepcopy(events)
        mistyped[1]['type'] = 'input'
        self.assertEqual(path.check_events(mistyped, EXPECTED), [
            f'event {EXPECTED[1]["id"]}: type input, expected approval'])
        swapped = [events[1], events[0], *events[2:]]
        self.assertEqual(len(path.check_events(swapped, EXPECTED)), 1)
        self.assertIn('out of order', path.check_events(swapped, EXPECTED)[0])

    def test_an_event_id_must_name_its_own_kind(self):
        expected = [{'id': f'{THREAD}:input_resolved:{QUESTION}', 'type': 'input'}]
        events = [{'event_id': expected[0]['id'], 'type': 'input'}]
        self.assertEqual(path.check_events(events, expected),
                         [f'event {expected[0]["id"]}: its ID names input_resolved, not a input event'])


class FakeFleet:
    """Answers the stream reader with prepared documents and records every guest command."""

    def __init__(self, documents=(), failing=False):
        self.nodes = {role: {'instance': role, 'name': role, 'ip': ip} for role, ip in path.CLONE_ADDRESSES.items()}
        self.gateway_url = path.GATEWAY_URL
        self.documents = list(documents)
        self.calls = []
        self.failing = failing

    def sh(self, node, command, timeout=60, stdin_text=None, read=False):
        self.calls.append((node, command, stdin_text, read))
        if self.failing:
            return subprocess.CompletedProcess([], 1, '', 'nft: no such table')
        if node == 'gateway' and shlex.split(command)[:3] == ['python3', '-I', '-c']:
            document = self.documents.pop(0) if len(self.documents) > 1 else self.documents[0]
            return subprocess.CompletedProcess([], 0, json.dumps(document), '')
        return subprocess.CompletedProcess([], 0, '', '')


class Run:
    def __init__(self, fleet):
        self.fleet = fleet
        self.names = {}
        self.calls = 0
        self.background = []
        self.evidence = {}

    def evidence_text(self, name, text):
        self.evidence[name] = text


def stream(events):
    return {'stream': 'ORBIT_CONN_OBSERVATIONS', 'first_seq': 1, 'last_seq': len(events), 'events': events}


class ConnEventsStepTest(unittest.TestCase):
    def setUp(self):
        sleep = patch.object(path.time, 'sleep', lambda _: None)
        sleep.start()
        self.addCleanup(sleep.stop)

    def step(self, documents, until=0):
        run = Run(FakeFleet(documents))
        failures = path.conn_events(run, {'instance': 41, 'expect': EXPECTED, 'until_seconds': until})
        return run, failures

    def test_the_step_passes_the_exact_sequence_and_keeps_it_as_evidence(self):
        run, failures = self.step([stream(recorded())])
        self.assertEqual(failures, [])
        evidence = json.loads(run.evidence['conn-events-1.json'])
        self.assertEqual([event['event_id'] for event in evidence['recorded']['events']],
                         [item['id'] for item in EXPECTED])
        reads = [call for call in run.fleet.calls if call[0] == 'gateway']
        self.assertEqual(len(reads), 2)  # matched, then read again after the settle time
        self.assertTrue(all(call[3] for call in reads), 'the stream is read with read=True')

    def test_the_step_fails_a_dropped_event(self):
        events = recorded()
        del events[2]
        _, failures = self.step([stream(events)])
        self.assertEqual(failures, [f'conn_events: dropped event {THREAD}:input_resolved:{QUESTION}'])

    def test_the_step_fails_a_duplicate_that_arrives_while_it_settles(self):
        events = recorded()
        late = events + [copy.deepcopy(events[-1])]
        _, failures = self.step([stream(events), stream(late)])
        self.assertEqual(failures, [f'conn_events: duplicated event {THREAD}:input_resolved:{APPROVAL}: received 2 times'])

    def test_the_step_refuses_an_expected_list_without_ids_and_types(self):
        with self.assertRaises(steps.Infra):
            path.conn_events(Run(FakeFleet([stream([])])), {'instance': 41, 'expect': [{'id': 'x'}]})


class ReaderTest(unittest.TestCase):
    def test_ed25519_matches_rfc_8032_test_1(self):
        seed = bytes.fromhex('9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60')
        public, signature = reader.ed25519(seed, b'')
        self.assertEqual(public.hex(), 'd75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a')
        self.assertEqual(signature.hex(), 'e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b')

    def test_a_user_nkey_is_a_checksummed_u_key(self):
        key = reader.user_nkey(bytes(32))
        self.assertTrue(key.startswith('U') and len(key) == 56)
        self.assertEqual(reader.crc16(b'123456789'), 0x31C3)

    def test_the_gateway_key_is_derived_and_a_bad_seed_refused(self):
        seed = 'base64:' + 'A' * 43 + '='
        self.assertEqual(len(reader.gateway_key(seed)), 32)
        self.assertEqual(reader.gateway_key(seed), reader.gateway_key(seed))
        for bad in ('plain', 'base64:AAAA'):
            with self.assertRaises(SystemExit):
                reader.gateway_key(bad)

    def test_the_reader_refuses_a_nats_that_is_not_the_clone_own(self):
        live = 'ORBIT_NATS_URL=nats://nats.example:4222\nORBIT_AGENT_NATS_URL=nats://10.232.2.11:4222\n'
        with patch.object(reader, 'Nats', side_effect=AssertionError('connected')):
            with self.assertRaises(SystemExit) as refused:
                reader.read(41, live)
        self.assertIn('isolated', str(refused.exception))

    def test_the_stream_name_follows_the_prefix(self):
        self.assertEqual(reader.stream_name('orbit'), 'ORBIT_CONN_OBSERVATIONS')
        self.assertEqual(reader.stream_name('orbit-alt'), 'ORBIT_ALT_CONN_OBSERVATIONS')


class GuardTest(unittest.TestCase):
    MARKER = '# clone\nFANOUT_CONTAINER=orbit-beast-7\nFANOUT_BASE=orbit-base\nFANOUT_FROM=orbit-base/base-1\nFANOUT_HOST=beast\n'

    def test_the_marker_must_name_this_clone_its_base_and_host(self):
        self.assertEqual(path.marker_problems(self.MARKER, 'orbit-beast-7'), [])
        self.assertIn('the fan-out marker does not name this clone', path.marker_problems(self.MARKER, 'other'))
        self.assertEqual(len(path.marker_problems('FANOUT_CONTAINER=orbit-beast-7\n', 'orbit-beast-7')), 2)

    def test_without_a_marker_the_guard_refuses_before_any_guest_command(self):
        fleet = FakeFleet()
        with tempfile.TemporaryDirectory() as folder, patch.object(path, 'MARKER', Path(folder) / 'absent'):
            with self.assertRaises(steps.Infra):
                path.event_path_guard(Run(fleet), {})
        self.assertEqual(fleet.calls, [])

    def test_a_foreign_gateway_is_refused_before_any_guest_command(self):
        fleet = FakeFleet()
        fleet.gateway_url = 'http://gateway.example:8080'
        with tempfile.NamedTemporaryFile('w') as marker:
            marker.write(self.MARKER)
            marker.flush()
            with patch.object(path, 'MARKER', Path(marker.name)), \
                    patch.object(path.socket, 'gethostname', return_value='orbit-beast-7'):
                with self.assertRaises(steps.Infra) as refused:
                    path.event_path_guard(Run(fleet), {})
        self.assertIn('Gateway URL', str(refused.exception))
        self.assertEqual(fleet.calls, [])


class StationAndCutTest(unittest.TestCase):
    def test_a_station_call_runs_as_agent_in_the_copy_and_carries_no_token(self):
        command, stdin = path.station_command(41, {'station': path.STATION, 'base_dir': '/home/agent/.conn/instance-41',
                                                   'tool': 'conn_thread_interrupt', 'arguments': {'threadId': THREAD}})
        words = shlex.split(command)
        self.assertEqual(words[:4], ['incus', 'exec', '--project', 'orbit-instances'])
        self.assertIn('instance-41', words)
        self.assertEqual(words[words.index('--user') + 1], '2750')
        self.assertNotIn('token', stdin)
        self.assertEqual(path.redacted({'token': 'x', 'result': {'sessionToken': 'y', 'title': 't'}}),
                         {'token': '[redacted]', 'result': {'sessionToken': '[redacted]', 'title': 't'}})

    def test_a_cut_registers_its_restore_first_and_cleanup_restores_it(self):
        fleet = FakeFleet(failing=True)
        run = Run(fleet)
        failures = path.relay_cut(run, {'instance': 41, 'cut': True})
        self.assertTrue(failures and 'cut exited 1' in failures[0])
        self.assertEqual(len(run.background), 1)
        fleet.failing = False
        steps.cleanup(run)
        self.assertEqual(fleet.calls[-1][1], path.RESTORE)
        self.assertEqual(path.relay_cut(run, {'instance': 41, 'cut': False}), ['relay_cut app-dev: the relay is not cut'])

    def test_a_restore_ends_the_cut_once(self):
        run = Run(FakeFleet())
        self.assertEqual(path.relay_cut(run, {'instance': 41, 'cut': True}), [])
        self.assertEqual(path.relay_cut(run, {'instance': 41, 'cut': False}), [])
        steps.cleanup(run)
        restores = [call for call in run.fleet.calls if call[1] == path.RESTORE]
        self.assertEqual(len(restores), 1)


class ScriptedAskTest(unittest.TestCase):
    RULE = {'id': 'ask', 'when': 'PROOF-ASK',
            'ask': {'question': 'Proceed?', 'options': ['Yes', 'No'], 'approve': 'ls -la /srv/workspace'}}

    def test_an_ask_rule_answers_with_a_question_and_a_shell_call_at_once(self):
        body = {'tools': [{'name': 'Bash'}, {'name': 'AskUserQuestion'}],
                'messages': [{'role': 'user', 'content': [{'type': 'text', 'text': 'PROOF-ASK please'}]}]}
        kind, tool, call = model.decide(body, [self.RULE])
        self.assertEqual((kind, tool, call['rule']), ('ask', 'Bash', 'ask'))
        reply = model.message(body, kind, tool, call)
        self.assertEqual(reply['stop_reason'], 'tool_use')
        self.assertEqual([block['name'] for block in reply['content']], ['AskUserQuestion', 'Bash'])
        self.assertEqual(reply['content'][0]['input']['questions'][0]['question'], 'Proceed?')
        self.assertEqual(reply['content'][1]['input']['command'], 'ls -la /srv/workspace')

    def test_without_the_question_tool_the_rule_answers_text(self):
        body = {'tools': [{'name': 'Bash'}],
                'messages': [{'role': 'user', 'content': [{'type': 'text', 'text': 'PROOF-ASK'}]}]}
        self.assertEqual(model.decide(body, [self.RULE])[0], 'text')

    def test_the_stub_step_checks_ask_rules(self):
        self.assertEqual(stub_step.rule_problems([self.RULE]), [])
        bad = {**self.RULE, 'ask': {'question': 'Q', 'options': ['Yes'], 'approve': 'a\nb'}}
        self.assertEqual(len(stub_step.rule_problems([bad])), 2)
        self.assertEqual(len(stub_step.rule_problems([{**self.RULE, 'run': 'x'}])), 1)


class DefinitionTest(unittest.TestCase):
    def test_the_case_loads_and_registers_its_steps(self):
        loaded = spec_module.load(CASES, BATCHES)
        self.assertEqual(loaded.command, 'conn:event-path')
        self.assertEqual([case.id for case in loaded.cases], ['station-technician-hub-event-path'])
        case = loaded.cases[0]
        self.assertEqual(case.setup[0].name, 'event_path_guard')
        self.assertTrue(case.fails_on_base)
        names = [step.name for stage in case.stages for step in stage.act + stage.expect]
        self.assertEqual(names.count('conn_events'), 6)
        self.assertEqual([step.name for step in case.stages[2].act][0], 'relay_cut')
        table = registry.table()
        for name in ('event_path_guard', 'conn_station', 'relay_cut', 'conn_events'):
            self.assertIn(name, table)
        self.assertIn('conn:event-path', runner.OPERATION_PROOF_ALIASES)

    def test_the_case_never_names_a_real_model_or_a_live_address(self):
        text = CASES.read_text()
        self.assertIn('model_stub', text)
        self.assertNotIn('ORBIT_PROOF_GATEWAY_URL:', text)
        for line in text.splitlines():
            if 'http' in line and not line.lstrip().startswith('#'):
                self.assertNotRegex(line, r'https?://(?!\$\{)')


if __name__ == '__main__':
    unittest.main()

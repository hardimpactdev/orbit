"""What the Conn event proof rests on: the reader of the broker's stream, the call into a Conn Server and the scripted ask."""
import base64
import json
import unittest
from unittest.mock import patch

from fixtures import FOLDER, load

model = load('scripted_model')
reader = load('nats_observations')
session = load('conn_session')

THREAD, QUESTION, APPROVAL = 'thread:7f2c', 'request:claudeAgent:q1', 'request:claudeAgent:a1'


def observation(kind, request, type_, instance=41):
    """One observation as the Agent stores it in the stream (`orbit_proto::conn::Observation`)."""
    return {'instance_id': instance, 'event_id': f'{THREAD}:{kind}:{request}', 'thread_id': THREAD, 'project_id': 'project:1',
            'delegated': False, 'occurred_at': '2026-12-17T10:00:00Z', 'initial': False, 'type': type_, 'request_id': request, 'run_id': None}


class FakeNats:
    """Answers the JetStream API from a list of stored messages. A hole in it is a deleted message."""

    def __init__(self, stored, name='ORBIT_CONN_OBSERVATIONS'):
        self.stored = stored
        self.name = name
        self.asked = []

    def request(self, subject, payload):
        self.asked.append(subject)
        if subject.startswith('$JS.API.STREAM.INFO.'):
            if not subject.endswith(self.name):
                return {'error': {'code': 404, 'description': 'stream not found'}}
            return {'state': {'first_seq': 1, 'last_seq': len(self.stored)}}
        if subject.startswith('$JS.API.STREAM.MSG.GET.'):
            message = self.stored[payload['seq'] - 1]
            return {'message': message} if message else {'error': {'code': 404}}
        return {}


def stored(document):
    return {'data': base64.b64encode(json.dumps(document).encode()).decode()}


class ReaderTest(unittest.TestCase):
    def test_it_lists_one_instances_events_in_order_and_nothing_else_of_them(self):
        nats = FakeNats([
            stored(observation('waiting_for_input', QUESTION, 'input')), stored(observation('waiting_for_input', 'x', 'input', instance=99)),
            None, {'data': base64.b64encode(b'not json').decode()}, stored(observation('waiting_for_input', APPROVAL, 'approval')),
        ])
        found = reader.observations(nats, 'orbit', 41)
        self.assertEqual([(e['seq'], e['type'], e['request_id']) for e in found['events']], [(1, 'input', QUESTION), (5, 'approval', APPROVAL)])
        self.assertEqual(set(found['events'][0]), {'seq', *reader.FIELDS})
        self.assertEqual({subject.split('.')[3] for subject in nats.asked}, {'INFO', 'MSG'})
        self.assertEqual(reader.observations(nats, 'other', 41)['events'], [])

    def test_a_key_is_derived_checksummed_and_never_from_a_bad_seed(self):
        key = reader.user_nkey(bytes(32))
        self.assertTrue(key.startswith('U') and len(key) == 56)
        self.assertEqual(reader.crc16(b'123456789'), 0x31C3)
        self.assertEqual(len(reader.gateway_key('base64:' + 'A' * 43 + '=')), 32)
        for bad in ('plain', 'base64:AAAA'):
            with self.assertRaises(SystemExit):
                reader.gateway_key(bad)
        self.assertEqual(reader.stream_name('orbit-alt'), 'ORBIT_ALT_CONN_OBSERVATIONS')

    def test_a_bucket_lists_its_live_keys_and_a_drift_names_both_changes(self):
        def entry(key, deleted=False):
            headers = b'NATS/1.0\r\nKV-Operation: PURGE\r\n\r\n' if deleted else b'NATS/1.0\r\nOrbit-Registry-Revision: 2\r\n\r\n'
            return {'subject': f'$KV.orbit_apps.{key}', 'hdrs': base64.b64encode(headers).decode()}

        nats = FakeNats([entry('b'), entry('gone', deleted=True), {'subject': '$KV.orbit_apps.a'}], 'KV_orbit_apps')
        self.assertEqual(reader.keys(nats, 'orbit_apps'), ['a', 'b'])
        reader.drift(nats, 'orbit_apps', 'a', 'orphan')
        self.assertIn('$JS.API.STREAM.PURGE.KV_orbit_apps', nats.asked)
        self.assertIn('$KV.orbit_apps.orphan', nats.asked)

    def test_a_command_with_the_wrong_number_of_arguments_dials_nobody(self):
        with patch.object(reader, 'connect', side_effect=AssertionError('dialed')):
            for argv in ([], ['store', 'x'], ['drift', 'apps', 'lost'], ['keys'], ['unknown']):
                with self.assertRaisesRegex(SystemExit, 'usage'):
                    reader.main(argv)


class SessionTest(unittest.TestCase):
    PROJECTION = {'thread': {'title': 't', 'status': 'running', 'orbitProject': {'id': 1, 'slug': 's'}, 'token': 'hidden'},
                  'runtimeRequests': [{'id': 'q', 'kind': 'user_input', 'status': 'pending', 'body': 'x'},
                                      {'id': 'a', 'kind': 'command', 'status': 'pending'}, {'id': 'old', 'kind': 'user_input', 'status': 'resolved'}]}

    def test_a_thread_names_the_one_question_and_the_one_approval(self):
        found = session.summary(self.PROJECTION)
        self.assertEqual((found['pending_question'], found['pending_approval'], found['orbit_project']['slug']), ('q', 'a', 's'))
        self.assertNotIn('hidden', json.dumps(found))
        twice = {**self.PROJECTION, 'runtimeRequests': self.PROJECTION['runtimeRequests'] * 2}
        self.assertIsNone(session.summary(twice)['pending_question'])

    def test_the_session_is_revoked_even_when_the_call_fails_and_its_token_is_not_printed(self):
        ran = []

        def cli(_base, *args):
            ran.append(args[:3])
            return json.dumps({'token': 'secret-token', 'sessionId': 'sid'}) if args[2] == 'issue' else ''

        with patch.object(session, 'cli', cli):
            with patch.object(session, 'http', return_value=({}, json.dumps({'projection': self.PROJECTION}))):
                self.assertNotIn('secret-token', json.dumps(session.main({'base_dir': '/x', 'thread': 't'})))
            with patch.object(session, 'http', side_effect=OSError('refused')), self.assertRaises(OSError):
                session.main({'base_dir': '/x', 'thread': 't'})
        self.assertEqual(ran, [('auth', 'session', 'issue'), ('auth', 'session', 'revoke')] * 2)

    def test_an_answer_is_found_in_json_and_in_an_event_stream(self):
        answer = {'jsonrpc': '2.0', 'id': 1, 'result': {'structuredContent': {'n': 1}}}
        self.assertEqual(session.answer(json.dumps(answer)), answer)
        self.assertEqual(session.answer('event: message\ndata: {"method": "ping"}\n\ndata: ' + json.dumps(answer) + '\n'), answer)


class AskTest(unittest.TestCase):
    RULE = json.loads((FOLDER / 'scripted_rules.json').read_text())['event-path'][0]

    def body(self, *tools):
        return {'tools': [{'name': tool} for tool in tools], 'messages': [{'role': 'user', 'content': [{'type': 'text', 'text': 'PROOF-ASK please'}]}]}

    def test_one_message_asks_a_question_and_runs_the_command_to_approve(self):
        body = self.body('Bash', 'AskUserQuestion')
        kind, tool, call = model.decide(body, [self.RULE])
        self.assertEqual((kind, tool, call['rule']), ('ask', 'Bash', 'ask'))
        reply = model.message(body, kind, tool, call)
        self.assertEqual((reply['stop_reason'], [block['name'] for block in reply['content']]), ('tool_use', ['AskUserQuestion', 'Bash']))
        self.assertEqual(reply['content'][0]['input']['questions'][0]['question'], 'Proceed with the event path proof?')
        self.assertEqual(reply['content'][1]['input']['command'], 'ls -la /srv/workspace')

    def test_without_the_question_tool_it_answers_text(self):
        self.assertEqual(model.decide(self.body('Bash'), [self.RULE])[0], 'text')

    def test_a_malformed_ask_is_named(self):
        self.assertEqual(model.rule_problems([self.RULE]), [])
        bad = {**self.RULE, 'ask': {'question': 'Q', 'options': ['Yes'], 'approve': 'a\nb'}}
        self.assertEqual(len(model.rule_problems([bad])), 2)
        self.assertEqual(len(model.rule_problems([{**self.RULE, 'run': 'x'}])), 1)


if __name__ == '__main__':
    unittest.main()

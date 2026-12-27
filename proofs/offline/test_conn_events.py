"""What the Conn event proof rests on: the call into a Conn Server and the scripted ask."""
import json
import unittest
from unittest.mock import patch

from fixtures import FOLDER, load

model = load('scripted_model')
session = load('conn_session')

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

"""Unit tests for the scripted model provider of the task, Conn and AI Router proofs, and for the rules they give it."""
import hashlib
import http.client
import importlib.util
import json
import os
import shlex
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.request
from pathlib import Path

FIXTURES = Path(__file__).resolve().parents[1] / 'fixtures'
# What the live proofs give the provider. They read this same file (proofs/lib/models.ts).
RULE_SETS = FIXTURES / 'scripted_rules.json'

sys.dont_write_bytecode = True
SPEC = importlib.util.spec_from_file_location('scripted_model', FIXTURES / 'scripted_model.py')
model = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(model)

RULES = [
    {'id': 'review', 'when': r'Independently review checked commit (?P<commit>[0-9a-f]{40})',
     'run': 'review {{commit}} {{HANDOFF_ID}}'},
    {'id': 'edit-b', 'when': 'PROOF-EDIT-B', 'run': 'edit b {{HANDOFF_ID}}'},
    {'id': 'edit-a', 'when': 'PROOF-EDIT-A', 'run': 'edit a {{HANDOFF_ID}}'},
]
TOOLS = [{'name': 'Read'}, {'name': 'Bash'}]
REVIEW_TOOLS = [{'name': 'mcp__conn__orbit_review_read'}, {'name': 'mcp__conn__orbit_review_receipt'}]


FIRST = '11111111-1111-4111-8111-111111111111'
SECOND = '22222222-2222-4222-8222-222222222222'
REVIEW_ID = '33333333-3333-4333-8333-333333333333'


def relayed(text, handoff=FIRST):
    """The role prompt or follow-up and the dispatch's own handoff."""
    if 'PROOF-EDIT-B' not in text and not text.startswith('Your turn ended'):
        role = 'review' if 'Independently review' in text else 'delivery'
        rules = f'- Write a {role} receipt.\n'
        text += f'\n\nProject policy v1 (sha256:{hashlib.sha256(rules.encode()).hexdigest()})\n{rules}'
    action = 'Use orbit_review_read and orbit_review_receipt.' if 'Independently review' in text else (
        f'~/.orbit/orbit-receipt {handoff}')
    return f'{text}\n\nReceipt handoff ID: {handoff}\n{action}'


def user(*texts):
    return {'role': 'user', 'content': [{'type': 'text', 'text': text} for text in texts]}


REMINDER = '<system-reminder>\nContext the agent adds; it names no rule. PROOF-EDIT-X\n</system-reminder>'


def context():
    """A contextual message as the agent sends it beside a prompt."""
    return user(REMINDER, '<system-reminder>More context.</system-reminder>')


def done():
    return {'role': 'assistant', 'content': [{'type': 'text', 'text': 'Done.'}]}


def tool_use(tool_id):
    return {'role': 'assistant', 'content': [{'type': 'tool_use', 'id': tool_id, 'name': 'Bash', 'input': {}}]}


def tool_result(tool_id, error=False):
    return {'role': 'user', 'content': [{'type': 'tool_result', 'tool_use_id': tool_id, 'content': 'ok',
                                         'is_error': error}]}


class DecideTest(unittest.TestCase):
    def test_first_prompt_runs_its_rule_with_the_first_handoff(self):
        body = {'tools': TOOLS, 'messages': [user(relayed('Task brief PROOF-EDIT-A'))]}
        self.assertEqual(model.decide(body, RULES),
                         ('tool', 'Bash', {'command': model.strict(f'edit a {FIRST}'), 'rule': 'edit-a'}))

    def test_every_call_runs_in_its_own_strict_bash(self):
        _, _, call = model.decide({'tools': TOOLS, 'messages': [user(relayed('PROOF-EDIT-A'))]}, RULES)
        self.assertEqual(shlex.split(call['command']),
                         ['bash', '-eu', '-o', 'pipefail', '-c', f'edit a {FIRST}'])

    def test_first_turn_and_reviewer_shapes_skip_contextual_messages(self):
        commit = 'c' * 40
        review = relayed(f'Independently review checked commit {commit}. Task: PROOF-EDIT-A', handoff=REVIEW_ID)
        shapes = {
            'first turn, reminder after': ([user(relayed('PROOF-EDIT-A')), context()], 'edit-a', f'edit a {FIRST}'),
            'first turn, system message after': ([user(relayed('PROOF-EDIT-A')),
                                                  {'role': 'system', 'content': 'Context.'}],
                                                 'edit-a', f'edit a {FIRST}'),
            'first turn, reminder before and inside': ([context(), user(REMINDER, relayed('PROOF-EDIT-A'))],
                                                       'edit-a', f'edit a {FIRST}'),
            'reviewer': ([user(review), context()], 'review', f'review {commit} {REVIEW_ID}'),
        }
        for name, (messages, rule, script) in shapes.items():
            with self.subTest(name):
                self.assertEqual(model.decide({'tools': TOOLS, 'messages': messages}, RULES),
                                 ('tool', 'Bash', {'command': model.strict(script), 'rule': rule}))

    def test_resumed_turn_b_with_context_takes_the_second_handoff_and_closes_once(self):
        history = [user(relayed('PROOF-EDIT-A')), context(), tool_use('toolu_proof_1'), tool_result('toolu_proof_1'),
                   context(), done()]
        turn_b = history + [context(), user(relayed('PROOF-EDIT-B beside A', SECOND)), context()]
        kind, _, call = model.decide({'tools': TOOLS, 'messages': turn_b}, RULES)
        self.assertEqual((kind, call), ('tool', {'command': model.strict(f'edit b {SECOND}'), 'rule': 'edit-b'}))
        closed = turn_b + [tool_use('toolu_proof_2'), tool_result('toolu_proof_2'), context()]
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': closed}, RULES), ('text', 'Done.', None))
        answered = closed + [done(), context()]
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': answered}, RULES), ('text', 'OK.', None))
        # A context-only request after the first turn never replays edit A.
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': history + [context()]}, RULES),
                         ('text', 'OK.', None))

    def test_a_value_that_is_not_plain_gets_no_call(self):
        for handoff in ("t'1", 't$(x)', 't`x`', f"{FIRST}\nReceipt handoff ID: {SECOND}"):
            with self.subTest(handoff):
                body = {'tools': TOOLS, 'messages': [user(relayed('PROOF-EDIT-A', handoff=handoff))]}
                self.assertEqual(model.decide(body, RULES)[0], 'text')

    def test_follow_up_uses_its_own_handoff(self):
        messages = [user(relayed('PROOF-EDIT-A')), tool_use('toolu_proof_1'), tool_result('toolu_proof_1'),
                    {'role': 'assistant', 'content': [{'type': 'text', 'text': 'Done.'}]},
                    user('<system-reminder>not a relayed prompt</system-reminder>'),
                    user(relayed('PROOF-EDIT-B beside A', SECOND))]
        kind, tool, call = model.decide({'tools': TOOLS, 'messages': messages}, RULES)
        self.assertEqual((kind, call['rule'], call['command']),
                         ('tool', 'edit-b', model.strict(f'edit b {SECOND}')))

    def test_first_matching_rule_wins_and_named_groups_fill_in(self):
        commit = 'a' * 40
        prompt = relayed(f'Independently review checked commit {commit}. Task: PROOF-EDIT-A', handoff=REVIEW_ID)
        _, _, call = model.decide({'tools': TOOLS, 'messages': [user(prompt)]}, RULES)
        self.assertEqual(call, {'command': model.strict(f'review {commit} {REVIEW_ID}'), 'rule': 'review'})

    def test_a_tool_result_closes_the_turn_and_a_resumed_conversation_never_replays(self):
        messages = [user(relayed('PROOF-EDIT-A')), tool_use('toolu_proof_1'), tool_result('toolu_proof_1')]
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': messages}, RULES), ('text', 'Done.', None))
        failed = messages[:2] + [tool_result('toolu_proof_1', error=True)]
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': failed}, RULES)[1], 'The proof edit failed.')
        answered = messages + [{'role': 'assistant', 'content': [{'type': 'text', 'text': 'Done.'}]}]
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': answered}, RULES), ('text', 'OK.', None))

    def test_unscripted_requests_end_with_text(self):
        nudge = relayed('Your turn ended without a valid delivery receipt.')
        for body in ({'tools': TOOLS, 'messages': [user(nudge)]},
                     {'messages': [user(relayed('PROOF-EDIT-A'))]},
                     {'tools': TOOLS, 'messages': []}):
            self.assertEqual(model.decide(body, RULES)[0], 'text')

    def test_a_rule_without_a_handoff_writes_no_receipt(self):
        kind, text, _ = model.decide({'tools': TOOLS, 'messages': [user('PROOF-EDIT-A')]}, RULES)
        self.assertEqual((kind, text), ('text', 'Expected one receipt handoff UUID.'))

    def test_stream_events_carry_the_tool_input(self):
        reply = model.message({'model': 'claude-opus-5-5'}, 'tool', 'Bash', {'command': 'true', 'rule': 'x'})
        names = [name for name, _ in model.events(reply)]
        self.assertEqual(names, ['message_start', 'content_block_start', 'content_block_delta', 'content_block_stop',
                                 'message_delta', 'message_stop'])
        delta = dict(model.events(reply))['content_block_delta']['delta']
        self.assertEqual(json.loads(delta['partial_json'])['command'], 'true')
        self.assertEqual(reply['stop_reason'], 'tool_use')


class ServerTest(unittest.TestCase):
    def test_messages_stream_and_hits_over_http(self):
        server = socketserver.ThreadingTCPServer(('127.0.0.1', 0), model.handler(model.State(RULES)))
        server.daemon_threads = True
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        base = f'http://127.0.0.1:{server.server_address[1]}'
        body = {'model': 'claude-opus-5-5', 'stream': True, 'tools': TOOLS,
                'messages': [user(relayed('PROOF-EDIT-A'))]}
        request = urllib.request.Request(base + '/v1/messages?beta=true', json.dumps(body).encode(),
                                         {'Content-Type': 'application/json'})
        with urllib.request.urlopen(request, timeout=5) as answer:
            self.assertEqual(answer.headers['Content-Type'], 'text/event-stream')
            text = answer.read().decode()
        self.assertIn('event: message_stop', text)
        self.assertIn(FIRST, text)
        with urllib.request.urlopen(base + '/__stub/requests', timeout=5) as answer:
            log = answer.read().decode()
        self.assertIn('"hits": {"edit-a": 1, "edit-b": 0, "review": 0}', log)
        self.assertNotIn('PROOF-EDIT-A', log)

    def test_models_list_the_model_and_effort_of_each_scripted_call(self):
        state = model.State(RULES)
        server = socketserver.ThreadingTCPServer(('127.0.0.1', 0), model.handler(state))
        server.daemon_threads = True
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        base = f'http://127.0.0.1:{server.server_address[1]}'

        def post(body):
            request = urllib.request.Request(base + '/v1/messages', json.dumps(body).encode(),
                                             {'Content-Type': 'application/json'})
            with urllib.request.urlopen(request, timeout=5) as answer:
                answer.read()

        def models():
            with urllib.request.urlopen(base + '/__stub/models', timeout=5) as answer:
                return answer.read().decode()

        self.assertEqual(json.loads(models()), {'calls': []})
        post({'model': 'claude-opus-5-5', 'output_config': {'effort': 'high'}, 'tools': TOOLS,
              'messages': [user(relayed('PROOF-EDIT-A', FIRST))]})
        post({'model': 'claude-sonnet-5-5', 'tools': TOOLS, 'messages': [user(relayed('PROOF-EDIT-B', FIRST))]})
        # A request no rule answers is not a scripted call.
        post({'model': 'claude-haiku-5-5', 'tools': TOOLS, 'messages': [user('a title request')]})
        # A Responses request (the Codex driver) lists its model and `reasoning.effort`.
        request = urllib.request.Request(base + '/v1/responses', json.dumps(
            {'model': 'gpt-proof', 'reasoning': {'effort': 'medium'}}).encode(), {'Content-Type': 'application/json'})
        with urllib.request.urlopen(request, timeout=5) as answer:
            answer.read()
        text = models()
        self.assertEqual(json.loads(text)['calls'], [
            {'effort': 'high', 'model': 'claude-opus-5-5', 'rule': 'edit-a'},
            {'effort': None, 'model': 'claude-sonnet-5-5', 'rule': 'edit-b'},
            {'effort': 'medium', 'model': 'gpt-proof', 'rule': 'responses'},
        ])
        self.assertNotIn('PROOF-EDIT', text)
        with urllib.request.urlopen(base + '/__stub/requests', timeout=5) as answer:
            self.assertNotIn('claude-', answer.read().decode())

    def test_hit_map_needles_are_exact(self):
        state = model.State(RULES)
        server = socketserver.ThreadingTCPServer(('127.0.0.1', 0), model.handler(state))
        server.daemon_threads = True
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        needle = '"hits": {"edit-a": 1, "edit-b": 1, "review": 1}'
        for hits, found in (((10, 1, 1), False), ((1, 11, 1), False), ((1, 1, 10), False), ((1, 1, 0), False),
                            ((1, 1, 1), True)):
            state.hits.update(zip(('edit-a', 'edit-b', 'review'), hits))
            with urllib.request.urlopen(f'http://127.0.0.1:{server.server_address[1]}/__stub/requests',
                                        timeout=5) as answer:
                self.assertEqual(needle in answer.read().decode(), found, hits)


class Loopback:
    """The provider's real handler on a loopback port, spoken to over raw sockets so framing is exact."""

    def __init__(self, test, rules=RULES):
        self.state = model.State(rules)
        server = socketserver.ThreadingTCPServer(('127.0.0.1', 0), model.handler(self.state))
        server.daemon_threads = True
        threading.Thread(target=server.serve_forever, daemon=True).start()
        test.addCleanup(server.server_close)
        test.addCleanup(server.shutdown)
        self.port = server.server_address[1]

    def connect(self):
        sock = socket.create_connection(('127.0.0.1', self.port), timeout=10)
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        return sock

    @staticmethod
    def head(path, headers):
        lines = [f'POST {path} HTTP/1.1', f'Host: proof-model', *(f'{k}: {v}' for k, v in headers)]
        return ('\r\n'.join(lines) + '\r\n\r\n').encode()

    @staticmethod
    def answer(sock):
        response = http.client.HTTPResponse(sock)
        response.begin()
        return response.status, response.getheader('Connection'), response.read().decode()

    def send(self, pieces, sock=None, end=False):
        """Send `pieces` as separate writes with a pause between, so each reaches the handler on its own."""
        own = sock is None
        sock = sock or self.connect()
        try:
            for piece in pieces:
                sock.sendall(piece)
                time.sleep(0.02)
            if end:
                sock.shutdown(socket.SHUT_WR)
            return self.answer(sock)
        finally:
            if own:
                sock.close()

    def hits(self):
        with urllib.request.urlopen(f'http://127.0.0.1:{self.port}/__stub/requests', timeout=5) as answer:
            return json.loads(answer.read())


def chunked(body, path='/v1/messages?beta=true'):
    """`body` in irregular chunks, each piece boundary cutting a size line, data or CRLF."""
    data = json.dumps(body).encode()
    cuts = [0, 1, 7, 200, len(data) // 2, len(data) - 3, len(data)]
    framed = b''
    for index, (start, stop) in enumerate(zip(cuts, cuts[1:])):
        extension = b';proof=1' if index == 2 else b''
        framed += b'%x%s\r\n%s\r\n' % (stop - start, extension, data[start:stop])
    framed += b'0\r\nX-Proof-Trailer: synthetic\r\n\r\n'
    head = Loopback.head(path, [('Content-Type', 'application/json'), ('Transfer-Encoding', 'chunked')])
    stream = head + framed
    marks = sorted({len(head) - 1, len(head) + 1, len(head) + 4, len(head) + 30, len(stream) // 2,
                    len(stream) - 9, len(stream) - 2})
    return [stream[a:b] for a, b in zip([0, *marks], [*marks, len(stream)])]


def sized(body, path='/v1/messages?beta=true'):
    data = json.dumps(body).encode()
    return [Loopback.head(path, [('Content-Type', 'application/json'), ('Content-Length', len(data))]) + data]


def outcome(status, text):
    """What a reply decided, without its random IDs."""
    reply = json.loads(text)
    block = reply['content'][0]
    if block['type'] == 'tool_use':
        return status, reply['stop_reason'], block['name'], block['input']['command']
    return status, reply['stop_reason'], block['text']


COMMIT = 'd' * 40
TURN_A = [user(relayed('Task brief PROOF-EDIT-A')), context()]
AFTER_A = TURN_A + [tool_use('toolu_proof_1'), tool_result('toolu_proof_1'), done()]
TURN_B = AFTER_A + [user(relayed('PROOF-EDIT-B beside A', SECOND)), context()]
RESULT_B = TURN_B + [tool_use('toolu_proof_2'), tool_result('toolu_proof_2'), context()]
REVIEW = [user(relayed(f'Independently review checked commit {COMMIT}. Task: PROOF-EDIT-A', handoff=REVIEW_ID)),
          context()]
CONVERSATION = [
    ('first turn', TURN_A, (200, 'tool_use', 'Bash', model.strict(f'edit a {FIRST}'))),
    ('follow-up', TURN_B, (200, 'tool_use', 'Bash', model.strict(f'edit b {SECOND}'))),
    ('tool result', RESULT_B, (200, 'end_turn', 'Done.')),
    ('reviewer', REVIEW, (200, 'tool_use', 'Bash', model.strict(f'review {COMMIT} {REVIEW_ID}'))),
]
EXACT = {'edit-a': 1, 'edit-b': 1, 'review': 1}


class FramingTest(unittest.TestCase):
    """Request bodies as the Hub forwards them (chunked) and as a direct client sends them (Content-Length)."""

    def run_conversation(self, frame):
        server = Loopback(self)
        for name, messages, expected in CONVERSATION:
            with self.subTest(name):
                body = {'model': 'claude-opus-5-5', 'tools': TOOLS, 'messages': messages}
                self.assertEqual(outcome(*server.send(frame(body))[::2]), expected)
        self.assertEqual(server.hits(), {'requests': 4, 'hits': EXACT})

    def test_a_chunked_conversation_split_across_writes(self):
        self.run_conversation(chunked)

    def test_the_same_conversation_with_content_length(self):
        self.run_conversation(sized)

    def test_a_chunked_stream_and_a_kept_alive_connection(self):
        server = Loopback(self)
        sock = server.connect()
        self.addCleanup(sock.close)
        body = {'model': 'claude-opus-5-5', 'stream': True, 'tools': TOOLS, 'messages': TURN_A}
        status, connection, text = server.send(chunked(body), sock)
        self.assertEqual((status, connection), (200, None))
        self.assertIn('event: message_stop', text)
        self.assertIn(json.dumps(json.dumps({'command': model.strict(f'edit a {FIRST}'),
                                             'description': 'Proof edit edit-a'}))[1:-1], text)
        # The terminating chunk and trailer were read in full: the next request on the connection parses.
        tokens = server.send(chunked({'messages': TURN_A}, '/v1/messages/count_tokens'), sock)
        self.assertEqual(tokens, (200, None, '{"input_tokens": 1}'))
        status, _, text = server.send(sized({'tools': TOOLS, 'messages': AFTER_A + [context()]}), sock)
        self.assertEqual(outcome(status, text), (200, 'end_turn', 'OK.'))
        self.assertEqual(server.hits(), {'requests': 2, 'hits': {'edit-a': 1, 'edit-b': 0, 'review': 0}})

    def test_malformed_ambiguous_or_incomplete_framing_is_refused(self):
        server = Loopback(self)
        data = json.dumps({'model': 'claude-opus-5-5', 'tools': TOOLS, 'messages': TURN_A}).encode()
        one = b'%x\r\n%s\r\n' % (len(data), data)
        head = Loopback.head
        path = '/v1/messages'
        te = ('Transfer-Encoding', 'chunked')
        cases = {
            'chunked and Content-Length': ([head(path, [te, ('Content-Length', len(one) + 5)]) + one + b'0\r\n\r\n'],
                                           False, 400),
            'another coding': ([head(path, [('Transfer-Encoding', 'gzip, chunked')]) + one + b'0\r\n\r\n'],
                               False, 400),
            'chunked twice': ([head(path, [te, te]) + one + b'0\r\n\r\n'], False, 400),
            'size not hex': ([head(path, [te]) + b'zz\r\n' + data + b'\r\n0\r\n\r\n'], False, 400),
            'empty size line': ([head(path, [te]) + b'\r\n' + one + b'0\r\n\r\n'], False, 400),
            'negative size': ([head(path, [te]) + b'-1\r\n' + one + b'0\r\n\r\n'], False, 400),
            'bare LF size line': ([head(path, [te]) + b'%x\n%s\r\n0\r\n\r\n' % (len(data), data)], False, 400),
            'data longer than its size': ([head(path, [te]) + b'%x\r\n%sXX\r\n0\r\n\r\n' % (len(data), data)],
                                          False, 400),
            'size line too long': ([head(path, [te]) + b'1;' + b'x' * 5000 + b'\r\n' + one], False, 400),
            'chunk too large': ([head(path, [te]) + b'ffffffff\r\n' + data], False, 413),
            'cut inside a chunk': ([head(path, [te]) + one[:len(one) // 2]], True, 400),
            'no last chunk': ([head(path, [te]) + one], True, 400),
            'no end of trailers': ([head(path, [te]) + one + b'0\r\n'], True, 400),
            'Content-Length not a number': ([head(path, [('Content-Length', 'abc')]) + data], False, 400),
            'Content-Length negative': ([head(path, [('Content-Length', '-1')]) + data], False, 400),
            'two Content-Lengths': ([head(path, [('Content-Length', len(data)), ('Content-Length', 5)]) + data],
                                    False, 400),
            'Content-Length too large': ([head(path, [('Content-Length', model.MAX_BODY + 1)]) + data], False, 413),
            'Content-Length cut short': ([head(path, [('Content-Length', len(data) + 10)]) + data], True, 400),
        }
        for name, (pieces, end, status) in cases.items():
            with self.subTest(name):
                got, connection, text = server.send(pieces, end=end)
                self.assertEqual((got, connection), (status, 'close'))
                self.assertEqual(json.loads(text)['type'], 'error')
                self.assertNotIn('tool_use', text)
        self.assertEqual(server.hits(), {'requests': 0, 'hits': {'edit-a': 0, 'edit-b': 0, 'review': 0}})

    def test_a_body_that_is_not_an_object_is_refused(self):
        server = Loopback(self)
        status, _, text = server.send(sized(['PROOF-EDIT-A']))
        self.assertEqual((status, json.loads(text)['type']), (400, 'error'))
        self.assertEqual(server.hits()['requests'], 0)


def rule_set(name):
    return json.loads(RULE_SETS.read_text())[name]


class AgentShellTest(unittest.TestCase):
    """The case scripts run through the agent's real wrapper: `... && eval '<command>' && pwd -P >| <file>`.

    A hermetic Git checkout stands in for the task copy, a fake `~/.orbit/orbit-receipt` records receipts and a
    no-op `sleep` makes the release wait run out at once. Nothing leaves the temporary folder.
    """

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.repo = self.root / 'workspace'
        self.home = self.root / 'home'
        tools = self.root / 'bin'
        for path in (self.repo, self.home / '.orbit', tools):
            path.mkdir(parents=True)
        receipt = self.home / '.orbit' / 'orbit-receipt'
        receipt.write_text('#!/bin/sh\nset -e\nmkdir -p "$HOME/receipts"\ncat > "$HOME/receipts/$1.json"\n')
        (tools / 'sleep').write_text('#!/bin/sh\nexit 0\n')
        for path in (receipt, tools / 'sleep'):
            path.chmod(0o755)
        self.env = {'HOME': str(self.home), 'PATH': f"{tools}:{os.environ['PATH']}", 'LC_ALL': 'C',
                    'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_CONFIG_NOSYSTEM': '1'}
        self.git('init', '-q')
        self.git('-c', 'user.name=Proof', '-c', 'user.email=proof@orbit.test', 'commit', '-q', '--allow-empty',
                 '-m', 'Synthetic base')
        self.rules = rule_set('finish')
        for rule in self.rules:
            if 'run' in rule:
                rule['run'] = rule['run'].replace('/srv/workspace', str(self.repo))
        self.cwd_file = self.root / 'cwd'

    def git(self, *args):
        return subprocess.run(['git', *args], cwd=self.repo, env=self.env, check=True, capture_output=True,
                              text=True).stdout.strip()

    def head(self):
        return self.git('rev-parse', 'HEAD')

    def receipts(self):
        folder = self.home / 'receipts'
        return {p.stem: json.loads(p.read_text()) for p in folder.iterdir()} if folder.exists() else {}

    def wrapped(self, command):
        """Run `command` as the agent's shell tool does and return its exit status."""
        self.cwd_file.unlink(missing_ok=True)
        line = ("source /dev/null 2>/dev/null || true && { :; } >/dev/null 2>&1 || true && eval "
                f"{shlex.quote(command)} && pwd -P >| {shlex.quote(str(self.cwd_file))}")
        return subprocess.run(['bash', '-c', line], cwd=self.repo, env=self.env, capture_output=True,
                              timeout=60).returncode

    def call(self, prompt, handoff=FIRST, history=()):
        messages = [*history, user(relayed(prompt, handoff=handoff)), context()]
        kind, tool, call = model.decide({'tools': TOOLS, 'messages': messages}, self.rules)
        self.assertEqual((kind, tool), ('tool', 'Bash'))
        return call

    def assert_refused(self, call, base):
        self.assertNotEqual(self.wrapped(call['command']), 0)
        self.assertFalse(self.cwd_file.exists(), 'the wrapper went on as after a success')
        self.assertEqual(self.head(), base)
        self.assertEqual(self.receipts(), {})

    def release(self):
        (self.repo / '.git' / 'orbit-proof-release').touch()

    def test_release_timeout_commits_nothing_and_writes_no_receipt(self):
        call = self.call('PROOF-EDIT-A')
        self.assertEqual(call['rule'], 'edit-a')
        self.assert_refused(call, self.head())
        self.assertFalse((self.repo / 'public').exists())

    def test_the_same_timeout_without_strict_bash_would_deliver(self):
        """The control: the raw script inside the wrapper's AND-list ignores its `set -e` and writes a receipt."""
        raw = self.call('PROOF-EDIT-A')['command']
        script = shlex.split(raw)[-1]
        self.assertEqual(self.wrapped(script), 0)
        self.assertEqual(len(self.receipts()), 1)

    def test_edit_b_without_marker_a_commits_nothing(self):
        call = self.call('PROOF-EDIT-B')
        self.assertEqual(call['rule'], 'edit-b')
        self.assert_refused(call, self.head())

    def review(self, candidate):
        prompt = relayed(f'Independently review checked commit {candidate}. Task: PROOF-EDIT-A\n'
                         '  - Objective tests: passed, exit code 0', REVIEW_ID)
        body = {'tools': REVIEW_TOOLS, 'messages': [user(prompt), context()]}
        for tools in (TOOLS, REVIEW_TOOLS[:1], REVIEW_TOOLS[1:]):
            self.assertEqual(model.decide({**body, 'tools': tools}, self.rules)[0], 'text')
        for bad in (prompt.replace(REVIEW_ID, 'wrong'), prompt + f'\nReceipt handoff ID: {FIRST}',
                    prompt.replace('tests: passed', 'tests: not run')):
            self.assertEqual(model.decide({**body, 'messages': [user(bad)]}, self.rules)[0], 'text')
        kind, tool, call = model.decide(body, self.rules)
        self.assertEqual((kind, tool, call['rule']), ('tool', 'mcp__conn__orbit_review_read', 'review'))
        read = model.message(body, kind, tool, call)
        request = read['content'][0]
        self.assertEqual(request['input'], {'view': 'file', 'path': 'public/orbit-proof.html'})
        page = self.git('show', f"{candidate}:{request['input']['path']}")
        result = tool_result(request['id'])
        block = result['content'][0]
        block['content'] = [{'type': 'text', 'text': json.dumps({'text': page, 'next_offset': None})}]
        body['messages'].extend([read, result])
        for change in ({'is_error': True}, {'tool_use_id': 'toolu_proof_unrelated'}, {'content': 'invalid'}):
            other = {**body, 'messages': [*body['messages'][:-1], {'role': 'user', 'content': [{**block, **change}]}]}
            self.assertEqual(model.decide(other, self.rules)[0], 'text')
        reply = model.message(body, *model.decide(body, self.rules))
        if reply['stop_reason'] == 'end_turn':
            return None
        verdict = reply['content'][0]
        self.assertEqual(verdict['name'], 'mcp__conn__orbit_review_receipt')
        body['messages'].extend([reply, tool_result(verdict['id'])])
        self.assertEqual(model.decide(body, self.rules)[0], 'text')
        return verdict['input']

    def test_review_of_a_commit_without_marker_b_approves_nothing(self):
        self.release()
        self.assertEqual(self.wrapped(self.call('PROOF-EDIT-A')['command']), 0)
        candidate_a = self.head()
        self.home.joinpath('receipts').rename(self.root / 'turn-receipts')
        self.assertIsNone(self.review(candidate_a))
        self.assertEqual(self.head(), candidate_a)
        self.assertEqual(self.receipts(), {})

    def test_valid_a_then_b_and_an_independent_approval_of_the_exact_candidate(self):
        self.release()
        base = self.head()
        first = self.call('Task brief PROOF-EDIT-A')
        self.assertEqual(self.wrapped(first['command']), 0)
        self.assertTrue(self.cwd_file.exists())
        candidate_a = self.head()
        self.assertNotEqual(candidate_a, base)
        history = [user(relayed('Task brief PROOF-EDIT-A', handoff=FIRST)), context(), tool_use('toolu_proof_1'),
                   tool_result('toolu_proof_1'), done()]
        second = self.call('PROOF-EDIT-B beside A', handoff=SECOND, history=history)
        self.assertEqual(second['rule'], 'edit-b')
        self.assertEqual(self.wrapped(second['command']), 0)
        candidate_b = self.head()
        self.assertEqual(self.git('rev-parse', 'HEAD~1'), candidate_a)
        page = self.git('show', f'{candidate_b}:public/orbit-proof.html')
        self.assertIn('orbit-proof-marker-A', page)
        self.assertIn('orbit-proof-marker-B', page)
        verdict = self.review(candidate_b)
        self.assertEqual(verdict.pop('handoff_id'), REVIEW_ID)
        subprocess.run([self.home / '.orbit/orbit-receipt', REVIEW_ID], input=json.dumps(verdict),
                       env=self.env, cwd=self.repo, text=True, check=True)
        self.assertEqual(self.head(), candidate_b)
        receipts = self.receipts()
        self.assertEqual(set(receipts), {FIRST, SECOND, REVIEW_ID})
        self.assertEqual(receipts[FIRST]['candidate_commit'], candidate_a)
        self.assertEqual(receipts[SECOND]['candidate_commit'], candidate_b)
        approval = receipts[REVIEW_ID]
        self.assertEqual([item['id'] for item in approval['objective_evidence']], ['tests'])
        self.assertEqual((approval['verdict'], approval['commit'], approval['blocking_findings']),
                         ('approved', candidate_b, []))

    def test_a_handoff_left_open_is_completed_only_by_its_correction(self):
        rules = [{**rule, 'run': rule['run'].replace('/srv/workspace', str(self.repo))} for rule in rule_set('handoff')]
        base = self.head()

        def call(text, handoff):
            _, _, answer = model.decide({'tools': TOOLS, 'messages': [user(relayed(text, handoff=handoff))]}, rules)
            return answer

        first = call('Implement the requested work.\nPROOF-HANDOFF', FIRST)
        self.assertEqual((first['rule'], self.wrapped(first['command'])), ('leave', 0))
        self.assertEqual((self.head(), self.receipts()), (base, {}))
        self.assertEqual(self.git('status', '--porcelain', '--untracked-files=all'), '?? public/orbit-proof.html')
        correction = ('Your turn ended with work that is not committed. Your turn also ended without a valid delivery '
                      f'receipt: no receipt was written under handoff ID {FIRST}. Orbit sends one correction for a '
                      'handoff, and this is it.\n- "public/orbit-proof.html"\n')
        second = call(correction, SECOND)
        self.assertEqual((second['rule'], self.wrapped(second['command'])), ('correct', 0))
        self.assertEqual(self.git('status', '--porcelain'), '')
        self.assertEqual(self.git('rev-parse', 'HEAD~1'), base)
        self.assertEqual({key: value['candidate_commit'] for key, value in self.receipts().items()},
                         {SECOND: self.head()})

    def test_a_failed_objective_is_fixed_only_by_its_correction(self):
        rules = [{**rule, 'run': rule['run'].replace('/srv/workspace', str(self.repo))} for rule in rule_set('objective')]
        task = '\n\nTask: Proof\nThe proof page lacks PROOF-OBJECTIVE.\n'

        def call(text, handoff):
            _, _, answer = model.decide({'tools': TOOLS, 'messages': [user(relayed(text, handoff=handoff))]}, rules)
            return answer

        first = call('Implement the requested work.' + task, FIRST)
        self.assertEqual((first['rule'], self.wrapped(first['command'])), ('short', 0))
        short = self.head()
        self.assertNotIn('orbit-proof-marker-B', self.git('show', f'{short}:public/orbit-proof.html'))
        correction = (f'The task check on {short} failed: the command of objective tests exited with code 1. Orbit sends '
                      'one correction for a handoff, and this is it. Fix the failure.\n'
                      '  - Objective tests: failed, exit code 1, 0.010 seconds.\n')
        second = call(correction + task, SECOND)
        self.assertEqual((second['rule'], self.wrapped(second['command'])), ('fix', 0))
        self.assertEqual(self.git('rev-parse', 'HEAD~1'), short)
        self.assertIn('orbit-proof-marker-B', self.git('show', 'HEAD:public/orbit-proof.html'))
        receipts = self.receipts()
        self.assertEqual({key: value['candidate_commit'] for key, value in receipts.items()},
                         {FIRST: short, SECOND: self.head()})
        self.assertEqual(receipts[SECOND]['assumptions'], ['Put marker B below marker A.'])


class RepairReviewTest(unittest.TestCase):
    """A review rule with a `finding` drives a whole loop: a numbered blocker, then an outcome for each listed ID."""

    RULE = {'id': 'review', 'when': r'Independently review checked commit (?P<commit>[0-9a-f]{40})',
            'review': ['orbit-proof-marker-A'], 'finding': 'Marker A is missing.'}
    LISTED = ('- Unresolved findings (2). New ones start at F3:\n'
              '  - F1 [outcome_missing] Marker A is missing.\n    Resolved when: the page contains it.\n'
              '  - F2 [regression] The page is empty.\n    Resolved when: it has text.\n\nProject policy v1\n')

    def answer(self, page, listed=''):
        prompt = relayed(f'Independently review checked commit {COMMIT}.\n{listed}', REVIEW_ID)
        read = model.message({}, 'tool', model.REVIEW_READ, {'input': model.PAGE, 'rule': 'review'})
        result = tool_result(read['content'][0]['id'])
        result['content'][0]['content'] = [{'type': 'text', 'text': json.dumps({'text': page})}]
        body = {'tools': REVIEW_TOOLS, 'messages': [user(prompt), read, result]}
        kind, tool, call = model.decide(body, [self.RULE])
        return call['input'] if (kind, tool) == ('tool', model.REVIEW_RECEIPT) else None

    def test_a_first_review_numbers_its_blocker_and_a_repair_review_decides_each(self):
        self.assertEqual(model.rule_problems([self.RULE]), [])
        self.assertTrue(model.rule_problems([{**self.RULE, 'finding': ' '}]))
        first = self.answer('<p>empty</p>')
        self.assertEqual((first['verdict'], [f['id'] for f in first['blocking_findings']]), ('changes_requested', ['F1']))
        self.assertIn('orbit-proof-marker-A', first['blocking_findings'][0]['resolution_condition'])
        self.assertNotIn('finding_outcomes', first)
        for page, verdict, outcome in [('<p>empty</p>', 'changes_requested', 'still_blocking'),
                                       ('orbit-proof-marker-A', 'approved', 'resolved')]:
            repair = self.answer(page, self.LISTED)
            self.assertEqual((repair['verdict'], repair['blocking_findings']), (verdict, []))
            self.assertEqual([(o['id'], o['outcome']) for o in repair['finding_outcomes']],
                             [('F1', outcome), ('F2', outcome)])
        # A list that does not hold what it says is never answered in part.
        self.assertIsNone(self.answer('orbit-proof-marker-A', self.LISTED.replace('(2)', '(3)')))

    def test_the_real_validator_accepts_every_receipt(self):
        helper = Path(__file__).resolve().parents[2] / 'crates/ext-tasks/src/receipt/orbit-receipt'
        with tempfile.TemporaryDirectory() as folder:
            subprocess.run(['git', 'init', '-q', folder], check=True)
            for page, listed in [('', ''), ('orbit-proof-marker-A', ''), ('', self.LISTED),
                                 ('orbit-proof-marker-A', self.LISTED)]:
                receipt = self.answer(page, listed)
                receipt.pop('handoff_id')
                done = subprocess.run([sys.executable, '-I', helper, 'proof'], input=json.dumps(receipt), cwd=folder,
                                      text=True, capture_output=True)
                self.assertEqual(done.returncode, 0, done.stderr)


class FailureRuleTest(unittest.TestCase):
    def test_a_failure_rule_refuses_its_prompt_and_counts_it(self):
        rules = [{'id': 'refused', 'when': 'PROOF-EDIT-A', 'fail': 400}]
        body = {'messages': [user(relayed('PROOF-EDIT-A'))], 'tools': TOOLS}
        self.assertEqual(model.decide(body, rules), ('fail', 400, {'rule': 'refused'}))
        state = model.State(rules)
        with socketserver.ThreadingTCPServer(('127.0.0.1', 0), model.handler(state)) as server:
            threading.Thread(target=server.serve_forever, daemon=True).start()
            connection = http.client.HTTPConnection('127.0.0.1', server.server_address[1], timeout=10)
            connection.request('POST', '/v1/messages', json.dumps(body))
            reply = connection.getresponse()
            document = json.loads(reply.read())
            connection.close()
            server.shutdown()
        self.assertEqual((reply.status, document['type']), (400, 'error'))
        self.assertEqual(state.hits, {'refused': 1})

    def test_a_failure_rule_names_an_error_status(self):
        for status in (200, 600, '500', True, None):
            self.assertTrue(model.rule_problems([{'id': 'a', 'when': 'x', 'fail': status}]), status)
        self.assertEqual(model.rule_problems([{'id': 'a', 'when': 'x', 'fail': 529}]), [])


class RuleProblemsTest(unittest.TestCase):
    def test_accepts_the_proof_rules(self):
        self.assertEqual(model.rule_problems(RULES), [])

    def test_refuses_malformed_rules(self):
        self.assertTrue(model.rule_problems([]))
        self.assertTrue(model.rule_problems([{'id': 'a', 'when': 'x', 'review': []}]))
        self.assertTrue(model.rule_problems([{'id': 'a', 'when': '(', 'run': 'true'}]))
        self.assertTrue(model.rule_problems([{'id': 'a', 'when': 'x', 'run': ' '}]))
        self.assertTrue(model.rule_problems([{'id': 'a', 'when': 'x', 'run': 'true'},
                                            {'id': 'a', 'when': 'y', 'run': 'true'}]))
        self.assertTrue(model.rule_problems([{'id': 'a', 'when': 'x'}]))

    def test_every_rule_set_of_a_proof_is_valid(self):
        sets = json.loads(RULE_SETS.read_text())
        self.assertEqual(set(sets), {'event-path', 'finish', 'handoff', 'objective', 'models', 'refused', 'forward'})
        for name, rules in sets.items():
            self.assertEqual(model.rule_problems(rules), [], name)

    def test_finish_rules_refuse_missing_doubled_or_raw_policy(self):
        rules = rule_set('finish')
        for prompt in [relayed('PROOF-EDIT-A'), relayed(f'Independently review checked commit {COMMIT}. PROOF-EDIT-A')]:
            for invalid in [prompt.replace('policy v1', 'policy v2'), prompt + 'Project policy v1',
                            prompt + 'PROOF-PRIVATE']:
                self.assertEqual(model.decide({'tools': TOOLS + REVIEW_TOOLS, 'messages': [user(invalid)]}, rules)[0], 'text')

    def test_model_rules_edit_the_marker_the_prompt_names(self):
        rules = rule_set('models')
        self.assertEqual([rule['id'] for rule in rules], ['review', 'edit'])
        for mark in 'ABCD':
            body = {'tools': TOOLS, 'messages': [user(relayed(f'PROOF-EDIT-{mark}: add a marker.', FIRST))]}
            kind, tool, call = model.decide(body, rules)
            self.assertEqual((kind, tool, call['rule']), ('tool', 'Bash', 'edit'))
            self.assertIn(f'orbit-proof-marker-{mark}', call['command'])
            self.assertIn(FIRST, call['command'])
        # A value outside A to D names no scripted call.
        body = {'tools': TOOLS, 'messages': [user(relayed('PROOF-EDIT-Z: no rule.'))]}
        self.assertEqual(model.decide(body, rules)[0], 'text')

    def test_a_malformed_rule_file_never_starts_a_provider(self):
        with tempfile.NamedTemporaryFile('w', suffix='.json') as rules:
            json.dump([{'id': 'a', 'when': '(', 'run': 'true'}], rules)
            rules.flush()
            with self.assertRaisesRegex(SystemExit, 'not a regular expression'):
                model.main(0, rules.name)

    def test_the_hit_map_names_every_rule_of_a_set(self):
        for name, rules in json.loads(RULE_SETS.read_text()).items():
            self.assertEqual(model.State(rules).hits, {rule['id']: 0 for rule in rules}, name)


if __name__ == '__main__':
    unittest.main()

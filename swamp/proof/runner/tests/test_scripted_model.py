"""Unit tests for the scripted model provider of the task proofs and its `model_stub` step."""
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

RUNNER_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(RUNNER_DIR))

import steps  # noqa: E402,F401  (registers the steps)
from step_ops import scripted_model as step  # noqa: E402

SPEC = importlib.util.spec_from_file_location('scripted_model', step.SERVER)
model = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(model)

RULES = [
    {'id': 'review', 'when': r'Independently review checked commit (?P<commit>[0-9a-f]{40})',
     'run': 'review {{commit}} {{RUN_ID}}'},
    {'id': 'edit-b', 'when': 'PROOF-EDIT-B', 'run': 'edit b {{RUN_ID}}'},
    {'id': 'edit-a', 'when': 'PROOF-EDIT-A', 'run': 'edit a {{RUN_ID}}'},
]
TOOLS = [{'name': 'Read'}, {'name': 'Bash'}]


def relayed(text, thread='thread-7'):
    """A prompt as the Orbit relay sends it to Conn."""
    return (f'{text}\n\nFor the receipt, read the runId of this prompt with conn_thread_read on thread {thread}. '
            'Pass that runId to ~/.orbit/orbit-receipt.')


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
    def test_first_prompt_runs_its_rule_with_the_first_run_id(self):
        body = {'tools': TOOLS, 'messages': [user(relayed('Task brief PROOF-EDIT-A'))]}
        self.assertEqual(model.decide(body, RULES),
                         ('tool', 'Bash', {'command': model.strict('edit a run:thread-7:1'), 'rule': 'edit-a'}))

    def test_every_call_runs_in_its_own_strict_bash(self):
        _, _, call = model.decide({'tools': TOOLS, 'messages': [user(relayed('PROOF-EDIT-A'))]}, RULES)
        self.assertEqual(shlex.split(call['command']),
                         ['bash', '-eu', '-o', 'pipefail', '-c', 'edit a run:thread-7:1'])

    def test_first_turn_and_reviewer_shapes_skip_contextual_messages(self):
        commit = 'c' * 40
        review = relayed(f'Independently review checked commit {commit}. Task: PROOF-EDIT-A', thread='rev-1')
        shapes = {
            'first turn, reminder after': ([user(relayed('PROOF-EDIT-A')), context()], 'edit-a', 'edit a run:thread-7:1'),
            'first turn, system message after': ([user(relayed('PROOF-EDIT-A')),
                                                  {'role': 'system', 'content': 'Context.'}],
                                                 'edit-a', 'edit a run:thread-7:1'),
            'first turn, reminder before and inside': ([context(), user(REMINDER, relayed('PROOF-EDIT-A'))],
                                                       'edit-a', 'edit a run:thread-7:1'),
            'reviewer': ([user(review), context()], 'review', f'review {commit} run:rev-1:1'),
        }
        for name, (messages, rule, script) in shapes.items():
            with self.subTest(name):
                self.assertEqual(model.decide({'tools': TOOLS, 'messages': messages}, RULES),
                                 ('tool', 'Bash', {'command': model.strict(script), 'rule': rule}))

    def test_resumed_turn_b_with_context_takes_the_second_run_id_and_closes_once(self):
        history = [user(relayed('PROOF-EDIT-A')), context(), tool_use('toolu_proof_1'), tool_result('toolu_proof_1'),
                   context(), done()]
        turn_b = history + [context(), user(relayed('PROOF-EDIT-B beside A')), context()]
        kind, _, call = model.decide({'tools': TOOLS, 'messages': turn_b}, RULES)
        self.assertEqual((kind, call), ('tool', {'command': model.strict('edit b run:thread-7:2'), 'rule': 'edit-b'}))
        closed = turn_b + [tool_use('toolu_proof_2'), tool_result('toolu_proof_2'), context()]
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': closed}, RULES), ('text', 'Done.', None))
        answered = closed + [done(), context()]
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': answered}, RULES), ('text', 'OK.', None))
        # A context-only request after the first turn never replays edit A.
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': history + [context()]}, RULES),
                         ('text', 'OK.', None))

    def test_a_value_that_is_not_plain_gets_no_call(self):
        for thread in ("t'1", 't$(x)', 't`x`'):
            with self.subTest(thread):
                body = {'tools': TOOLS, 'messages': [user(relayed('PROOF-EDIT-A', thread=thread))]}
                self.assertEqual(model.decide(body, RULES)[0], 'text')

    def test_follow_up_counts_the_relayed_prompts_of_its_thread(self):
        messages = [user(relayed('PROOF-EDIT-A')), tool_use('toolu_proof_1'), tool_result('toolu_proof_1'),
                    {'role': 'assistant', 'content': [{'type': 'text', 'text': 'Done.'}]},
                    user('<system-reminder>not a relayed prompt</system-reminder>'),
                    user(relayed('PROOF-EDIT-B beside A'))]
        kind, tool, call = model.decide({'tools': TOOLS, 'messages': messages}, RULES)
        self.assertEqual((kind, call['rule'], call['command']),
                         ('tool', 'edit-b', model.strict('edit b run:thread-7:2')))

    def test_first_matching_rule_wins_and_named_groups_fill_in(self):
        commit = 'a' * 40
        prompt = relayed(f'Independently review checked commit {commit}. Task: PROOF-EDIT-A', thread='rev-1')
        _, _, call = model.decide({'tools': TOOLS, 'messages': [user(prompt)]}, RULES)
        self.assertEqual(call, {'command': model.strict(f'review {commit} run:rev-1:1'), 'rule': 'review'})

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

    def test_a_run_id_rule_without_a_relayed_thread_writes_no_receipt(self):
        kind, text, _ = model.decide({'tools': TOOLS, 'messages': [user('PROOF-EDIT-A')]}, RULES)
        self.assertEqual((kind, text), ('text', 'No Conn thread named in the prompt.'))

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
        self.assertIn('run:thread-7:1', text)
        with urllib.request.urlopen(base + '/__stub/requests', timeout=5) as answer:
            log = answer.read().decode()
        self.assertIn('"hits": {"edit-a": 1, "edit-b": 0, "review": 0}', log)
        self.assertNotIn('PROOF-EDIT-A', log)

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
TURN_B = AFTER_A + [user(relayed('PROOF-EDIT-B beside A')), context()]
RESULT_B = TURN_B + [tool_use('toolu_proof_2'), tool_result('toolu_proof_2'), context()]
REVIEW = [user(relayed(f'Independently review checked commit {COMMIT}. Task: PROOF-EDIT-A', thread='rev-1')),
          context()]
CONVERSATION = [
    ('first turn', TURN_A, (200, 'tool_use', 'Bash', model.strict('edit a run:thread-7:1'))),
    ('follow-up', TURN_B, (200, 'tool_use', 'Bash', model.strict('edit b run:thread-7:2'))),
    ('tool result', RESULT_B, (200, 'end_turn', 'Done.')),
    ('reviewer', REVIEW, (200, 'tool_use', 'Bash', model.strict(f'review {COMMIT} run:rev-1:1'))),
]
EXACT = {'edit-a': 1, 'edit-b': 1, 'review': 1}


class FramingTest(unittest.TestCase):
    """Request bodies as the Gateway forwards them (chunked) and as a direct client sends them (Content-Length)."""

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
        self.assertIn(json.dumps(json.dumps({'command': model.strict('edit a run:thread-7:1'),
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


def case_rules(name):
    import yaml
    data = yaml.safe_load((RUNNER_DIR.parent / 'task' / f'{name}.cases.yaml').read_text())
    return data, [item['model_stub']['rules'] for case in data['cases'] for item in case.get('setup') or []
                  if 'model_stub' in item]


def stub_checks(node):
    """Every `node_sh` that reads the provider's hit log under `node`."""
    if isinstance(node, dict):
        check = node.get('node_sh')
        if isinstance(check, dict) and '/__stub/requests' in str(check.get('cmd')):
            yield check
        for value in node.values():
            yield from stub_checks(value)
    elif isinstance(node, list):
        for value in node:
            yield from stub_checks(value)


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
        _, sets = case_rules('finish')
        self.rules = [{**rule, 'run': rule['run'].replace('/srv/workspace', str(self.repo))} for rule in sets[0]]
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

    def call(self, prompt, thread='task-1', history=()):
        messages = [*history, user(relayed(prompt, thread=thread)), context()]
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

    def test_review_of_a_commit_without_marker_b_approves_nothing(self):
        self.release()
        self.assertEqual(self.wrapped(self.call('PROOF-EDIT-A')['command']), 0)
        candidate_a = self.head()
        self.home.joinpath('receipts').rename(self.root / 'turn-receipts')
        review = self.call(f'Independently review checked commit {candidate_a}. Task: PROOF-EDIT-A', thread='rev-1')
        self.assertEqual(review['rule'], 'review')
        self.assert_refused(review, candidate_a)

    def test_valid_a_then_b_and_an_independent_approval_of_the_exact_candidate(self):
        self.release()
        base = self.head()
        first = self.call('Task brief PROOF-EDIT-A')
        self.assertEqual(self.wrapped(first['command']), 0)
        self.assertTrue(self.cwd_file.exists())
        candidate_a = self.head()
        self.assertNotEqual(candidate_a, base)
        history = [user(relayed('Task brief PROOF-EDIT-A', thread='task-1')), context(), tool_use('toolu_proof_1'),
                   tool_result('toolu_proof_1'), done()]
        second = self.call('PROOF-EDIT-B beside A', history=history)
        self.assertEqual(second['rule'], 'edit-b')
        self.assertEqual(self.wrapped(second['command']), 0)
        candidate_b = self.head()
        self.assertEqual(self.git('rev-parse', 'HEAD~1'), candidate_a)
        page = self.git('show', f'{candidate_b}:public/orbit-proof.html')
        self.assertIn('orbit-proof-marker-A', page)
        self.assertIn('orbit-proof-marker-B', page)
        review = self.call(f'Independently review checked commit {candidate_b}. Task: PROOF-EDIT-A', thread='rev-1')
        self.assertEqual(review['rule'], 'review')
        self.assertEqual(self.wrapped(review['command']), 0)
        self.assertEqual(self.head(), candidate_b)
        receipts = self.receipts()
        self.assertEqual(set(receipts), {'run:task-1:1', 'run:task-1:2', 'run:rev-1:1'})
        self.assertEqual(receipts['run:task-1:1']['candidate_commit'], candidate_a)
        self.assertEqual(receipts['run:task-1:2']['candidate_commit'], candidate_b)
        approval = receipts['run:rev-1:1']
        self.assertEqual((approval['verdict'], approval['commit'], approval['blocking_findings']),
                         ('approved', candidate_b, []))


PARALLEL = [
    {'id': 'ask-and-approve', 'when': r'PROOF-PARALLEL (?P<label>[a-z]+)',
     'tools': [{'name': 'AskUserQuestion',
                'input': {'questions': [{'question': 'Pick {{label}} for {{RUN_ID}}?', 'header': 'Pick',
                                         'options': [{'label': 'one', 'description': 'First {{label}}'},
                                                     {'label': 'two', 'description': 'Second'}],
                                         'multiSelect': False}]}},
               {'name': 'Bash', 'input': {'command': 'cat /tmp/orbit-proof-approval-{{RUN_ID}}',
                                          'description': 'Read the approval marker'}}]},
]
PARALLEL_TOOLS = [{'name': 'AskUserQuestion'}, {'name': 'Bash'}]


def parallel_body(prompt='PROOF-PARALLEL alpha', **extra):
    return {'model': 'claude-opus-5-5', 'tools': PARALLEL_TOOLS, 'messages': [user(relayed(prompt))], **extra}


def tool_results(*ids):
    return {'role': 'user', 'content': [{'type': 'tool_result', 'tool_use_id': i, 'content': 'ok'} for i in ids]}


class ParallelToolsTest(unittest.TestCase):
    def answer(self, body=None, rules=PARALLEL):
        kind, value, call = model.decide(body or parallel_body(), rules)
        return kind, model.message(body or parallel_body(), kind, value, call)

    def test_one_message_holds_every_tool_use_with_substitution_and_distinct_ids(self):
        kind, reply = self.answer()
        self.assertEqual(kind, 'tools')
        self.assertEqual((reply['role'], reply['stop_reason']), ('assistant', 'tool_use'))
        first, second = reply['content']
        self.assertEqual([block['type'] for block in reply['content']], ['tool_use', 'tool_use'])
        self.assertEqual((first['name'], second['name']), ('AskUserQuestion', 'Bash'))
        question = first['input']['questions'][0]
        self.assertEqual(question['question'], 'Pick alpha for run:thread-7:1?')
        self.assertEqual(question['options'][0]['description'], 'First alpha')
        self.assertIs(question['multiSelect'], False)
        self.assertEqual(second['input']['command'], 'cat /tmp/orbit-proof-approval-run:thread-7:1')
        self.assertTrue(all(block['id'].startswith(model.TOOL_PREFIX) for block in reply['content']))
        self.assertNotEqual(first['id'], second['id'])
        self.assertNotIn('{{', json.dumps(reply))

    def test_the_rule_needs_its_tools_offered_and_does_not_edit_its_own_template(self):
        body = parallel_body(tools=[{'name': 'AskUserQuestion'}, {'name': 'Bash'}, {'name': 'Read'}])
        kind, _, call = model.decide(body, PARALLEL)
        self.assertEqual((kind, call['rule']), ('tools', 'ask-and-approve'))
        self.assertIn('{{RUN_ID}}', json.dumps(PARALLEL))
        # A title or summary request that carries the same prompt but offers no tools, or not all of them, gets text.
        for tools in (None, [{'name': 'Bash'}]):
            with self.subTest(tools=tools):
                body = parallel_body()
                if tools is None:
                    del body['tools']
                else:
                    body['tools'] = tools
                self.assertEqual(model.decide(body, PARALLEL), ('text', 'OK.', None))

    def test_every_tool_result_set_closes_the_turn_even_a_partial_one(self):
        _, reply = self.answer()
        ids = [block['id'] for block in reply['content']]
        calls = {'role': 'assistant', 'content': reply['content']}
        for answered in (ids, ids[:1], ids[1:]):
            with self.subTest(answered=answered):
                body = {**parallel_body(), 'messages': [user(relayed('PROOF-PARALLEL alpha')), calls,
                                                         tool_results(*answered)]}
                kind, closing = self.answer(body)
                self.assertEqual((kind, closing['stop_reason'], closing['content']),
                                 ('text', 'end_turn', [{'type': 'text', 'text': 'Done.'}]))

    def test_a_failed_result_closes_with_the_failure_text(self):
        _, reply = self.answer()
        ids = [block['id'] for block in reply['content']]
        failed = tool_results(*ids)
        failed['content'][1]['is_error'] = True
        body = {**parallel_body(), 'messages': [user(relayed('PROOF-PARALLEL alpha')),
                                                 {'role': 'assistant', 'content': reply['content']}, failed]}
        self.assertEqual(model.decide(body, PARALLEL), ('text', 'The proof edit failed.', None))

    def test_a_value_that_is_not_plain_gets_a_text_answer(self):
        for prompt, thread in (("PROOF-PARALLEL alpha", "t'1"), ('PROOF-PARALLEL alpha', 't$(x)')):
            with self.subTest(thread):
                body = {'tools': PARALLEL_TOOLS, 'messages': [user(relayed(prompt, thread=thread))]}
                kind, text, call = model.decide(body, PARALLEL)
                self.assertEqual((kind, call), ('text', None))
                self.assertIn('not a plain value', text)
        rules = [{'id': 'g', 'when': r'PROOF-GROUP (?P<word>\S+)',
                  'tools': [{'name': 'Bash', 'input': {'command': 'echo {{word}}'}}]}]
        body = {'tools': PARALLEL_TOOLS, 'messages': [user(relayed('PROOF-GROUP $(x)'))]}
        self.assertEqual(model.decide(body, rules), ('text', 'The value of word is not a plain value.', None))

    def test_a_run_id_without_a_relayed_thread_gets_a_text_answer(self):
        body = {'tools': PARALLEL_TOOLS, 'messages': [user('PROOF-PARALLEL alpha')]}
        self.assertEqual(model.decide(body, PARALLEL), ('text', 'No Conn thread named in the prompt.', None))

    def test_substitution_reaches_nested_strings_only_and_keeps_other_values(self):
        rules = [{'id': 'n', 'when': r'PROOF-NEST (?P<word>[a-z]+)',
                  'tools': [{'name': 'Bash', 'input': {'list': ['{{word}}', {'deep': ['x-{{word}}', 3, None, True]}],
                                                       '{{word}}': 'key stays'}}]}]
        body = {'tools': PARALLEL_TOOLS, 'messages': [user(relayed('PROOF-NEST beta'))]}
        _, _, call = model.decide(body, rules)
        self.assertEqual(call['tools'][0]['input'], {'list': ['beta', {'deep': ['x-beta', 3, None, True]}],
                                                      '{{word}}': 'key stays'})

    def test_run_rules_and_tools_rules_mix_and_first_match_wins(self):
        rules = [PARALLEL[0], *RULES]
        body = {'tools': TOOLS + PARALLEL_TOOLS, 'messages': [user(relayed('PROOF-EDIT-A PROOF-PARALLEL x'))]}
        self.assertEqual(model.decide(body, rules)[0], 'tools')
        body['messages'] = [user(relayed('PROOF-EDIT-A'))]
        self.assertEqual(model.decide(body, rules)[2]['rule'], 'edit-a')

    def test_stream_events_carry_every_tool_input(self):
        body = parallel_body()
        kind, value, call = model.decide(body, PARALLEL)
        reply = model.message(body, kind, value, call)
        events = list(model.events(reply))
        self.assertEqual([name for name, _ in events],
                         ['message_start'] + ['content_block_start', 'content_block_delta', 'content_block_stop'] * 2
                         + ['message_delta', 'message_stop'])
        deltas = [data for name, data in events if name == 'content_block_delta']
        self.assertEqual([data['index'] for data in deltas], [0, 1])
        self.assertEqual(json.loads(deltas[1]['delta']['partial_json'])['command'],
                         'cat /tmp/orbit-proof-approval-run:thread-7:1')
        self.assertEqual(events[-2][1]['delta']['stop_reason'], 'tool_use')

    def test_over_http_one_hit_per_match_and_no_prompt_text_in_the_log(self):
        server = socketserver.ThreadingTCPServer(('127.0.0.1', 0), model.handler(model.State(PARALLEL)))
        server.daemon_threads = True
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        base = f'http://127.0.0.1:{server.server_address[1]}'

        def post(body):
            request = urllib.request.Request(base + '/v1/messages', json.dumps(body).encode(),
                                             {'Content-Type': 'application/json'})
            with urllib.request.urlopen(request, timeout=5) as answer:
                return answer.read().decode()

        reply = json.loads(post(parallel_body()))
        self.assertEqual([block['type'] for block in reply['content']], ['tool_use', 'tool_use'])
        streamed = post(parallel_body(stream=True))
        self.assertEqual(streamed.count('event: content_block_start'), 2)
        ids = [block['id'] for block in reply['content']]
        closing = json.loads(post({**parallel_body(), 'messages': [user(relayed('PROOF-PARALLEL alpha')),
                                                                    {'role': 'assistant', 'content': reply['content']},
                                                                    tool_results(*ids)]}))
        self.assertEqual((closing['stop_reason'], closing['content'][0]['text']), ('end_turn', 'Done.'))
        with urllib.request.urlopen(base + '/__stub/requests', timeout=5) as answer:
            log = answer.read().decode()
        self.assertEqual(json.loads(log), {'hits': {'ask-and-approve': 2}, 'requests': 3})
        self.assertNotIn('PROOF-PARALLEL', log)


class RuleProblemsTest(unittest.TestCase):
    def test_accepts_the_proof_rules(self):
        self.assertEqual(step.rule_problems(RULES), [])

    def test_accepts_tools_rules(self):
        self.assertEqual(step.rule_problems(PARALLEL), [])
        four = [{'name': f'T{n}', 'input': {}} for n in range(4)]
        self.assertEqual(step.rule_problems([{'id': 'a', 'when': 'x', 'tools': four}]), [])
        longest = 'A' + 'b' * 63
        self.assertEqual(step.rule_problems([{'id': 'a', 'when': 'x', 'tools': [{'name': longest, 'input': {}}]}]), [])

    def test_refuses_malformed_tools_rules(self):
        entry = {'name': 'Bash', 'input': {}}
        base = {'id': 'a', 'when': 'x'}
        bad = {
            'both run and tools': {**base, 'run': 'true', 'tools': [entry]},
            'neither run nor tools': dict(base),
            'empty list': {**base, 'tools': []},
            'five entries': {**base, 'tools': [entry] * 5},
            'not a list': {**base, 'tools': entry},
            'entry not an object': {**base, 'tools': ['Bash']},
            'name with a dash': {**base, 'tools': [{'name': 'Ba-sh', 'input': {}}]},
            'name starts with a digit': {**base, 'tools': [{'name': '1Bash', 'input': {}}]},
            'name too long': {**base, 'tools': [{'name': 'A' * 65, 'input': {}}]},
            'empty name': {**base, 'tools': [{'name': '', 'input': {}}]},
            'name with a newline': {**base, 'tools': [{'name': 'Bash\n', 'input': {}}]},
            'name not a string': {**base, 'tools': [{'name': 7, 'input': {}}]},
            'input is a list': {**base, 'tools': [{'name': 'Bash', 'input': []}]},
            'input is a string': {**base, 'tools': [{'name': 'Bash', 'input': 'ls'}]},
            'input missing': {**base, 'tools': [{'name': 'Bash'}]},
            'name missing': {**base, 'tools': [{'input': {}}]},
            'unknown key': {**base, 'tools': [{'name': 'Bash', 'input': {}, 'extra': 1}]},
            'unknown rule key': {**base, 'tools': [entry], 'extra': 1},
            'one bad entry among good ones': {**base, 'tools': [entry, {'name': 'x y', 'input': {}}]},
        }
        for name, rule in bad.items():
            with self.subTest(name):
                self.assertTrue(step.rule_problems([rule]), name)

    def test_refuses_malformed_rules(self):
        self.assertTrue(step.rule_problems([]))
        self.assertTrue(step.rule_problems([{'id': 'a', 'when': '(', 'run': 'true'}]))
        self.assertTrue(step.rule_problems([{'id': 'a', 'when': 'x', 'run': ' '}]))
        self.assertTrue(step.rule_problems([{'id': 'a', 'when': 'x', 'run': 'true'},
                                            {'id': 'a', 'when': 'y', 'run': 'true'}]))
        self.assertTrue(step.rule_problems([{'id': 'a', 'when': 'x'}]))

    def test_every_case_rule_set_is_valid(self):
        for name in ('turn', 'finish'):
            _, found = case_rules(name)
            self.assertTrue(found, name)
            for rules in found:
                self.assertEqual(step.rule_problems(rules), [], name)

    def test_every_hit_check_names_the_whole_hit_map(self):
        for name in ('turn', 'finish'):
            data, found = case_rules(name)
            checks = list(stub_checks(data))
            self.assertEqual(len(found), 1, name)
            self.assertEqual(len(checks), 1, name)
            exact = '"hits": ' + json.dumps({rule['id']: 1 for rule in found[0]}, sort_keys=True)
            self.assertEqual(checks[0].get('contains'), [exact], name)


if __name__ == '__main__':
    unittest.main()

"""A scripted Anthropic Messages provider for task proofs. Standard library only.

The proof step `model_stub` copies this file to an inner guest and runs it as the AI Router's upstream
(`cliproxy_url`), so a task copy's Claude agent reaches it through the Router's forwarder. No real provider, key or
model is involved.

Each rule is `{"id", "when", "run"}`. A request whose latest user prompt matches the regular expression `when` (the
first matching rule wins) is answered with one call of the agent's shell tool running `run`; the tool's result is
answered with a short closing text and `end_turn`. Every other request, such as a title or a receipt nudge, gets a
short text and `end_turn`, so a turn without a matching rule ends without a receipt and the proof sees it.

`run` may use `{{RUN_ID}}`, the Conn run ID of the prompt (`run:{thread}:{ordinal}`: Conn numbers runs per thread and
the Orbit relay names the thread in every prompt it sends), and `{{name}}` for a named group of `when`.

`GET /__stub/requests` lists the rule hits and the count of model requests; it never returns prompt text.
"""
import http.server
import json
import re
import socketserver
import sys
import threading
import uuid

THREAD_LINE = re.compile(r'conn_thread_read on thread (\S+?)\.(?:\s|$)')
TOOL_PREFIX = 'toolu_proof_'
SHELL_TOOLS = ('Bash', 'bash', 'shell', 'shell_command')


def _texts(message):
    content = message.get('content')
    if isinstance(content, str):
        return [content]
    if not isinstance(content, list):
        return []
    return [block.get('text', '') for block in content
            if isinstance(block, dict) and block.get('type') == 'text' and isinstance(block.get('text'), str)]


def _tool_results(message):
    content = message.get('content')
    if not isinstance(content, list):
        return []
    return [block for block in content if isinstance(block, dict) and block.get('type') == 'tool_result']


def _prompts(messages):
    """The user prompts of the conversation in order: user messages with text and no tool result."""
    return ['\n'.join(_texts(m)) for m in messages
            if isinstance(m, dict) and m.get('role') == 'user' and _texts(m) and not _tool_results(m)]


def run_id(messages):
    """The Conn run ID of the latest prompt, or None when the relay named no thread in it."""
    prompts = _prompts(messages)
    if not prompts:
        return None
    found = THREAD_LINE.search(prompts[-1])
    if not found:
        return None
    thread = found.group(1)
    line = f'conn_thread_read on thread {thread}.'
    ordinal = sum(1 for prompt in prompts if line in prompt)
    return f'run:{thread}:{ordinal}'


def shell_tool(body):
    names = [tool.get('name') for tool in body.get('tools') or [] if isinstance(tool, dict)]
    return next((name for name in SHELL_TOOLS if name in names), None)


def decide(body, rules):
    """What to answer: `('text', text, None)` or `('tool', tool name, {'command': ..., 'rule': id})`."""
    messages = body.get('messages') or []
    last = messages[-1] if messages and isinstance(messages[-1], dict) else {}
    if last.get('role') == 'user' and any(str(r.get('tool_use_id', '')).startswith(TOOL_PREFIX)
                                          for r in _tool_results(last)):
        failed = any(r.get('is_error') for r in _tool_results(last))
        return 'text', 'The proof edit failed.' if failed else 'Done.', None
    tool = shell_tool(body)
    prompts = _prompts(messages)
    # Only a prompt that is the newest message starts a scripted call, so a resumed conversation never replays one.
    if tool is None or not prompts or last.get('role') != 'user' or _tool_results(last):
        return 'text', 'OK.', None
    prompt = prompts[-1]
    for rule in rules:
        found = re.search(rule['when'], prompt)
        if not found:
            continue
        command = rule['run']
        turn = run_id(messages)
        if '{{RUN_ID}}' in command:
            if turn is None:
                return 'text', 'No Conn thread named in the prompt.', None
            command = command.replace('{{RUN_ID}}', turn)
        for name, value in found.groupdict().items():
            command = command.replace('{{' + name + '}}', value or '')
        return 'tool', tool, {'command': command, 'rule': rule['id']}
    return 'text', 'OK.', None


def message(body, kind, value, call):
    """The non-streaming Messages API reply."""
    if kind == 'tool':
        content = [{'type': 'tool_use', 'id': TOOL_PREFIX + uuid.uuid4().hex, 'name': value,
                    'input': {'command': call['command'], 'description': f"Proof edit {call['rule']}"}}]
        stop = 'tool_use'
    else:
        content = [{'type': 'text', 'text': value}]
        stop = 'end_turn'
    return {'id': 'msg_proof_' + uuid.uuid4().hex, 'type': 'message', 'role': 'assistant',
            'model': body.get('model') or 'proof-model', 'content': content, 'stop_reason': stop,
            'stop_sequence': None, 'usage': {'input_tokens': 1, 'output_tokens': 1}}


def events(reply):
    """The same reply as Messages API server-sent events."""
    start = {**reply, 'content': [], 'stop_reason': None}
    yield 'message_start', {'type': 'message_start', 'message': start}
    for index, block in enumerate(reply['content']):
        if block['type'] == 'tool_use':
            empty = {**block, 'input': {}}
            delta = {'type': 'input_json_delta', 'partial_json': json.dumps(block['input'])}
        else:
            empty = {'type': 'text', 'text': ''}
            delta = {'type': 'text_delta', 'text': block['text']}
        yield 'content_block_start', {'type': 'content_block_start', 'index': index, 'content_block': empty}
        yield 'content_block_delta', {'type': 'content_block_delta', 'index': index, 'delta': delta}
        yield 'content_block_stop', {'type': 'content_block_stop', 'index': index}
    yield 'message_delta', {'type': 'message_delta',
                            'delta': {'stop_reason': reply['stop_reason'], 'stop_sequence': None},
                            'usage': {'output_tokens': 1}}
    yield 'message_stop', {'type': 'message_stop'}


class State:
    def __init__(self, rules):
        self.rules = rules
        self.lock = threading.Lock()
        self.hits = {rule['id']: 0 for rule in rules}
        self.requests = 0


def handler(state):
    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = 'HTTP/1.1'

        def log_message(self, fmt, *args):
            pass

        def _json(self, status, document):
            data = json.dumps(document).encode()
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            path = self.path.split('?', 1)[0]
            if path == '/__stub/health':
                return self._json(200, {'ok': True})
            if path == '/__stub/requests':
                with state.lock:
                    return self._json(200, {'requests': state.requests, 'hits': dict(state.hits)})
            if path == '/v1/models':
                return self._json(200, {'object': 'list', 'data': [{'id': 'claude-opus-5-5', 'type': 'model'}]})
            return self._json(200, {})

        def do_POST(self):
            length = int(self.headers.get('Content-Length') or 0)
            raw = self.rfile.read(length) if length else b''
            path = self.path.split('?', 1)[0]
            if path == '/v1/messages/count_tokens':
                return self._json(200, {'input_tokens': 1})
            if path != '/v1/messages':
                return self._json(200, {})
            try:
                body = json.loads(raw or b'{}')
            except ValueError:
                return self._json(400, {'type': 'error', 'error': {'type': 'invalid_request_error',
                                                                   'message': 'invalid JSON'}})
            kind, value, call = decide(body, state.rules)
            with state.lock:
                state.requests += 1
                if call:
                    state.hits[call['rule']] += 1
            reply = message(body, kind, value, call)
            if not body.get('stream'):
                return self._json(200, reply)
            stream = ''.join(f'event: {name}\ndata: {json.dumps(data)}\n\n' for name, data in events(reply)).encode()
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.send_header('Content-Length', str(len(stream)))
            self.end_headers()
            self.wfile.write(stream)

        do_PUT = do_PATCH = do_DELETE = do_POST

    return Handler


def main(port, rules_file):
    with open(rules_file, encoding='utf-8') as file:
        rules = json.load(file)
    socketserver.ThreadingTCPServer.allow_reuse_address = True
    socketserver.ThreadingTCPServer.daemon_threads = True
    with socketserver.ThreadingTCPServer(('0.0.0.0', port), handler(State(rules))) as server:
        server.serve_forever()


if __name__ == '__main__':
    main(int(sys.argv[1]), sys.argv[2])

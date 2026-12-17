"""A scripted Anthropic Messages provider for task proofs. Standard library only.

The proof step `model_stub` copies this file to an inner guest and runs it as the AI Router's upstream
(`cliproxy_url`), so a task copy's Claude agent reaches it through the Router's forwarder. No real provider, key or
model is involved.

Each rule is `{"id", "when", "run"}`. A request whose latest user prompt matches the regular expression `when` (the
first matching rule wins) is answered with one call of the agent's shell tool running `run` in its own strict Bash
process (`bash -eu -o pipefail -c`), so a failed guard stops the script even though the agent's shell tool runs the
call inside an AND-list, where `set -e` has no effect; the tool's result is answered with a short closing text and
`end_turn`. Every other request, such as a title or a receipt nudge, gets a
short text and `end_turn`, so a turn without a matching rule ends without a receipt and the proof sees it.

`run` may use `{{RUN_ID}}`, the Conn run ID of the prompt (`run:{thread}:{ordinal}`: Conn numbers runs per thread and
the Orbit relay names the thread in every prompt it sends), and `{{name}}` for a named group of `when`. A value outside
`SAFE_VALUE` gets a text answer instead of a call.

A rule may carry `tools` instead of `run`: a list of 1 to 4 `{"name": tool name, "input": JSON object}` entries. A
matching prompt is then answered with ONE assistant message (`tool_use`) that holds one `tool_use` block per entry, in
order, each with its own ID, so a real agent gets parallel tool calls (a question and an approval at once). A request
that does not offer every named tool (a title or a summary request) gets text instead. The same
placeholders fill every string value of each `input`, nested ones included, under the same `SAFE_VALUE` rule. The agent
may answer some or all of the IDs: any request whose newest message carries a result of this provider's IDs gets the
closing text and `end_turn`. A rule counts one hit per match, whichever form it has.

Contextual messages are not conversational turns: a `system` message and a user message whose every text block is a
`<system-reminder>`, as the agent sends beside a first prompt, a reviewer prompt or a follow-up. A reminder block inside
a prompt's own message is left out of its text too.

A request body comes framed by `Content-Length` or by `Transfer-Encoding: chunked`, as the Gateway forwards it; the
reader bounds lines, chunks and the body, and refuses both framings at once, other codings, duplicate or malformed
framing and a body cut short with a 400 (413 when too large) that closes the connection and counts no request.

`GET /__stub/requests` lists the rule hits (every rule, keys sorted, so `"hits": {...}` matches the whole map exactly)
and the count of model requests; it never returns prompt text.
"""
import http.server
import json
import re
import shlex
import socketserver
import sys
import threading
import uuid

THREAD_LINE = re.compile(r'conn_thread_read on thread (\S+?)\.(?:\s|$)')
TOOL_PREFIX = 'toolu_proof_'
SHELL_TOOLS = ('Bash', 'bash', 'shell', 'shell_command')
CONTEXT_BLOCK = re.compile(r'\s*<system-reminder>.*</system-reminder>\s*', re.S)
SAFE_VALUE = re.compile(r'[A-Za-z0-9:._/-]*')
STRICT_BASH = ('bash', '-eu', '-o', 'pipefail', '-c')
MAX_BODY = 64 * 1024 * 1024
MAX_LINE = 4096
MAX_TRAILERS = 64
CHUNK_SIZE = re.compile(rb'([0-9A-Fa-f]{1,16})(?:[ \t]*;[^\r\n]*)?')


class Framing(Exception):
    """A request body the provider will not read: `status` is 400, or 413 when too large."""

    def __init__(self, message, status=400):
        super().__init__(message)
        self.status = status


def _line(stream):
    """One CRLF-terminated line without its CRLF."""
    line = stream.readline(MAX_LINE + 1)
    if not line:
        raise Framing('the body ended early')
    if len(line) > MAX_LINE:
        raise Framing('a chunk line is too long')
    if not line.endswith(b'\r\n'):
        raise Framing('a chunk line lacks CRLF' if line.endswith(b'\n') else 'the body ended early')
    return line[:-2]


def _exactly(stream, size):
    data = stream.read(size)
    if len(data) != size:
        raise Framing('the body ended early')
    return data


def read_body(headers, stream):
    """The request body framed by `Content-Length` or `Transfer-Encoding: chunked`; raises `Framing`."""
    codings = headers.get_all('Transfer-Encoding') or []
    lengths = headers.get_all('Content-Length') or []
    if codings and lengths:
        raise Framing('Transfer-Encoding and Content-Length together')
    if codings:
        if len(codings) != 1 or codings[0].strip().lower() != 'chunked':
            raise Framing('only Transfer-Encoding: chunked is read')
        body = bytearray()
        while True:
            found = CHUNK_SIZE.fullmatch(_line(stream))
            if not found:
                raise Framing('a chunk size is malformed')
            size = int(found.group(1), 16)
            if len(body) + size > MAX_BODY:
                raise Framing('the body is too large', 413)
            if size == 0:
                break
            body += _exactly(stream, size)
            if _exactly(stream, 2) != b'\r\n':
                raise Framing('a chunk lacks its CRLF')
        for _ in range(MAX_TRAILERS + 1):
            if not _line(stream):
                return bytes(body)
        raise Framing('too many trailer lines')
    if not lengths:
        return b''
    if len(lengths) != 1 or not re.fullmatch(r'[0-9]{1,20}', lengths[0].strip()):
        raise Framing('Content-Length is malformed')
    size = int(lengths[0])
    if size > MAX_BODY:
        raise Framing('the body is too large', 413)
    return _exactly(stream, size)


def _all_texts(message):
    content = message.get('content')
    if isinstance(content, str):
        return [content]
    if not isinstance(content, list):
        return []
    return [block.get('text', '') for block in content
            if isinstance(block, dict) and block.get('type') == 'text' and isinstance(block.get('text'), str)]


def _texts(message):
    """The message's text blocks without the contextual reminder blocks."""
    return [text for text in _all_texts(message) if not CONTEXT_BLOCK.fullmatch(text)]


def _tool_results(message):
    content = message.get('content')
    if not isinstance(content, list):
        return []
    return [block for block in content if isinstance(block, dict) and block.get('type') == 'tool_result']


def _contextual(message):
    """A system message, or a user message that only carries reminder blocks: not a conversational turn."""
    if message.get('role') == 'system':
        return True
    return (message.get('role') == 'user' and not _tool_results(message) and bool(_all_texts(message))
            and not _texts(message))


def _conversation(messages):
    """The conversational messages in order, without contextual ones."""
    return [m for m in messages if isinstance(m, dict) and not _contextual(m)]


def _is_prompt(message):
    return message.get('role') == 'user' and bool(_texts(message)) and not _tool_results(message)


def _prompts(messages):
    """The user prompts of the conversation in order: user messages with text and no tool result."""
    return ['\n'.join(_texts(m)) for m in _conversation(messages) if _is_prompt(m)]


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


def offered_tools(body):
    """The names of the tools the request offers the model."""
    return {tool.get('name') for tool in body.get('tools') or [] if isinstance(tool, dict)}


def shell_tool(body):
    names = [tool.get('name') for tool in body.get('tools') or [] if isinstance(tool, dict)]
    return next((name for name in SHELL_TOOLS if name in names), None)


class Refusal(Exception):
    """A rule whose placeholders cannot be filled with plain values: `str(error)` is the text answer."""


def _strings(node):
    """Every string value of a JSON document, nested lists and objects included."""
    if isinstance(node, str):
        yield node
    elif isinstance(node, list):
        for item in node:
            yield from _strings(item)
    elif isinstance(node, dict):
        for item in node.values():
            yield from _strings(item)


def _fill(node, replacements):
    """`node` with every string value's placeholders replaced, in order; other values are kept."""
    if isinstance(node, str):
        for placeholder, value in replacements:
            node = node.replace(placeholder, value)
        return node
    if isinstance(node, list):
        return [_fill(item, replacements) for item in node]
    if isinstance(node, dict):
        return {key: _fill(item, replacements) for key, item in node.items()}
    return node


def _replacements(texts, found, messages):
    """The (placeholder, value) pairs for a rule whose string values are `texts`; raises `Refusal`."""
    pairs = []
    if any('{{RUN_ID}}' in text for text in texts):
        turn = run_id(messages)
        if turn is None:
            raise Refusal('No Conn thread named in the prompt.')
        if not SAFE_VALUE.fullmatch(turn):
            raise Refusal('The Conn run ID is not a plain value.')
        pairs.append(('{{RUN_ID}}', turn))
    for name, value in found.groupdict().items():
        if not SAFE_VALUE.fullmatch(value or ''):
            raise Refusal(f'The value of {name} is not a plain value.')
        pairs.append(('{{' + name + '}}', value or ''))
    return pairs


def decide(body, rules):
    """What to answer: `('text', text, None)`, `('tool', tool name, {'command': ..., 'rule': id})` for a `run` rule or
    `('tools', None, {'tools': [{'name': ..., 'input': {...}}, ...], 'rule': id})` for a `tools` rule."""
    messages = _conversation(body.get('messages') or [])
    last = messages[-1] if messages else {}
    if last.get('role') == 'user' and any(str(r.get('tool_use_id', '')).startswith(TOOL_PREFIX)
                                          for r in _tool_results(last)):
        failed = any(r.get('is_error') for r in _tool_results(last))
        return 'text', 'The proof edit failed.' if failed else 'Done.', None
    tool = shell_tool(body)
    prompts = _prompts(messages)
    # Only a prompt that is the newest message starts a scripted call, so a resumed conversation never replays one.
    if not prompts or not _is_prompt(last):
        return 'text', 'OK.', None
    prompt = prompts[-1]
    for rule in rules:
        found = re.search(rule['when'], prompt)
        if not found:
            continue
        calls = rule.get('tools')
        # A side request (a title, a summary) offers no tools: it gets text, never a scripted call.
        if calls is None and tool is None:
            return 'text', 'OK.', None
        if calls is not None and not {call['name'] for call in calls} <= offered_tools(body):
            return 'text', 'OK.', None
        try:
            if calls is None:
                pairs = _replacements([rule['run']], found, messages)
                return 'tool', tool, {'command': strict(_fill(rule['run'], pairs)), 'rule': rule['id']}
            pairs = _replacements(list(_strings([call['input'] for call in calls])), found, messages)
        except Refusal as refusal:
            return 'text', str(refusal), None
        return 'tools', None, {'tools': [{'name': call['name'], 'input': _fill(call['input'], pairs)}
                                         for call in calls], 'rule': rule['id']}
    return 'text', 'OK.', None


def strict(script):
    """One shell command that runs `script` in its own strict Bash process, whatever list the caller wraps it in."""
    return shlex.join(STRICT_BASH) + ' ' + shlex.quote(script)


def message(body, kind, value, call):
    """The non-streaming Messages API reply."""
    if kind == 'tool':
        content = [{'type': 'tool_use', 'id': TOOL_PREFIX + uuid.uuid4().hex, 'name': value,
                    'input': {'command': call['command'], 'description': f"Proof edit {call['rule']}"}}]
        stop = 'tool_use'
    elif kind == 'tools':
        content = [{'type': 'tool_use', 'id': TOOL_PREFIX + uuid.uuid4().hex, 'name': entry['name'],
                    'input': entry['input']} for entry in call['tools']]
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

        def _json(self, status, document, sort_keys=False, close=False):
            data = json.dumps(document, sort_keys=sort_keys).encode()
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            if close:
                self.close_connection = True
                self.send_header('Connection', 'close')
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            path = self.path.split('?', 1)[0]
            if path == '/__stub/health':
                return self._json(200, {'ok': True})
            if path == '/__stub/requests':
                with state.lock:
                    return self._json(200, {'requests': state.requests, 'hits': dict(state.hits)}, sort_keys=True)
            if path == '/v1/models':
                return self._json(200, {'object': 'list', 'data': [{'id': 'claude-opus-5-5', 'type': 'model'}]})
            return self._json(200, {})

        def do_POST(self):
            try:
                raw = read_body(self.headers, self.rfile)
            except Framing as error:
                return self._json(error.status, {'type': 'error', 'error': {'type': 'invalid_request_error',
                                                                            'message': str(error)}}, close=True)
            path = self.path.split('?', 1)[0]
            if path == '/v1/messages/count_tokens':
                return self._json(200, {'input_tokens': 1})
            if path != '/v1/messages':
                return self._json(200, {})
            try:
                body = json.loads(raw or b'{}')
            except ValueError:
                body = None
            if not isinstance(body, dict):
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

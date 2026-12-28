"""A scripted Anthropic Messages provider for task proofs. Standard library only.

A proof runs it in a guest as the AI Router's upstream (`cliproxy_url`), so an Instance's agent reaches it through the
Router's forwarder. No real provider, key or model is involved.

usage: scripted_model.py PORT RULES, where RULES is a JSON file with the list of rules. It refuses a list that
`rule_problems` finds fault with, so a proof never waits for an answer no rule can give.

An edit rule is `{"id", "when", "run"}`. A request whose latest user prompt matches the regular expression `when` (the
first matching rule wins) is answered with one call of the agent's shell tool running `run` in its own strict Bash
process (`bash -eu -o pipefail -c`), so a failed guard stops the script even though the agent's shell tool runs the
call inside an AND-list, where `set -e` has no effect; the tool's result is answered with a short closing text and
`end_turn`. Every other request, such as a title or a receipt nudge, gets a
short text and `end_turn`, so a turn without a matching rule ends without a receipt and the proof sees it.

A review rule names the required markers in `review`. Read the committed proof page with the reviewer tool,
then approve through the receipt tool only if that read returned every marker. Count one hit per review prompt.
An optional `finding` text turns missing markers into a change request instead: one numbered finding whose resolution
condition is the markers on that page. A repair review gives each finding its prompt lists an outcome from the same
read: `resolved` with an approval, else `still_blocking`. So a proof can drive a loop that converges or stops.

A rule may instead be `{"id", "when", "ask"}`, `ask` being `{"question", "options", "approve"}`: the answer is one
assistant message with two calls the agent runs side by side, the `AskUserQuestion` tool asking `question` with the
option labels `options` (two to four), then the shell tool running the plain command `approve` as it is. A permission
`ask` rule for that exact command makes the agent ask for an approval while the question is open, so a proof sees a
question and an approval pending at once. A request that offers no `AskUserQuestion` tool gets a text answer.

A failure rule is `{"id", "when", "fail"}`: a matching prompt is refused with the HTTP error status `fail` (400 to 599) and a
synthetic error, so a proof sees what a failed turn leaves behind. An agent repeats a 408, 409, 429 or 5xx by itself, and
each request counts as one hit.

`run` may use `{{HANDOFF_ID}}`, the receipt UUID of this prompt, and `{{name}}` for a named group of `when`. A missing
or ambiguous handoff or a group outside `SAFE_VALUE` gets a text answer instead of a call.

Contextual messages are not conversational turns: a `system` message and a user message whose every text block is a
`<system-reminder>`, as the agent sends beside a first prompt, a reviewer prompt or a follow-up. A reminder block inside
a prompt's own message is left out of its text too.

A request body comes framed by `Content-Length` or by `Transfer-Encoding: chunked`, as the Hub forwards it; the
reader bounds lines, chunks and the body, and refuses both framings at once, other codings, duplicate or malformed
framing and a body cut short with a 400 (413 when too large) that closes the connection and counts no request.

`GET /__stub/requests` lists the rule hits (every rule, keys sorted, so `"hits": {...}` matches the whole map exactly) and
the count of model requests; it never returns prompt text.

`GET /__stub/models` lists the scripted calls oldest first as `{"effort", "model", "rule"}`: the `model` and the effort
(`output_config.effort`; null when none) the request named, so a proof sees which model and effort a turn reached the
provider with. A `POST /v1/responses` (the Codex driver) is listed too, with rule `responses` and `reasoning.effort`,
and gets no scripted answer. It holds no prompt text and keeps at most 1000 calls.

`/v8/management/config/access/api-keys` is the Router's list of client keys, replaced as a whole under `If-Match`, so the
Hub can give each node its own key.
"""
import http.server
import json
import re
import shlex
import socketserver
import sys
import threading
import uuid

HANDOFF_LINE = re.compile(r'^Receipt handoff ID: (\S+)$', re.MULTILINE)
TOOL_PREFIX = 'toolu_proof_'
SHELL_TOOLS = ('Bash', 'bash', 'shell', 'shell_command')
# The unresolved findings of a repair review, as Orbit lists them.
UNRESOLVED = re.compile(r'^- Unresolved findings \((\d+)\)\. New ones start at F\d+:\n((?:  .*\n?)*)', re.MULTILINE)
FINDING_LINE = re.compile(r'^  - (F[1-9][0-9]*) \[', re.MULTILINE)
REVIEW_READ = 'mcp__conn__orbit_review_read'
REVIEW_RECEIPT = 'mcp__conn__orbit_review_receipt'
PAGE = {'view': 'file', 'path': 'public/orbit-proof.html'}
QUESTION_TOOL = 'AskUserQuestion'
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


def tool_names(body):
    return [tool.get('name') for tool in body.get('tools') or [] if isinstance(tool, dict)]


def shell_tool(body):
    names = tool_names(body)
    return next((name for name in SHELL_TOOLS if name in names), None)


def decide(body, rules):
    """Answer an edit, ask or read-only review, continuing only a matching proof page read."""
    messages = _conversation(body.get('messages') or [])
    last = messages[-1] if messages else {}
    results = _tool_results(last)
    if last.get('role') == 'user' and any(str(r.get('tool_use_id', '')).startswith(TOOL_PREFIX) for r in results):
        if any(r.get('is_error') for r in results):
            return 'text', 'The proof edit failed.', None
        if (len(results) != 1 or len(messages) < 3 or messages[-2].get('role') != 'assistant'
                or not any(isinstance(block, dict) and block.get('type') == 'tool_use'
                           and block.get('name') == REVIEW_READ and block.get('input') == PAGE
                           and block.get('id') == results[0]['tool_use_id'] for block in messages[-2]['content'])):
            return 'text', 'Done.', None
        last = messages[-3]
    if not _is_prompt(last):
        return 'text', 'OK.', None
    prompt = '\n'.join(_texts(last))
    for rule in rules:
        found = re.search(rule['when'], prompt)
        if not found:
            continue
        if 'fail' in rule:
            return 'fail', rule['fail'], {'rule': rule['id']}
        script = rule.get('run', '')
        if 'review' in rule or '{{HANDOFF_ID}}' in script:
            ids = HANDOFF_LINE.findall(prompt)
            if len(ids) != 1 or not re.fullmatch(r'[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}', ids[0]):
                return 'text', 'Expected one receipt handoff UUID.', None
            script = script.replace('{{HANDOFF_ID}}', ids[0])
        if 'review' in rule:
            commit = found.groupdict().get('commit', '')
            if not re.fullmatch('[0-9a-f]{40}', commit) or not {REVIEW_READ, REVIEW_RECEIPT} <= set(tool_names(body)):
                return 'text', 'Missing candidate or review tools.', None
            if not results:
                return 'tool', REVIEW_READ, {'input': PAGE, 'rule': rule['id']}
            try:
                page = json.loads(''.join(_texts(results[0])))['text']
            except (ValueError, KeyError, TypeError):
                return 'text', 'No proof page.', None
            earlier = unresolved(prompt)
            if not isinstance(page, str) or earlier is None:
                return 'text', 'Unreadable page or finding list.', None
            complete = all(marker in page for marker in rule['review'])
            if not complete and 'finding' not in rule:
                return 'text', 'Missing proof markers.', None
            receipt = {'handoff_id': ids[0], 'commit': commit, 'blocking_findings': []}
            if earlier:
                outcome = 'resolved' if complete else 'still_blocking'
                receipt['finding_outcomes'] = [{'id': finding, 'outcome': outcome,
                                                'evidence': 'Read the markers on the checked page.'} for finding in earlier]
            if complete:
                receipt.update(verdict='approved', title='Add the proof markers', body='Synthetic proof edit.',
                               objective_evidence=[{'id': 'tests',
                                                    'evidence': 'Verified both markers on the checked page.'}])
            else:
                receipt['verdict'] = 'changes_requested'
                if not earlier:
                    receipt['blocking_findings'] = [{
                        'id': 'F1', 'category': 'outcome_missing', 'description': rule['finding'],
                        'resolution_condition': f"{PAGE['path']} contains {', '.join(rule['review'])}."}]
            return 'tool', REVIEW_RECEIPT, {'input': receipt, 'rule': rule['id']}
        tool = shell_tool(body)
        if results or tool is None:
            return 'text', 'OK.', None
        if 'ask' in rule:
            if QUESTION_TOOL not in tool_names(body):
                return 'text', 'No question tool offered.', None
            return 'ask', tool, {'ask': rule['ask'], 'rule': rule['id']}
        for name, value in found.groupdict().items():
            if not SAFE_VALUE.fullmatch(value or ''):
                return 'text', f'The value of {name} is not a plain value.', None
            script = script.replace('{{' + name + '}}', value or '')
        return 'tool', tool, {'command': strict(script), 'rule': rule['id']}
    return 'text', 'OK.', None


def unresolved(prompt):
    """The finding IDs the prompt asks to decide, or None when the list does not hold as many as it says."""
    lists = UNRESOLVED.findall(prompt)
    if not lists:
        return []
    count, lines = lists[0]
    ids = FINDING_LINE.findall(lines)
    return ids if len(lists) == 1 and len(ids) == int(count) == len(set(ids)) else None


def strict(script):
    """One shell command that runs `script` in its own strict Bash process, whatever list the caller wraps it in."""
    return shlex.join(STRICT_BASH) + ' ' + shlex.quote(script)


def message(body, kind, value, call):
    """The non-streaming Messages API reply."""
    if kind == 'tool':
        content = [{'type': 'tool_use', 'id': TOOL_PREFIX + uuid.uuid4().hex, 'name': value,
                    'input': call.get('input') or {'command': call['command'], 'description': f"Proof edit {call['rule']}"}}]
        stop = 'tool_use'
    elif kind == 'ask':
        ask = call['ask']
        question = {'question': ask['question'], 'header': 'Proof', 'multiSelect': False,
                    'options': [{'label': label, 'description': label} for label in ask['options']]}
        content = [{'type': 'tool_use', 'id': TOOL_PREFIX + uuid.uuid4().hex, 'name': QUESTION_TOOL,
                    'input': {'questions': [question]}},
                   {'type': 'tool_use', 'id': TOOL_PREFIX + uuid.uuid4().hex, 'name': value,
                    'input': {'command': ask['approve'], 'description': f"Proof approval {call['rule']}"}}]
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


MAX_CALLS = 1000


def requested_effort(body):
    """The effort the agent asked for, or None when it sent none: `output_config.effort` in a Messages request (the
    Claude driver) or `reasoning.effort` in a Responses request (the Codex driver)."""
    for key in ('output_config', 'reasoning'):
        config = body.get(key)
        effort = config.get('effort') if isinstance(config, dict) else None
        if isinstance(effort, str):
            return effort
    return None


def ask_problems(ask):
    """What is wrong with an `ask` rule's body: a question with two to four option labels and the command to approve."""
    if not isinstance(ask, dict) or set(ask) != {'question', 'options', 'approve'}:
        return ['ask must have exactly question, options and approve']
    problems = []
    if not isinstance(ask['question'], str) or not ask['question'].strip():
        problems.append('ask.question must be a nonblank string')
    options = ask['options']
    if (not isinstance(options, list) or not 2 <= len(options) <= 4
            or not all(isinstance(label, str) and label.strip() for label in options)
            or len(set(options)) != len(options)):
        problems.append('ask.options must be two to four distinct nonblank labels')
    if not isinstance(ask['approve'], str) or not ask['approve'].strip() or '\n' in ask['approve']:
        problems.append('ask.approve must be one nonblank command line')
    return problems


def rule_problems(rules):
    if not isinstance(rules, list) or not rules:
        return ['rules must be a nonempty list']
    problems = []
    seen = set()
    for index, rule in enumerate(rules):
        if not isinstance(rule, dict) or set(rule) not in ({'id', 'when', 'run'}, {'id', 'when', 'ask'}, {'id', 'when', 'review'},
                                                              {'id', 'when', 'review', 'finding'},
                                                              {'id', 'when', 'fail'}):
            problems.append(f'rule {index} must have id, when and exactly one of run, ask, review or fail')
            continue
        if not isinstance(rule['id'], str) or not rule['id'] or rule['id'] in seen:
            problems.append(f'rule {index}: id must be a unique nonempty string')
        seen.add(rule['id'])
        try:
            re.compile(str(rule['when']))
        except re.error as error:
            problems.append(f"rule {rule['id']}: when is not a regular expression ({error})")
        if 'ask' in rule:
            problems.extend(f"rule {rule['id']}: {problem}" for problem in ask_problems(rule['ask']))
        elif 'review' in rule:
            markers = rule['review']
            if not isinstance(markers, list) or not markers or not all(isinstance(m, str) and m.strip() for m in markers):
                problems.append(f"rule {rule['id']}: review must list nonblank markers")
            if 'finding' in rule and (not isinstance(rule['finding'], str) or not rule['finding'].strip()):
                problems.append(f"rule {rule['id']}: finding must be nonblank text")
        elif 'fail' in rule:
            if type(rule['fail']) is not int or not 400 <= rule['fail'] <= 599:
                problems.append(f"rule {rule['id']}: fail must be an HTTP status from 400 to 599")
        elif not isinstance(rule['run'], str) or not rule['run'].strip():
            problems.append(f"rule {rule['id']}: run must be a nonblank shell script")
    return problems


CLIENT_KEYS = '/v8/management/config/access/api-keys'


class State:
    def __init__(self, rules):
        self.rules = rules
        self.lock = threading.Lock()
        self.hits = {rule['id']: 0 for rule in rules}
        self.requests = 0
        # One entry per scripted call, oldest first: the rule and the model and effort the request named.
        self.calls = []
        # Every version of the client keys.
        self.keys = [['proof-operator-key']]


def handler(state):
    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = 'HTTP/1.1'

        def log_message(self, fmt, *args):
            pass

        def _json(self, status, document, sort_keys=False, close=False, etag=None):
            data = json.dumps(document, sort_keys=sort_keys).encode()
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            if etag:
                self.send_header('ETag', f'"{etag}"')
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
            if path == '/__stub/models':
                with state.lock:
                    return self._json(200, {'calls': list(state.calls)}, sort_keys=True)
            if path == '/v1/models':
                return self._json(200, {'object': 'list', 'data': [{'id': 'claude-opus-5-5', 'type': 'model'}]})
            if path == CLIENT_KEYS:
                with state.lock:
                    return self._json(200, state.keys[-1], etag=len(state.keys))
            return self._json(200, {})

        def do_PUT(self):
            try:
                raw = read_body(self.headers, self.rfile)
            except Framing as error:
                return self._json(error.status, {'error': str(error)}, close=True)
            if self.path != CLIENT_KEYS:
                return self._json(404, {'error': 'not_found'})
            with state.lock:
                if self.headers.get('If-Match') != f'"{len(state.keys)}"':
                    return self._json(412, {'error': 'config changed'})
                state.keys.append(json.loads(raw))
                return self._json(200, {'status': 'ok'}, etag=len(state.keys))

        def do_POST(self):
            try:
                raw = read_body(self.headers, self.rfile)
            except Framing as error:
                return self._json(error.status, {'type': 'error', 'error': {'type': 'invalid_request_error',
                                                                            'message': str(error)}}, close=True)
            path = self.path.split('?', 1)[0]
            if path == '/v1/messages/count_tokens':
                return self._json(200, {'input_tokens': 1})
            if path == '/v1/responses':
                # A Codex-driver request is recorded (model and effort only) and gets no scripted answer.
                try:
                    body = json.loads(raw or b'{}')
                except ValueError:
                    body = None
                if isinstance(body, dict):
                    with state.lock:
                        if len(state.calls) < MAX_CALLS:
                            state.calls.append({'rule': 'responses', 'model': body.get('model'),
                                                'effort': requested_effort(body)})
                return self._json(200, {})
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
                if call and value != REVIEW_RECEIPT:
                    state.hits[call['rule']] += 1
                    if len(state.calls) < MAX_CALLS:
                        state.calls.append({'rule': call['rule'], 'model': body.get('model'),
                                            'effort': requested_effort(body)})
            if kind == 'fail':
                return self._json(value, {'type': 'error', 'error': {'type': 'api_error', 'message': 'Synthetic failure.'}})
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
    if problems := rule_problems(rules):
        raise SystemExit('; '.join(problems))
    socketserver.ThreadingTCPServer.allow_reuse_address = True
    socketserver.ThreadingTCPServer.daemon_threads = True
    with socketserver.ThreadingTCPServer(('0.0.0.0', port), handler(State(rules))) as server:
        server.serve_forever()


if __name__ == '__main__':
    main(int(sys.argv[1]), sys.argv[2])

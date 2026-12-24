#!/usr/bin/env python3
"""Control-versus-candidate check of an AI Router (CLIProxyAPI) release.

Runs inside the private root and loopback-only network that `check.sh` sets up. Each router
runs in turn against the same stand-in Claude, Codex, Antigravity and Grok services. For each
CLI the check lists the models, streams one turn the way that CLI asks for it, and records
the client version the router sends upstream. No vendor account, real key or egress is used.

Exit codes inside the root: 0 both routers passed, 10 the candidate failed where the control
passed, 2 setup, integrity, or a control failure (harness or stand-in drift).
"""
import argparse
import hashlib
import http.server
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tarfile
import threading
import time
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path

import yaml

VERSION_RE = re.compile(r'(?:0|[1-9][0-9]*)(?:[.](?:0|[1-9][0-9]*)){2}')
SHA256_RE = re.compile(r'[0-9a-f]{64}')
CLAUDE_CODE_RE = re.compile(r'claude-cli/((?:0|[1-9][0-9]*)(?:[.](?:0|[1-9][0-9]*)){2})')
REPOSITORY = 'router-for-me/CLIProxyAPI'
BINARY = 'cli-proxy-api'
PROVIDERS = ('claude', 'codex', 'antigravity', 'grok')
# Synthetic values only. Neither is a vendor key; the stand-ins accept nothing else.
CLIENT_KEY = 'synthetic-router-check-client-key'
UPSTREAM_KEY = 'synthetic-router-check-upstream-key'
SECRETS = (CLIENT_KEY, UPSTREAM_KEY)
READY_SECONDS = 60
REQUEST_SECONDS = 30


class CheckError(Exception):
    """Setup, integrity or isolation error (exit 2)."""


@dataclass(frozen=True)
class Release:
    version: str
    sha256: str

    @property
    def url(self) -> str:
        v = self.version
        return f'https://github.com/{REPOSITORY}/releases/download/v{v}/CLIProxyAPI_{v}_linux_amd64.tar.gz'


@dataclass
class Plan:
    """What both routers are checked with, read from the checkout under test."""
    models: dict[str, list[str]]
    claude_code: str
    codex: str
    grok: str
    agy: str


def sanitize(text: str, limit: int = 200) -> str:
    cleaned = str(text)
    for secret in SECRETS:
        cleaned = cleaned.replace(secret, '[REDACTED]')
    cleaned = re.sub(r'[\x00-\x1f\x7f]+', ' ', cleaned).strip()
    return (cleaned[: limit - 3] + '...') if len(cleaned) > limit else (cleaned or 'unknown')


def load_recipe(core_yaml: Path) -> tuple[Release, Plan]:
    """The approved router and models, and the CLI versions whose request shapes are replayed."""
    data = yaml.safe_load(core_yaml.read_text(encoding='utf-8'))
    try:
        router = data['approved']['ai-router']
        models = data['approved']['models']
        packages = data['packages']
    except (KeyError, TypeError) as error:
        raise CheckError(f'core.yaml lacks {error}') from None
    version, digest = str(router.get('version')), str(router.get('sha256'))
    if not VERSION_RE.fullmatch(version) or not SHA256_RE.fullmatch(digest):
        raise CheckError('core.yaml approved.ai-router needs a version and a lowercase SHA-256')
    control = Release(version, digest)
    if router.get('url') != control.url:
        raise CheckError('core.yaml approved.ai-router.url is not the release archive')
    chosen = {}
    for provider in PROVIDERS:
        ids = sorted(set((models.get(provider) or {}).values()))
        if not ids:
            raise CheckError(f'core.yaml approves no {provider} model to check')
        chosen[provider] = ids
    versions = {}
    for name in ('claude-code', 'codex', 'grok', 'agy'):
        value = str((packages.get(name) or {}).get('version'))
        if not VERSION_RE.fullmatch(value):
            raise CheckError(f'core.yaml has no {name} version')
        versions[name] = value
    return control, Plan(chosen, versions['claude-code'], versions['codex'], versions['grok'], versions['agy'])


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open('rb') as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b''):
            digest.update(chunk)
    return digest.hexdigest()


def stage_router(archive: Path, release: Release, dest: Path) -> Path:
    """Verify the archive digest, then extract only the regular `cli-proxy-api` file."""
    if not archive.is_file() or archive.is_symlink():
        raise CheckError(f'{release.version}: expected a regular archive')
    if sha256_file(archive) != release.sha256:
        raise CheckError(f'{release.version}: archive SHA-256 differs from the expected digest')
    dest.mkdir(parents=True, exist_ok=False)
    target = dest / BINARY
    try:
        with tarfile.open(archive, 'r:gz') as tar:
            members = tar.getmembers()
            for member in members:
                name = member.name.removeprefix('./')
                if name.startswith('/') or '..' in name.split('/') or not (member.isfile() or member.isdir()):
                    raise CheckError(f'{release.version}: unsafe archive entry')
            binaries = [m for m in members if m.name.removeprefix('./') == BINARY]
            if len(binaries) != 1 or not binaries[0].isfile():
                raise CheckError(f'{release.version}: archive has no single {BINARY} file')
            source = tar.extractfile(binaries[0])
            with source, target.open('xb') as out:
                shutil.copyfileobj(source, out)
    except (tarfile.TarError, OSError) as error:
        raise CheckError(f'{release.version}: cannot read archive: {sanitize(error)}') from None
    target.chmod(0o700)
    return target


# --- Stand-in vendor services -------------------------------------------------------------

def _sse(events: list[tuple[str | None, dict]]) -> bytes:
    out = []
    for name, data in events:
        if name:
            out.append(f'event: {name}')
        out.append('data: ' + json.dumps(data, separators=(',', ':')))
        out.append('')
    return ('\n'.join(out) + '\n').encode()


def anthropic_stream(model: str, text: list[str]) -> bytes:
    events = [('message_start', {'type': 'message_start', 'message': {
        'id': 'msg_proof', 'type': 'message', 'role': 'assistant', 'model': model, 'content': [],
        'stop_reason': None, 'stop_sequence': None, 'usage': {'input_tokens': 5, 'output_tokens': 1}}}),
        ('content_block_start', {'type': 'content_block_start', 'index': 0,
                                 'content_block': {'type': 'text', 'text': ''}})]
    events += [('content_block_delta', {'type': 'content_block_delta', 'index': 0,
                                        'delta': {'type': 'text_delta', 'text': part}}) for part in text]
    events += [('content_block_stop', {'type': 'content_block_stop', 'index': 0}),
               ('message_delta', {'type': 'message_delta', 'delta': {'stop_reason': 'end_turn', 'stop_sequence': None},
                                  'usage': {'output_tokens': len(text)}}),
               ('message_stop', {'type': 'message_stop'})]
    return _sse(events)


def responses_stream(model: str, text: list[str]) -> bytes:
    whole = ''.join(text)
    item = {'id': 'msg_proof', 'type': 'message', 'status': 'in_progress', 'role': 'assistant', 'content': []}
    done = dict(item, status='completed', content=[{'type': 'output_text', 'text': whole, 'annotations': []}])
    response = {'id': 'resp_proof', 'object': 'response', 'created_at': 1, 'status': 'in_progress',
                'model': model, 'output': []}
    usage = {'input_tokens': 5, 'input_tokens_details': {'cached_tokens': 0}, 'output_tokens': len(text),
             'output_tokens_details': {'reasoning_tokens': 0}, 'total_tokens': 5 + len(text)}
    part = {'item_id': 'msg_proof', 'output_index': 0, 'content_index': 0}
    events = [('response.created', {'type': 'response.created', 'response': response}),
              ('response.in_progress', {'type': 'response.in_progress', 'response': response}),
              ('response.output_item.added', {'type': 'response.output_item.added', 'output_index': 0, 'item': item}),
              ('response.content_part.added', dict(part, type='response.content_part.added',
                                                   part={'type': 'output_text', 'text': '', 'annotations': []}))]
    events += [('response.output_text.delta', dict(part, type='response.output_text.delta', delta=d)) for d in text]
    events += [('response.output_text.done', dict(part, type='response.output_text.done', text=whole)),
               ('response.content_part.done', dict(part, type='response.content_part.done',
                                                   part={'type': 'output_text', 'text': whole, 'annotations': []})),
               ('response.output_item.done', {'type': 'response.output_item.done', 'output_index': 0, 'item': done}),
               ('response.completed', {'type': 'response.completed', 'response': dict(
                   response, status='completed', output=[done], usage=usage)})]
    for number, (_, data) in enumerate(events):
        data['sequence_number'] = number
    return _sse(events)


def gemini_stream(model: str, text: list[str]) -> bytes:
    chunks = []
    for index, part in enumerate(text):
        candidate = {'content': {'role': 'model', 'parts': [{'text': part}]}}
        body = {'candidates': [candidate], 'modelVersion': model, 'responseId': 'proof'}
        if index == len(text) - 1:
            candidate['finishReason'] = 'STOP'
            body['usageMetadata'] = {'promptTokenCount': 5, 'candidatesTokenCount': len(text),
                                     'totalTokenCount': 5 + len(text)}
        chunks.append((None, {'response': body}))
    return _sse(chunks)


def turn_text(provider: str) -> list[str]:
    return [f'proof-{provider}', '-turn-', 'complete']


class StandIn:
    """One loopback vendor service. It records what the router sent, never the key itself."""

    def __init__(self, provider: str, models: list[str]):
        self.provider, self.models = provider, models
        self.requests: list[dict] = []
        self._lock = threading.Lock()
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = 'HTTP/1.1'

            def log_message(self, *_):
                pass

            def _handle(self):
                length = int(self.headers.get('Content-Length') or 0)
                raw = self.rfile.read(length) if length else b''
                try:
                    body = json.loads(raw) if raw else {}
                except ValueError:
                    body = {}
                status, content_type, data = parent.answer(self.command, self.path, body)
                credentials = ' '.join(filter(None, (self.headers.get('Authorization'),
                                                     self.headers.get('x-api-key'),
                                                     self.headers.get('x-goog-api-key'))))
                with parent._lock:
                    parent.requests.append({
                        'method': self.command,
                        'path': self.path.split('?', 1)[0],
                        'model': parent.model_of(self.path, body),
                        'stream': content_type == 'text/event-stream',
                        'user_agent': sanitize(self.headers.get('User-Agent') or '', 160),
                        'upstream_key': UPSTREAM_KEY in credentials,
                        'client_key': CLIENT_KEY in credentials or CLIENT_KEY.encode() in raw,
                    })
                self.send_response(status)
                self.send_header('Content-Type', content_type)
                self.send_header('Content-Length', str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            do_GET = do_POST = _handle

        class Server(http.server.ThreadingHTTPServer):
            daemon_threads = True

        self._httpd = Server(('127.0.0.1', 0), Handler)
        self.port = self._httpd.server_address[1]
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    @property
    def base(self) -> str:
        return f'http://127.0.0.1:{self.port}'

    def model_of(self, path: str, body: dict) -> str | None:
        if isinstance(body.get('model'), str):
            return body['model']
        match = re.search(r'/models/([^/:?]+):', path)
        return match.group(1) if match else None

    def answer(self, method: str, path: str, body: dict) -> tuple[int, str, bytes]:
        route = path.split('?', 1)[0]
        model = self.model_of(path, body) or self.models[0]
        as_json = lambda value: (200, 'application/json', json.dumps(value).encode())  # noqa: E731
        if method == 'GET' and route.endswith('/models'):
            return as_json({'object': 'list', 'has_more': False,
                            'data': [{'id': m, 'type': 'model', 'object': 'model', 'display_name': m,
                                      'owned_by': self.provider} for m in self.models],
                            'models': [{'slug': m, 'id': m, 'display_name': m} for m in self.models]})
        if method != 'POST':
            return 404, 'application/json', b'{}'
        # Any model is answered: the probe compares what the router asked for with what the CLI asked for.
        text = turn_text(self.provider)
        if self.provider == 'claude' and route.endswith('/messages/count_tokens'):
            return as_json({'input_tokens': 5})
        if self.provider == 'claude' and route.endswith('/messages'):
            return 200, 'text/event-stream', anthropic_stream(model, text)
        if self.provider in ('codex', 'grok') and route.endswith('/responses'):
            return 200, 'text/event-stream', responses_stream(model, text)
        if self.provider == 'antigravity':
            if 'streamGenerateContent' in route:
                return 200, 'text/event-stream', gemini_stream(model, text)
            if 'fetchAvailableModels' in route:
                return as_json({'models': {m: {'displayName': m, 'supportsThinking': True} for m in self.models}})
            if 'loadCodeAssist' in route:
                return as_json({'cloudaicompanionProject': 'proof-project', 'currentTier': {'id': 'standard-tier'}})
            return as_json({})
        return 404, 'application/json', b'{}'

    def reset(self) -> None:
        with self._lock:
            self.requests.clear()

    def seen(self) -> list[dict]:
        with self._lock:
            return list(self.requests)

    def __enter__(self):
        self._thread.start()
        return self

    def __exit__(self, *_):
        self._httpd.shutdown()
        self._httpd.server_close()


# --- Router ---------------------------------------------------------------------------------

def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return sock.getsockname()[1]


def router_config(port: int, auth_dir: Path, standins: dict[str, StandIn], plan: Plan) -> dict:
    """API-key upstreams on the stand-ins. Claude uses the Claude Code CLI fingerprint that
    subscription accounts get, so the stand-in sees the Claude Code version the router reports."""
    group = lambda provider, base, **key: [{  # noqa: E731
        'name': f'proof-{provider}', 'base-url': base,
        'models': [{'name': m} for m in plan.models[provider]],
        'keys': [dict({'api-key': UPSTREAM_KEY}, **key)],
    }]
    return {
        'config-version': 8,
        'server': {'host': '127.0.0.1', 'port': port},
        'management': {'allow-remote': False, 'secret-key': '', 'disable-control-panel': True},
        'access': {'api-keys': [CLIENT_KEY]},
        'oauth': {'auth-dir': str(auth_dir)},
        'requests': {'proxy-url': ''},
        'api-keys': {
            'claude': group('claude', standins['claude'].base,
                            **{'fingerprint-profile': 'claude-code-cli', 'cloak': {'mode': 'always'}}),
            'codex': group('codex', standins['codex'].base),
            'xai': group('grok', standins['grok'].base + '/v1'),
        },
    }


def antigravity_credential() -> dict:
    """A synthetic Antigravity sign-in that never needs a refresh during the check."""
    return {'type': 'antigravity', 'email': 'proof@example.invalid', 'project_id': 'proof-project',
            'access_token': UPSTREAM_KEY, 'refresh_token': UPSTREAM_KEY, 'expired': '2099-01-01T00:00:00Z',
            'expires_in': 3600, 'timestamp': int(time.time() * 1000)}


class Router:
    def __init__(self, binary: Path, work: Path, standins: dict[str, StandIn], plan: Plan):
        self.binary, self.work = binary, work
        self.port = free_port()
        auth = work / 'auths'
        auth.mkdir(parents=True, mode=0o700)
        (auth / 'antigravity-proof.json').write_text(json.dumps(antigravity_credential()))
        self.config = work / 'config.yaml'
        # JSON is YAML. The router reads it as its v8 configuration.
        self.config.write_text(json.dumps(router_config(self.port, auth, standins, plan), indent=2))
        self.env = {'PATH': '/usr/bin:/bin', 'HOME': str(work), 'TMPDIR': str(work),
                    'ANTIGRAVITY_MODEL_ENDPOINT_URL': standins['antigravity'].base}
        self.process: subprocess.Popen | None = None

    @property
    def base(self) -> str:
        return f'http://127.0.0.1:{self.port}'

    def __enter__(self):
        log = (self.work / 'router.log').open('wb')
        self.process = subprocess.Popen([str(self.binary), '-config', str(self.config), '-local-model'],
                                        cwd=self.work, env=self.env, stdin=subprocess.DEVNULL,
                                        stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        log.close()
        deadline = time.monotonic() + READY_SECONDS
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise CheckError(f'router exited with {self.process.returncode} before it was ready')
            try:
                if request(self.base + '/v1/models', headers=client_headers('check'))[0] == 200:
                    break
            except OSError:
                pass
            time.sleep(0.25)
        else:
            raise CheckError('router was not ready in time')
        return self

    def identity(self) -> str:
        assert self.process is not None
        return sha256_file(Path(f'/proc/{self.process.pid}/exe'))

    def __exit__(self, *_):
        if self.process and self.process.poll() is None:
            os.killpg(self.process.pid, signal.SIGTERM)
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                os.killpg(self.process.pid, signal.SIGKILL)
                self.process.wait()


# --- Probes ---------------------------------------------------------------------------------

def client_headers(cli: str, plan: Plan | None = None) -> dict[str, str]:
    """The headers each CLI sends to the AI Router. `check` is a client the router cannot identify."""
    headers = {'Authorization': f'Bearer {CLIENT_KEY}', 'Content-Type': 'application/json'}
    if cli == 'claude':
        headers.update({'x-api-key': CLIENT_KEY, 'anthropic-version': '2023-06-01', 'x-app': 'cli',
                        'User-Agent': f'claude-cli/{plan.claude_code} (external, cli)',
                        'anthropic-beta': 'claude-code-20250219,interleaved-thinking-2025-05-14'})
    elif cli == 'codex':
        headers.update({'originator': 'codex_cli_rs', 'version': plan.codex,
                        'User-Agent': f'codex_cli_rs/{plan.codex} (Ubuntu 24.4.0; x86_64) unknown'})
    elif cli == 'grok':
        headers['User-Agent'] = f'grok-cli/{plan.grok}'
    elif cli == 'antigravity':
        headers.update({'x-goog-api-key': CLIENT_KEY, 'User-Agent': f'antigravity/{plan.agy} linux/amd64'})
    else:
        headers.update({'anthropic-version': '2023-06-01', 'x-api-key': CLIENT_KEY,
                        'User-Agent': 'orbit-router-check/1'})
    return headers


def request(url: str, *, headers: dict[str, str], body: dict | None = None) -> tuple[int, str, bytes]:
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url, data=data, headers=headers, method='POST' if data else 'GET')
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=REQUEST_SECONDS) as response:
            return response.status, response.headers.get('Content-Type', ''), response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.headers.get('Content-Type', ''), error.read()


def sse_events(raw: bytes) -> list[dict]:
    events = []
    for line in raw.decode('utf-8', errors='replace').splitlines():
        if line.startswith('data:'):
            payload = line[5:].strip()
            if payload and payload != '[DONE]':
                try:
                    events.append(json.loads(payload))
                except ValueError:
                    events.append({'unparsed': True})
    return events


def streamed_text(cli: str, events: list[dict]) -> tuple[str, bool, int]:
    """The streamed answer, whether the stream ended the turn, and how many text deltas it took."""
    parts, finished = [], False
    for event in events:
        if cli == 'claude':
            if event.get('type') == 'content_block_delta':
                parts.append(event.get('delta', {}).get('text', ''))
            finished |= event.get('type') == 'message_stop'
        elif cli in ('codex', 'grok'):
            if event.get('type') == 'response.output_text.delta':
                parts.append(event.get('delta', ''))
            finished |= event.get('type') == 'response.completed'
        else:
            body = event.get('response', event)
            for candidate in body.get('candidates') or []:
                parts += [p.get('text', '') for p in candidate.get('content', {}).get('parts', []) if not p.get('thought')]
                finished |= candidate.get('finishReason') == 'STOP'
    return ''.join(parts), finished, len([p for p in parts if p])


def turn_request(cli: str, model: str, router: str) -> tuple[str, dict]:
    prompt = 'Reply with the stand-in answer.'
    if cli == 'claude':
        return f'{router}/v1/messages?beta=true', {
            'model': model, 'max_tokens': 256, 'stream': True,
            'messages': [{'role': 'user', 'content': [{'type': 'text', 'text': prompt}]}]}
    if cli in ('codex', 'grok'):
        return f'{router}/v1/responses', {
            'model': model, 'stream': True, 'store': False, 'instructions': 'Proof turn.',
            'input': [{'type': 'message', 'role': 'user', 'content': [{'type': 'input_text', 'text': prompt}]}]}
    return f'{router}/v1beta/models/{model}:streamGenerateContent?alt=sse', {
        'contents': [{'role': 'user', 'parts': [{'text': prompt}]}]}


@dataclass
class Side:
    version: str
    failures: list[str] = field(default_factory=list)
    client_versions: dict[str, str] = field(default_factory=dict)

    def fail(self, cli: str, code: str, expected: str, observed: str) -> None:
        self.failures.append(f'{cli} {code}(expected={sanitize(expected, 80)},observed={sanitize(observed, 80)})')


def listing_url(cli: str, router: str, plan: Plan) -> str:
    return f'{router}/v1/models?client_version={plan.codex}' if cli == 'codex' else f'{router}/v1/models'


def probe(router: str, standins: dict[str, StandIn], plan: Plan, side: Side) -> None:
    """List, stream one turn per CLI, and record the client version each stand-in received."""
    for cli in PROVIDERS:
        # Antigravity lists models through the Gemini route.
        url = f'{router}/v1beta/models' if cli == 'antigravity' else listing_url(cli, router, plan)
        try:
            status, _, raw = request(url, headers=client_headers(cli, plan))
        except OSError as error:
            status, raw = type(error).__name__, b''
        listed = raw.decode('utf-8', errors='replace')
        missing = [m for m in plan.models[cli] if f'"{m}"' not in listed and f'models/{m}"' not in listed]
        if status != 200 or missing:
            side.fail(cli, 'model-list', f'200 with {",".join(plan.models[cli])}',
                      f'{status} missing {",".join(missing) or "none"}')

        for model in plan.models[cli]:
            standin = standins[cli]
            standin.reset()
            url, body = turn_request(cli, model, router)
            try:
                status, content_type, raw = request(url, headers=client_headers(cli, plan), body=body)
            except OSError as error:
                side.fail(cli, 'turn', 'a streamed answer', f'{model} {type(error).__name__}')
                continue
            text, finished, deltas = streamed_text(cli, sse_events(raw))
            expected = ''.join(turn_text(cli))
            if status != 200 or 'text/event-stream' not in content_type:
                side.fail(cli, 'stream', '200 text/event-stream', f'{model} {status} {content_type}')
            elif text != expected or deltas < 2:
                side.fail(cli, 'answer', f'{expected} in >=2 deltas', f'{model} {deltas} deltas')
            elif not finished:
                side.fail(cli, 'completion', 'a terminal event', f'{model} none')
            upstream = [r for r in standin.seen() if r['method'] == 'POST' and r['stream']]
            if not upstream:
                side.fail(cli, 'upstream', f'one streamed request for {model}', 'none')
            # Antigravity may ask its service for a tiered ID of the same model, so only report it.
            elif cli != 'antigravity' and all(r['model'] != model for r in upstream):
                side.fail(cli, 'upstream-model', model, upstream[-1]['model'] or 'none')
            if any(r['client_key'] for r in standin.seen()):
                side.fail(cli, 'credential', 'only the upstream key upstream', 'the client key')
            if upstream and not all(r['upstream_key'] for r in upstream):
                side.fail(cli, 'credential', 'the configured upstream key', 'another credential')
            if upstream:
                side.client_versions.setdefault(cli, upstream[-1]['user_agent'])
                if cli == 'antigravity':
                    side.client_versions.setdefault('antigravity-upstream-model', upstream[-1]['model'] or 'none')

    # The Claude Code version the router reports for a client it cannot identify. A new Claude
    # model can require a minimum Claude Code version; compare this one with it.
    claude = standins['claude']
    claude.reset()
    url, body = turn_request('claude', plan.models['claude'][0], router)
    try:
        request(url, headers=client_headers('check'), body=body)
    except OSError:
        pass  # The stand-in still records what reached it.
    agents = [r['user_agent'] for r in claude.seen() if r['method'] == 'POST' and r['stream']]
    reported = next((m.group(1) for a in agents for m in [CLAUDE_CODE_RE.search(a)] if m), None)
    if reported is None:
        side.fail('claude', 'claude-code-version', 'claude-cli/<version> upstream', agents[-1] if agents else 'no request')
    else:
        side.client_versions['router-claude-code'] = reported


def run_side(label: str, binary: Path, release: Release, work: Path, standins: dict[str, StandIn], plan: Plan) -> Side:
    side = Side(release.version)
    expected = sha256_file(binary)
    with Router(binary, work / label, standins, plan) as router:
        if router.identity() != expected:
            raise CheckError(f'{label}: the running router is not the verified binary')
        probe(router.base, standins, plan, side)
        if router.process.poll() is not None:
            side.fail('router', 'exit', 'running through the check', str(router.process.returncode))
    return side


def verdict(control: Side, candidate: Side) -> int:
    """0 both pass; 10 a finding in the candidate; 2 the control failed, so the harness is suspect."""
    if control.failures:
        return 2
    return 10 if candidate.failures else 0


def report(control: Side, candidate: Side, code: int) -> dict:
    changed = {k: [control.client_versions.get(k), candidate.client_versions.get(k)]
               for k in sorted(set(control.client_versions) | set(candidate.client_versions))
               if control.client_versions.get(k) != candidate.client_versions.get(k)}
    return {
        'result': {0: 'passed', 10: 'candidate-failed', 2: 'control-failed'}[code],
        'evidence': 'isolated stand-in check: no vendor account, real key or egress',
        'control': {'version': control.version, 'failures': control.failures,
                    'client_versions': control.client_versions},
        'candidate': {'version': candidate.version, 'failures': candidate.failures,
                      'client_versions': candidate.client_versions},
        'client_version_changes': changed,
    }


def verify_isolation() -> None:
    if os.getuid() != 60001:
        raise CheckError('expected uid 60001')
    status = Path('/proc/self/status').read_text()
    if not re.search(r'^NoNewPrivs:\s+1$', status, re.M) or not re.search(r'^CapEff:\s+0+$', status, re.M):
        raise CheckError('expected NoNewPrivs and no capabilities')
    with socket.socket() as sock:
        sock.settimeout(2)
        try:
            sock.connect(('192.0.2.1', 443))
        except OSError:
            return
    raise CheckError('external network is reachable')


def run(args) -> int:
    control, plan = load_recipe(Path(args.core_yaml))
    if not VERSION_RE.fullmatch(args.candidate_version) or not SHA256_RE.fullmatch(args.candidate_sha256):
        raise CheckError('candidate needs a version and a lowercase SHA-256')
    candidate = Release(args.candidate_version, args.candidate_sha256)
    if candidate.version == control.version:
        raise CheckError('candidate is the approved version')
    verify_isolation()
    work = Path(args.work)
    binaries = {label: stage_router(Path(path), release, work / 'bin' / label)
                for label, path, release in (('control', args.control_archive, control),
                                             ('candidate', args.candidate_archive, candidate))}
    with StandIn('claude', plan.models['claude']) as claude, StandIn('codex', plan.models['codex']) as codex, \
            StandIn('antigravity', plan.models['antigravity']) as antigravity, \
            StandIn('grok', plan.models['grok']) as grok:
        standins = {'claude': claude, 'codex': codex, 'antigravity': antigravity, 'grok': grok}
        sides = {label: run_side(label, binaries[label], release, work, standins, plan)
                 for label, release in (('control', control), ('candidate', candidate))}
    code = verdict(sides['control'], sides['candidate'])
    print(json.dumps(report(sides['control'], sides['candidate'], code), indent=2))
    return code


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    show = sub.add_parser('print-control', help='Print the approved router version, SHA-256 and URL.')
    show.add_argument('core_yaml')
    check = sub.add_parser('run')
    for name in ('core-yaml', 'work', 'control-archive', 'candidate-archive', 'candidate-version',
                 'candidate-sha256'):
        check.add_argument(f'--{name}', required=True)
    args = parser.parse_args(argv)
    try:
        if args.command == 'print-control':
            control, _ = load_recipe(Path(args.core_yaml))
            print(f'{control.version}\t{control.sha256}\t{control.url}')
            return 0
        return run(args)
    except CheckError as error:
        print(f'CHECK ERROR {sanitize(error)}', file=sys.stderr)
        return 2


if __name__ == '__main__':
    sys.exit(main())

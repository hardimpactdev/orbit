#!/usr/bin/env python3
"""Control-versus-candidate check of an AI Router (CLIProxyAPI) release and of proposed models.

Runs inside the private root and loopback-only network that `check.sh` sets up. The control is
the approved router with the approved models. The candidate is another release, the proposed
models, or both; without another release the approved router runs again with the proposed
models. Each runs against fresh stand-in Claude, Codex, Antigravity and Grok services. For each
CLI the check lists the models, streams one turn per model the way that CLI asks for it, and
records the client version the router sends upstream. No vendor account, real key or egress is
used.

Exit codes inside the root: 0 both sides passed, 10 the candidate failed where the control
passed (it may not even start), 2 setup, integrity, or a control failure (harness or stand-in
drift).
"""
import argparse
import hashlib
import http.client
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
from contextlib import contextmanager
from dataclasses import dataclass, field, replace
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
MODEL_RE = re.compile(r'[A-Za-z0-9][A-Za-z0-9._-]{0,63}')
# The levels each CLI can offer, `none` included: it is a chosen level, not an omitted one.
LEVELS = {
    'claude': ('low', 'medium', 'high', 'xhigh', 'max'),
    'codex': ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra', 'persistent'),
    'antigravity': ('minimal', 'low', 'medium', 'high', 'xhigh', 'max'),
    'grok': ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'),
}
# What Codex puts on the wire for the levels it does not send by name.
CODEX_WIRE = {'ultra': 'max', 'persistent': 'disabled'}
# The list and the field each CLI reads its model IDs from. `crates/ai-forwarder/src/http.rs`
# filters the first two, and the Gemini API names a model `models/<id>`.
LISTING = {'claude': ('data', 'id'), 'codex': ('models', 'slug'),
           'antigravity': ('models', 'name'), 'grok': ('data', 'id')}
# Everything is on loopback. These bounds keep a hanging candidate inside check.sh's limit.
READY_SECONDS = 30
LISTING_SECONDS = 10
REQUEST_SECONDS = 10


class CheckError(Exception):
    """Setup, integrity or isolation error (exit 2)."""


class StartupFailure(Exception):
    """A verified router that does not start or serve: a finding about that router."""


@dataclass(frozen=True)
class Release:
    version: str
    sha256: str

    @property
    def url(self) -> str:
        v = self.version
        return f'https://github.com/{REPOSITORY}/releases/download/v{v}/CLIProxyAPI_{v}_linux_amd64.tar.gz'


@dataclass(frozen=True)
class Proposed:
    """A model that is not approved yet, with the effort levels its vendor documents."""
    provider: str
    model: str
    efforts: tuple[str, ...] = ()

    @classmethod
    def parse(cls, text: str) -> 'Proposed':
        """`PROVIDER=MODEL_ID[:LEVEL,LEVEL...]`"""
        provider, _, rest = text.partition('=')
        model, colon, levels = rest.partition(':')
        efforts = tuple(levels.split(',')) if colon else ()
        if provider not in PROVIDERS or not MODEL_RE.fullmatch(model):
            raise CheckError('--model needs PROVIDER=MODEL_ID[:LEVEL,LEVEL...]')
        if any(level not in LEVELS[provider] for level in efforts) or len(set(efforts)) != len(efforts):
            raise CheckError(f'--model {model}: unknown or repeated {provider} effort level')
        if provider == 'antigravity' and model.rpartition('-')[2] in LEVELS[provider]:
            raise CheckError('--model antigravity: give the ID agy lists and its levels, not a level variant')
        return cls(provider, model, efforts)

    def wire_efforts(self) -> list[str]:
        """The distinct levels as they go on the wire. agy sends Gemini's `thinkingLevel` in capitals.
        Grok 2.0.25 sends no field for `none`, which the turn without a level covers; the explicit
        value must survive the router too."""
        if self.provider == 'antigravity':
            return [level.upper() for level in self.efforts]
        wire = CODEX_WIRE if self.provider == 'codex' else {}
        return list(dict.fromkeys(wire.get(level, level) for level in self.efforts))


@dataclass
class Plan:
    """What a router is checked with: the approved models and the pinned CLI versions."""
    models: dict[str, list[str]]
    claude_code: str
    codex: str
    grok: str
    agy: str
    proposed: tuple[Proposed, ...] = ()

    def with_proposed(self, proposed: list[Proposed]) -> 'Plan':
        models = {p: list(ids) for p, ids in self.models.items()}
        for item in proposed:
            if item.model not in models[item.provider]:
                models[item.provider].append(item.model)
        return replace(self, models=models, proposed=tuple(proposed))

    def efforts(self, provider: str, model: str) -> list[str]:
        return next((p.wire_efforts() for p in self.proposed if (p.provider, p.model) == (provider, model)), [])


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


def plain_answer(provider: str, model: str, text: list[str]) -> dict:
    """The one JSON object a vendor returns for a turn that did not ask for a stream."""
    whole = ''.join(text)
    if provider == 'claude':
        return {'id': 'msg_proof', 'type': 'message', 'role': 'assistant', 'model': model,
                'content': [{'type': 'text', 'text': whole}], 'stop_reason': 'end_turn', 'stop_sequence': None,
                'usage': {'input_tokens': 5, 'output_tokens': len(text)}}
    if provider == 'antigravity':
        return {'response': {'candidates': [{'content': {'role': 'model', 'parts': [{'text': whole}]},
                                             'finishReason': 'STOP'}], 'modelVersion': model}}
    return {'id': 'resp_proof', 'object': 'response', 'created_at': 1, 'status': 'completed', 'model': model,
            'output': [{'id': 'msg_proof', 'type': 'message', 'status': 'completed', 'role': 'assistant',
                        'content': [{'type': 'output_text', 'text': whole, 'annotations': []}]}]}


def turn_text(provider: str) -> list[str]:
    return [f'proof-{provider}', '-turn-', 'complete']


class StandIn:
    """One loopback vendor service. It records what the router sent, never the key itself."""

    def __init__(self, provider: str, plan: Plan):
        self.provider, self.models = provider, plan.models[provider]
        # Google's service offers a model with levels as one variant per level. The router shows
        # agy the base ID and picks the variant from the request's level.
        variants = {m: plan.efforts(provider, m) if provider == 'antigravity' else [] for m in self.models}
        self.offered = [name for m, levels in variants.items()
                        for name in ([f'{m}-{level.lower()}' for level in levels] or [m])]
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
                        'effort': parent.effort_of(body),
                        'turn': parent.is_turn(self.command, self.path),
                        'stream': parent.asks_for_stream(self.path, body),
                        'user_agent': sanitize(self.headers.get('User-Agent') or '', 160),
                        'upstream_key': UPSTREAM_KEY in credentials,
                        'client_key': CLIENT_KEY in credentials or CLIENT_KEY.encode() in raw,
                    })
                try:
                    self.send_response(status)
                    self.send_header('Content-Type', content_type)
                    self.send_header('Content-Length', str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                except ConnectionError:
                    pass  # The router hung up. What it sent is already recorded.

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

    def effort_of(self, body: dict) -> str | None:
        """The level in the vendor's own field, or None when the request has none."""
        path = {'claude': ('output_config', 'effort'),
                'antigravity': ('request', 'generationConfig', 'thinkingConfig', 'thinkingLevel'),
                }.get(self.provider, ('reasoning', 'effort'))
        value = body
        for key in path:
            value = value.get(key) if isinstance(value, dict) else None
        return value if isinstance(value, str) else None

    def is_turn(self, method: str, path: str) -> bool:
        route = path.split('?', 1)[0]
        ends = {'claude': '/messages', 'antigravity': 'enerateContent'}.get(self.provider, '/responses')
        return method == 'POST' and route.endswith(ends)

    def asks_for_stream(self, path: str, body: dict) -> bool:
        """What the router asked for. Gemini has a streaming route, the others a flag in the body."""
        if self.provider == 'antigravity':
            return path.split('?', 1)[0].endswith(':streamGenerateContent')
        return body.get('stream') is True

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
        if self.is_turn(method, path):
            text = turn_text(self.provider)
            if not self.asks_for_stream(path, body):
                return as_json(plain_answer(self.provider, model, text))
            stream = {'claude': anthropic_stream, 'antigravity': gemini_stream}.get(self.provider, responses_stream)
            return 200, 'text/event-stream', stream(model, text)
        if self.provider == 'claude' and route.endswith('/messages/count_tokens'):
            return as_json({'input_tokens': 5})
        if self.provider == 'antigravity':
            if 'fetchAvailableModels' in route:
                return as_json({'models': {m: {'displayName': m, 'supportsThinking': True} for m in self.offered}})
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


@contextmanager
def stand_ins(plan: Plan):
    """Fresh vendor services for one side."""
    with StandIn('claude', plan) as claude, StandIn('codex', plan) as codex, \
            StandIn('antigravity', plan) as antigravity, StandIn('grok', plan) as grok:
        yield {'claude': claude, 'codex': codex, 'antigravity': antigravity, 'grok': grok}


# --- Router ---------------------------------------------------------------------------------

def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return sock.getsockname()[1]


def router_config(port: int, auth_dir: Path, standins: dict[str, StandIn], plan: Plan) -> dict:
    """API-key upstreams on the stand-ins. Claude uses the Claude Code CLI fingerprint that
    subscription accounts get, so the stand-in sees the Claude Code version the router reports.
    A proposed model carries its levels, as a catalogue entry would: 8.1.36 drops the effort of a
    Codex or Grok model whose levels it does not know. Antigravity's come from its service."""
    def model(provider: str, name: str) -> dict:
        levels = plan.efforts(provider, name)
        return {'name': name, 'thinking': {'levels': levels}} if levels else {'name': name}

    def group(provider: str, base: str, **key) -> list[dict]:
        return [{'name': f'proof-{provider}', 'base-url': base,
                 'models': [model(provider, m) for m in plan.models[provider]],
                 'keys': [dict({'api-key': UPSTREAM_KEY}, **key)]}]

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
        try:
            with (self.work / 'router.log').open('wb') as log:
                self.process = subprocess.Popen([str(self.binary), '-config', str(self.config), '-local-model'],
                                                cwd=self.work, env=self.env, stdin=subprocess.DEVNULL,
                                                stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        except OSError as error:
            raise StartupFailure(f'cannot run: {type(error).__name__}') from None
        try:
            self._wait_ready()
        except BaseException:
            self.stop()
            raise
        return self

    def _wait_ready(self) -> None:
        deadline = time.monotonic() + READY_SECONDS
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise StartupFailure(f'exited with {self.process.returncode} before it was ready')
            try:
                if request(self.base + '/v1/models', headers=client_headers('check'))[0] == 200:
                    return
            except OSError:
                pass
            time.sleep(0.25)
        raise StartupFailure('not ready in time')

    def identity(self) -> str:
        assert self.process is not None
        return sha256_file(Path(f'/proc/{self.process.pid}/exe'))

    def __exit__(self, *_):
        self.stop()

    def stop(self) -> None:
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
    except http.client.HTTPException as error:
        # A truncated or malformed answer is a failed request, like a dropped connection.
        raise ConnectionError(type(error).__name__) from None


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


def turn_request(cli: str, model: str, router: str, effort: str | None = None) -> tuple[str, dict]:
    prompt = 'Reply with the stand-in answer.'
    if cli == 'claude':
        return f'{router}/v1/messages?beta=true', {
            'model': model, 'max_tokens': 256, 'stream': True, **({'output_config': {'effort': effort}} if effort else {}),
            'messages': [{'role': 'user', 'content': [{'type': 'text', 'text': prompt}]}]}
    if cli in ('codex', 'grok'):
        return f'{router}/v1/responses', {
            'model': model, 'stream': True, 'store': False, 'instructions': 'Proof turn.',
            **({'reasoning': {'effort': effort}} if effort else {}),
            'input': [{'type': 'message', 'role': 'user', 'content': [{'type': 'input_text', 'text': prompt}]}]}
    return f'{router}/v1beta/models/{model}:streamGenerateContent?alt=sse', {
        'contents': [{'role': 'user', 'parts': [{'text': prompt}]}],
        **({'generationConfig': {'thinkingConfig': {'includeThoughts': True, 'thinkingLevel': effort}}} if effort else {})}


@dataclass
class Side:
    version: str
    failures: list[str] = field(default_factory=list)
    client_versions: dict[str, str] = field(default_factory=dict)
    upstream_models: dict[str, str] = field(default_factory=dict)

    def fail(self, cli: str, code: str, expected: str, observed: str) -> None:
        self.failures.append(f'{cli} {code}(expected={sanitize(expected, 80)},observed={sanitize(observed, 80)})')


def listing_url(cli: str, router: str, plan: Plan) -> str:
    if cli == 'antigravity':
        return f'{router}/v1beta/models'
    return f'{router}/v1/models?client_version={plan.codex}' if cli == 'codex' else f'{router}/v1/models'


def listed_models(cli: str, raw: bytes) -> set[str] | None:
    """The model IDs `cli` reads from its listing, or None for an answer it cannot read."""
    field_name, key = LISTING[cli]
    try:
        entries = json.loads(raw)[field_name]
        names = [entry[key] for entry in entries]
    except (ValueError, KeyError, TypeError):
        return None
    if not isinstance(entries, list) or not all(isinstance(name, str) for name in names):
        return None
    if cli == 'antigravity':
        return {name.removeprefix('models/') for name in names if name.startswith('models/')}
    return set(names)


def check_listing(cli: str, router: str, plan: Plan, side: Side) -> None:
    """A router registers its accounts just after it starts to serve, so give the list a moment."""
    deadline = time.monotonic() + LISTING_SECONDS
    while True:
        try:
            status, _, raw = request(listing_url(cli, router, plan), headers=client_headers(cli, plan))
        except OSError as error:
            side.fail(cli, 'model-list', '200', type(error).__name__)
            return
        listed = listed_models(cli, raw) if status == 200 else None
        missing = [m for m in plan.models[cli] if m not in (listed or ())]
        if not missing:
            return
        if time.monotonic() >= deadline:
            break
        time.sleep(0.25)
    if listed is None:
        side.fail(cli, 'model-list-shape', f'200 with {".".join(LISTING[cli])}', f'{status} without it')
    else:
        side.fail(cli, 'model-list', f'{".".join(LISTING[cli])} for every model', f'missing {",".join(missing)}')


def upstream_variant(cli: str, requested: str, upstream: str | None) -> str | None:
    """The level variant of `requested` that `upstream` names, '' for the same ID, None for another model."""
    if upstream == requested:
        return ''
    base, _, level = (upstream or '').rpartition('-')
    return level if cli == 'antigravity' and base == requested and level in LEVELS[cli] else None


def check_turn(cli: str, model: str, effort: str | None, router: str, standin: StandIn, plan: Plan, side: Side) -> bool:
    """One streamed turn. False when the router did not answer at all."""
    label = f'{model}@{effort}' if effort else model
    standin.reset()
    url, body = turn_request(cli, model, router, effort)
    try:
        status, content_type, raw = request(url, headers=client_headers(cli, plan), body=body)
    except OSError as error:
        side.fail(cli, 'turn', 'a streamed answer', f'{label} {type(error).__name__}')
        return False
    text, finished, deltas = streamed_text(cli, sse_events(raw))
    expected = ''.join(turn_text(cli))
    if status != 200 or 'text/event-stream' not in content_type:
        side.fail(cli, 'stream', '200 text/event-stream', f'{label} {status} {content_type}')
    elif text != expected or deltas < 2:
        side.fail(cli, 'answer', f'{expected} in >=2 deltas', f'{label} {deltas} deltas')
    elif not finished:
        side.fail(cli, 'completion', 'a terminal event', f'{label} none')

    seen = standin.seen()
    upstream = [r for r in seen if r['turn']]
    if len(upstream) != 1:
        side.fail(cli, 'upstream-turns', f'one request for {label}', str(len(upstream)))
    for sent in upstream:
        if not sent['stream']:
            side.fail(cli, 'upstream-stream', f'a streaming request for {label}', 'not streaming')
        variant = upstream_variant(cli, model, sent['model'])
        if variant is None or sent['model'] not in standin.offered:
            side.fail(cli, 'upstream-model', model, sent['model'] or 'none')
        elif effort and variant and variant != effort.lower():
            side.fail(cli, 'upstream-variant', label, sent['model'])
        # agy always sends a level, so without one only the other CLIs have something to preserve.
        if sent['effort'] != effort and (effort or cli != 'antigravity'):
            side.fail(cli, 'upstream-effort', f'{model}@{effort or "omitted"}', sent['effort'] or 'omitted')
    if any(r['client_key'] for r in seen):
        side.fail(cli, 'credential', 'only the upstream key upstream', 'the client key')
    if not all(r['upstream_key'] for r in upstream):
        side.fail(cli, 'credential', 'the configured upstream key', 'another credential')
    if upstream:
        side.client_versions.setdefault(cli, upstream[-1]['user_agent'])
        if upstream[-1]['model'] != model:
            side.upstream_models[label] = upstream[-1]['model'] or 'none'
    return True


def probe(router: str, standins: dict[str, StandIn], plan: Plan, side: Side) -> None:
    """List the models, stream one turn per CLI, model and proposed level, and record the client
    version each stand-in received."""
    for cli in PROVIDERS:
        check_listing(cli, router, plan, side)
        turns = [(model, effort) for model in plan.models[cli] for effort in (None, *plan.efforts(cli, model))]
        for model, effort in turns:
            # A router that stopped answering this CLI would only repeat the same timeout.
            if not check_turn(cli, model, effort, router, standins[cli], plan, side):
                break

    # The Claude Code version the router reports for a client it cannot identify. A new Claude
    # model can require a minimum Claude Code version; compare this one with it.
    claude = standins['claude']
    claude.reset()
    url, body = turn_request('claude', plan.models['claude'][0], router)
    try:
        request(url, headers=client_headers('check'), body=body)
    except OSError:
        pass  # The stand-in still records what reached it.
    agents = [r['user_agent'] for r in claude.seen() if r['turn']]
    reported = next((m.group(1) for a in agents for m in [CLAUDE_CODE_RE.search(a)] if m), None)
    if reported is None:
        side.fail('claude', 'claude-code-version', 'claude-cli/<version> upstream', agents[-1] if agents else 'no request')
    else:
        side.client_versions['router-claude-code'] = reported


def run_side(label: str, binary: Path, release: Release, work: Path, plan: Plan) -> Side:
    side = Side(release.version)
    expected = sha256_file(binary)
    try:
        with stand_ins(plan) as standins, Router(binary, work / label, standins, plan) as router:
            if router.identity() != expected:
                raise CheckError(f'{label}: the running router is not the verified binary')
            probe(router.base, standins, plan, side)
            if router.process.poll() is not None:
                side.fail('router', 'exit', 'running through the check', str(router.process.returncode))
    except StartupFailure as error:
        side.fail('router', 'startup', 'serving /v1/models', str(error))
    return side


def verdict(control: Side, candidate: Side) -> int:
    """0 both pass; 10 a finding in the candidate; 2 the control failed, so the harness is suspect."""
    if control.failures:
        return 2
    return 10 if candidate.failures else 0


def report(control: Side, candidate: Side, code: int, proposed: tuple[Proposed, ...] = ()) -> dict:
    changed = {k: [control.client_versions.get(k), candidate.client_versions.get(k)]
               for k in sorted(set(control.client_versions) | set(candidate.client_versions))
               if control.client_versions.get(k) != candidate.client_versions.get(k)}
    def describe(side: Side) -> dict:
        return {'version': side.version, 'failures': side.failures, 'client_versions': side.client_versions,
                'upstream_models': side.upstream_models}

    return {
        'result': {0: 'passed', 10: 'candidate-failed', 2: 'control-failed'}[code],
        'evidence': 'isolated stand-in check: no vendor account, real key or egress',
        'control': describe(control),
        'candidate': dict(describe(candidate), proposed_models=[
            {'provider': p.provider, 'model': p.model, 'efforts': list(p.efforts)} for p in proposed]),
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


def candidate_release(args, control: Release) -> Release:
    """The release under test: the given candidate, else the approved router for proposed models."""
    given = [args.candidate_archive, args.candidate_version, args.candidate_sha256]
    if not any(given):
        if not args.model:
            raise CheckError('give a candidate release, a --model, or both')
        return control
    if not all(given) or not VERSION_RE.fullmatch(args.candidate_version) \
            or not SHA256_RE.fullmatch(args.candidate_sha256):
        raise CheckError('candidate needs an archive, a version and a lowercase SHA-256')
    if args.candidate_version == control.version:
        raise CheckError('the candidate is the approved version; leave it out to check models on it')
    return Release(args.candidate_version, args.candidate_sha256)


def run(args) -> int:
    control, plan = load_recipe(Path(args.core_yaml))
    candidate = candidate_release(args, control)
    proposed = [Proposed.parse(text) for text in args.model]
    verify_isolation()
    work = Path(args.work)
    binary = stage_router(Path(args.control_archive), control, work / 'bin/control')
    other = binary if candidate == control else \
        stage_router(Path(args.candidate_archive), candidate, work / 'bin/candidate')
    # The control never sees a proposed model: a new model can need the candidate release.
    before = run_side('control', binary, control, work, plan)
    after = run_side('candidate', other, candidate, work, plan.with_proposed(proposed))
    code = verdict(before, after)
    print(json.dumps(report(before, after, code, tuple(proposed)), indent=2))
    return code


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    show = sub.add_parser('print-control', help='Print the approved router version, SHA-256 and URL.')
    show.add_argument('core_yaml')
    check = sub.add_parser('run')
    for name in ('core-yaml', 'work', 'control-archive'):
        check.add_argument(f'--{name}', required=True)
    for name in ('candidate-archive', 'candidate-version', 'candidate-sha256'):
        check.add_argument(f'--{name}')
    check.add_argument('--model', action='append', default=[], metavar='PROVIDER=ID[:LEVEL,...]')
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

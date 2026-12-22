#!/usr/bin/env python3
"""Isolated check for the 3 Swamp managed CLI verification cases.

Reuses the real Swamp proof loader (`swamp/proof/runner/spec.py`) and `node_sh`
assertion runner (`swamp/proof/runner/steps.py`) against the verified `core.yaml`
Claude Code, Codex, Antigravity and Grok inputs inside a no-privilege private root and loopback-only
network namespace.
"""
import argparse
import copy
import hashlib
import http.server
import json
import os
import posixpath
import re
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tarfile
import tempfile
import threading
import urllib.error
import urllib.request
import zlib
from dataclasses import dataclass
from pathlib import Path

import yaml

REPO_ROOT = Path(__file__).resolve().parents[3]
RUNNER_DIR = REPO_ROOT / 'swamp/proof/runner'
if str(RUNNER_DIR) not in sys.path:
    sys.path.insert(0, str(RUNNER_DIR))

import spec as swamp_spec  # noqa: E402
import steps as swamp_steps  # noqa: E402

CASE_CODEX_CATALOG = ('swamp/proof/ai-router/setup.cases.yaml', 'forwarding-serves-codex-its-catalogue-in-a-dev-instance')
CASE_CLAUDE_COPY = ('swamp/proof/instance/create.cases.yaml', 'fresh-copy-runs-the-pinned-claude-code')
CASE_NESTED_GUESTS = ('swamp/proof/instance/create.cases.yaml', 'nested-default-staged-promoted-two-copies-retry-and-teardown')

LINUX = 'linux-x64'
DARWIN = 'darwin-arm64'
CODEX_TARGET = {LINUX: 'x86_64-unknown-linux-musl', DARWIN: 'aarch64-apple-darwin'}
PROVIDERS = ('claude-code', 'codex', 'agy', 'grok')
VERSION_RE = re.compile(r'(?:0|[1-9][0-9]*)(?:[.](?:0|[1-9][0-9]*)){2}')
SHA256_RE = re.compile(r'^[0-9a-f]{64}$')
EXPECTED_UID = 60001
FORWARDER_PORT = 8319
SYNTHETIC_TOKEN = 'synthetic-orbit-managed-cli-proof-token'


class CheckError(Exception):
    """Setup, pin, or isolation error (maps to exit 2)."""


class ProofFailure(Exception):
    """Assertion, runtime behavioral, or negative-control failure (maps to exit 1 via code 10)."""


@dataclass(frozen=True)
class Pin:
    name: str
    version: str
    url: str
    sha256: str
    platform: str

    @property
    def cli(self) -> str:
        return 'claude' if self.name == 'claude-code' else self.name

    @property
    def entry(self) -> str:
        return 'bin/codex' if self.name == 'codex' else self.cli


def _sanitize_reason(text: str, limit: int = 200) -> str:
    cleaned = str(text).replace(SYNTHETIC_TOKEN, '[REDACTED]')
    cleaned = re.sub(r'[\x00-\x1f\x7f]+', ' ', cleaned).strip()
    if len(cleaned) > limit:
        return cleaned[: limit - 3] + '...'
    return cleaned or 'unknown'


def _conn_path(runtime_root: Path) -> str:
    return f'{runtime_root}/bin:/usr/bin:/bin'


def _artifact_urls(name: str, version: str, linux_url: str) -> dict[str, str]:
    if name == 'claude-code':
        return {target: f'https://registry.npmjs.org/@anthropic-ai/claude-code-{target}/-/claude-code-{target}-{version}.tgz'
                for target in (LINUX, DARWIN)}
    if name == 'codex':
        return {target: f'https://github.com/openai/codex/releases/download/rust-v{version}/codex-package-{triple}.tar.gz'
                for target, triple in CODEX_TARGET.items()}
    if name == 'agy':
        base = f'https://storage.googleapis.com/antigravity-public/antigravity-cli/{version}-'
        build = linux_url.removeprefix(base).partition('/')[0]
        if not re.fullmatch('[0-9]{1,20}', build):
            raise CheckError('invalid Antigravity build')
        return {LINUX: f'{base}{build}/linux-x64/cli_linux_x64.tar.gz',
                DARWIN: f'{base}{build}/darwin-arm/cli_mac_arm64.tar.gz'}
    base = f'https://x.ai/cli/unified/agent-host-{version}'
    return {LINUX: f'{base}-linux-x86_64', DARWIN: f'{base}-macos-aarch64'}


def load_pins(core_yaml_path: Path, platform: str = LINUX) -> dict[str, Pin]:
    data = yaml.safe_load(core_yaml_path.read_text(encoding='utf-8'))
    if not isinstance(data, dict) or not isinstance(data.get('packages'), dict):
        raise CheckError('missing packages mapping')
    pins = {}
    for name in PROVIDERS:
        pkg = data['packages'].get(name)
        if not isinstance(pkg, dict) or not VERSION_RE.fullmatch(str(pkg.get('version'))):
            raise CheckError(f'missing or invalid {name} version')
        version = pkg['version']
        key = name.upper().replace('-', '_')
        keys = {LINUX: key, DARWIN: key + '_DARWIN_ARM64'}
        artifacts = pkg.get('artifacts')
        if not isinstance(artifacts, dict) or set(artifacts) != set(keys.values()):
            raise CheckError(f'{name}: expected Linux x64 and Darwin arm64 pair')
        if not all(isinstance(a, dict) for a in artifacts.values()):
            raise CheckError(f'{name}: invalid artifact')
        urls = _artifact_urls(name, version, str(artifacts[key].get('url')))
        for target, artifact in keys.items():
            art = artifacts[artifact]
            if art.get('url') != urls[target]:
                raise CheckError(f'{name}: unexpected {target} URL')
            if not isinstance(art.get('sha256'), str) or not SHA256_RE.fullmatch(art['sha256']):
                raise CheckError(f'{name}: invalid {target} sha256')
        if artifacts[key]['sha256'] == artifacts[keys[DARWIN]]['sha256']:
            raise CheckError(f'{name}: identical platform digests')
        pins[name] = Pin(name, version, urls[platform], artifacts[keys[platform]]['sha256'], platform)
    return pins


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with Path(path).open('rb') as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b''):
            h.update(chunk)
    return h.hexdigest()


def verify_sha256(path: Path, expected: str, label: str) -> None:
    if not path.is_file() or path.is_symlink():
        raise CheckError(f'{label}: expected regular archive at {path}')
    actual = sha256_file(path)
    if actual != expected:
        raise CheckError(f'{label}: sha256 mismatch (got {actual}, expected {expected})')


def _norm_tar_path(name: str) -> str:
    cleaned = name
    while cleaned.startswith('./'):
        cleaned = cleaned[2:]
    if cleaned.startswith('/'):
        raise ProofFailure(f'archive entry uses absolute path: {name!r}')
    parts = [p for p in cleaned.split('/') if p not in ('', '.')]
    if any(p == '..' for p in parts):
        raise ProofFailure(f'archive entry escapes root: {name!r}')
    return '/'.join(parts)


def validate_tarball_members(archive_path: Path, *, allow_in_root_symlinks: bool) -> list[str]:
    names: list[str] = []
    try:
        with tarfile.open(archive_path, mode='r:gz') as tf:
            for member in tf.getmembers():
                norm = _norm_tar_path(member.name)
                if member.isdev() or member.isfifo():
                    raise ProofFailure(f'archive entry has unsafe special file: {member.name!r}')
                if member.islnk():
                    raise ProofFailure(f'archive entry has disallowed hard link: {member.name!r} -> {member.linkname!r}')
                if member.issym():
                    if not allow_in_root_symlinks:
                        raise ProofFailure(f'archive entry has disallowed symlink: {member.name!r} -> {member.linkname!r}')
                    if member.linkname.startswith('/'):
                        raise ProofFailure(f'archive symlink uses absolute target: {member.name!r} -> {member.linkname!r}')
                    parent = posixpath.dirname(norm)
                    resolved = posixpath.normpath(posixpath.join(parent, member.linkname))
                    if resolved == '..' or resolved.startswith('../'):
                        raise ProofFailure(f'archive symlink escapes root: {member.name!r} -> {member.linkname!r}')
                if norm:
                    names.append(norm)
    except (tarfile.TarError, EOFError, zlib.error, OSError) as exc:
        raise ProofFailure(f'archive cannot be safely unpacked ({type(exc).__name__})') from exc
    return names


def _safe_extract(archive_path: Path, dest: Path, *, allow_in_root_symlinks: bool) -> list[str]:
    names = validate_tarball_members(archive_path, allow_in_root_symlinks=allow_in_root_symlinks)
    dest.mkdir(parents=True, exist_ok=True)
    try:
        with tarfile.open(archive_path, mode='r:gz') as tf:
            tf.extractall(path=dest, filter='data')
    except (tarfile.TarError, EOFError, zlib.error, OSError) as exc:
        raise ProofFailure(f'archive cannot be safely unpacked ({type(exc).__name__})') from exc
    return names


def _check_manifest(path: Path, expected: dict, label: str) -> list[str]:
    errors = _require_regular_file(path, executable=False, label=label)
    if errors:
        return errors
    try:
        data = json.loads(path.read_text(encoding='utf-8'))
    except (OSError, ValueError):
        return [f'{label}: invalid JSON']
    return [f'{label}: wrong {key}' for key, value in expected.items()
            if not isinstance(data, dict) or data.get(key) != value]


def install_managed_clis(runtime_root: Path, pins: dict[str, Pin], archives: dict[str, Path]) -> None:
    """Verify all bytes before unpacking into a fresh private runtime."""
    for name, pin in pins.items():
        verify_sha256(archives[name], pin.sha256, name)

    for name, pin in pins.items():
        release = runtime_root / pin.cli / pin.version
        release.mkdir(parents=True)
        if name == 'codex':
            _safe_extract(archives[name], release, allow_in_root_symlinks=True)
            continue
        binary = release / pin.entry
        if name == 'grok':
            shutil.copyfile(archives[name], binary)
        else:
            with tempfile.TemporaryDirectory(dir=release) as scratch:
                unpack = Path(scratch)
                _safe_extract(archives[name], unpack, allow_in_root_symlinks=False)
                if name == 'claude-code':
                    system, cpu = pin.platform.split('-')
                    errors = _check_manifest(unpack / 'package/package.json', {
                        'name': f'@anthropic-ai/claude-code-{pin.platform}', 'version': pin.version,
                        'os': [system], 'cpu': [cpu],
                    }, 'claude-manifest')
                    if errors:
                        raise ProofFailure(', '.join(errors))
                    source = unpack / 'package/claude'
                else:
                    source = unpack / 'antigravity'
                errors = _require_regular_file(source, executable=True, label=pin.cli)
                if errors:
                    raise ProofFailure(errors[0])
                source.rename(binary)
        binary.chmod(0o755)
    install_runtime_symlinks(runtime_root, pins)


def _atomic_symlink(link_path: Path, target: str) -> None:
    link_path.parent.mkdir(parents=True, exist_ok=True)
    if link_path.exists() or link_path.is_symlink():
        link_path.unlink()
    os.symlink(target, link_path)


def _runtime_links(root: Path, pins: dict[str, Pin]):
    for pin in pins.values():
        yield root / pin.cli / 'current', pin.version
        yield root / 'bin' / pin.cli, f'../{pin.cli}/current/{pin.entry}'
    yield root / 'current/bin', '../bin'


def install_runtime_symlinks(runtime_root: Path, pins: dict[str, Pin]) -> None:
    for link, target in _runtime_links(runtime_root, pins):
        _atomic_symlink(link, target)


def _require_regular_file(path: Path, *, executable: bool, label: str) -> list[str]:
    try:
        st = os.lstat(path)
    except OSError:
        return [f'{label}: missing {path}']
    if not stat.S_ISREG(st.st_mode):
        kind = 'directory' if stat.S_ISDIR(st.st_mode) else ('symlink' if stat.S_ISLNK(st.st_mode) else 'non-regular file')
        return [f'{label}: expected regular file at {path}, found {kind}']
    if executable and (st.st_mode & 0o111) == 0:
        return [f'{label}: expected executable file at {path} (mode {stat.S_IMODE(st.st_mode):04o})']
    return []


def _executables(pin: Pin) -> list[str]:
    if pin.name != 'codex':
        return [pin.entry]
    paths = [pin.entry, 'bin/codex-code-mode-host', 'bin/codex-exec-server',
             'codex-path/rg', 'codex-resources/voice/bin/codex-voice-host']
    if pin.platform == LINUX:
        paths.append('codex-resources/bwrap')
    return paths


def validate_binary_platforms(root: Path, pins: dict[str, Pin]) -> list[str]:
    """Inspect only the executable headers. Never start a Darwin binary."""
    failures = []
    for pin in pins.values():
        for rel in _executables(pin):
            with (root / pin.cli / pin.version / rel).open('rb') as binary:
                header = binary.read(64)
            if pin.platform == LINUX:
                # ELF64, little-endian, ET_EXEC or ET_DYN, EM_X86_64.
                valid = (len(header) == 64 and header.startswith(b'\x7fELF\x02\x01\x01')
                         and header[16:18] in (b'\x02\x00', b'\x03\x00') and header[18:20] == b'\x3e\x00')
            else:
                # MH_MAGIC_64, CPU_TYPE_ARM64, MH_EXECUTE.
                valid = (len(header) >= 32 and header.startswith(b'\xcf\xfa\xed\xfe\x0c\x00\x00\x01')
                         and header[12:16] == b'\x02\x00\x00\x00')
            if not valid:
                failures.append(f'{pin.cli}:{rel}: expected {pin.platform} executable')
    return failures


def validate_installed_packages(runtime_root: Path, pins: dict[str, Pin]) -> list[str]:
    failures = []
    for pin in pins.values():
        release = runtime_root / pin.cli / pin.version
        for rel in _executables(pin):
            failures.extend(_require_regular_file(release / rel, executable=True, label=f'{pin.cli}:{rel}'))
        if pin.name == 'codex':
            failures.extend(_check_manifest(release / 'codex-package.json', {
                'version': pin.version, 'target': CODEX_TARGET[pin.platform], 'entrypoint': pin.entry,
                'execServer': 'bin/codex-exec-server', 'pathDir': 'codex-path', 'resourcesDir': 'codex-resources',
            }, 'codex-manifest'))
            failures.extend(_check_manifest(release / 'codex-resources/voice/manifest.json', {
                'appVersion': pin.version, 'appTarget': CODEX_TARGET[pin.platform],
            }, 'codex:voice-manifest'))
    return failures


def validate_runtime_symlinks(runtime_root: Path, pins: dict[str, Pin]) -> list[str]:
    failures: list[str] = []
    for link_path, want_target in _runtime_links(runtime_root, pins):
        try:
            got_target = os.readlink(link_path)
        except OSError as exc:
            failures.append(f'symlink {link_path}: missing or not a symlink ({exc})')
            continue
        if got_target != want_target:
            failures.append(f'symlink {link_path}: points to {got_target!r}, expected {want_target!r}')

    for pin in pins.values():
        want_real = runtime_root / pin.cli / pin.version / pin.entry
        for folder in ('bin', 'current/bin'):
            link_path = runtime_root / folder / pin.cli
            got_real = Path(os.path.realpath(link_path))
            if got_real != want_real or not got_real.is_file():
                failures.append(f'symlink {link_path}: resolved to {got_real}, expected existing file {want_real}')
    return failures


def validate_layout(root: Path, pins: dict[str, Pin]) -> list[str]:
    # Check file kinds and links before opening executables. Never follow a bad link.
    errors = validate_installed_packages(root, pins) + validate_runtime_symlinks(root, pins)
    return errors or validate_binary_platforms(root, pins)


def verify_isolation(canary_path: str | None) -> dict:
    uid, euid = os.getuid(), os.geteuid()
    gid, egid = os.getgid(), os.getegid()
    if (uid, euid, gid, egid) != (EXPECTED_UID, EXPECTED_UID, EXPECTED_UID, EXPECTED_UID):
        raise CheckError(f'expected unprivileged uid/gid {EXPECTED_UID}, got {(uid, euid, gid, egid)}')

    status_text = Path('/proc/self/status').read_text(encoding='utf-8')
    status_fields = {}
    for line in status_text.splitlines():
        if ':' in line:
            k, v = line.split(':', 1)
            status_fields[k.strip()] = v.strip()
    if status_fields.get('NoNewPrivs') != '1':
        raise CheckError(f'expected NoNewPrivs=1, got {status_fields.get("NoNewPrivs")!r}')
    for cap in ('CapEff', 'CapPrm', 'CapInh', 'CapAmb', 'CapBnd'):
        if status_fields.get(cap) != '0000000000000000':
            raise CheckError(f'expected {cap}=0, got {status_fields.get(cap)!r}')

    try:
        os.setuid(0)
    except PermissionError:
        pass
    else:
        raise CheckError('setuid(0) unexpectedly succeeded')

    if not canary_path:
        raise CheckError('PROOF_CANARY environment variable is required inside isolated root')
    if Path(canary_path).exists():
        raise CheckError(f'external canary path is visible inside isolated root: {canary_path}')

    # Confirm non-loopback network is unreachable in the private loopback-only netns.
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        try:
            sock.connect(('192.0.2.1', 80))
        except OSError:
            non_loopback_blocked = True
        else:
            non_loopback_blocked = False
    finally:
        sock.close()
    if not non_loopback_blocked:
        raise CheckError('non-loopback route unexpectedly available in isolated netns')

    return {
        'uid': uid,
        'no_new_privs': True,
        'caps_zero': True,
        'canary_hidden': True,
        'loopback_only_net': True,
    }


def _find_case(loaded_spec, case_id: str):
    for case in loaded_spec.cases:
        if case.id == case_id:
            return case
    if case_id in loaded_spec.pending:
        return loaded_spec.pending[case_id]
    if case_id in loaded_spec.waiting:
        return loaded_spec.waiting[case_id]
    raise CheckError(f'unknown Swamp proof case: {case_id}')


def load_swamp_cases(repo_root: Path) -> dict:
    batches = repo_root / 'swamp/proof/batches.yaml'
    ai_spec = swamp_spec.load(repo_root / CASE_CODEX_CATALOG[0], batches)
    inst_spec = swamp_spec.load(repo_root / CASE_CLAUDE_COPY[0], batches)
    return {
        'codex_catalog': _find_case(ai_spec, CASE_CODEX_CATALOG[1]),
        'claude_copy': _find_case(inst_spec, CASE_CLAUDE_COPY[1]),
        'nested_guests': _find_case(inst_spec, CASE_NESTED_GUESTS[1]),
    }


def extract_http_stub_routes(codex_case) -> dict:
    for step in codex_case.setup:
        if step.name == 'http_stub' and step.args.get('as') == 'cliproxy':
            return copy.deepcopy(step.args['routes'])
    raise CheckError(f'{codex_case.id}: missing cliproxy http_stub setup step')


def extract_codex_inner_check_and_grep(codex_case) -> tuple[str, str]:
    stdin_text = codex_case.stages[0].act[0].args.get('stdin') or ''
    check_match = re.search(r"sh -c '\n(.*?)\n'", stdin_text, flags=re.DOTALL)
    if not check_match:
        raise CheckError(f'{codex_case.id}: could not extract inner sh -c check from act[0].stdin')
    grep_lines = [line for line in stdin_text.splitlines() if 'grep -o' in line and 'models' in line]
    if not grep_lines:
        raise CheckError(f'{codex_case.id}: could not extract models grep line from act[0].stdin')
    return check_match.group(1), grep_lines[-1]


def extract_claude_inner_script(claude_case) -> str:
    stdin_text = claude_case.stages[0].act[0].args.get('stdin') or ''
    match = re.search(r"INNER='\n(.*?)\n'", stdin_text, flags=re.DOTALL)
    if not match:
        raise CheckError(f'{claude_case.id}: could not extract INNER script from act[0].stdin')
    return match.group(1)


def extract_nested_guest_step_and_script(nested_case):
    for step in nested_case.stages[0].act:
        if step.name == 'node_sh' and 'codex-code-mode-host' in str(step.args.get('cmd', '')):
            cmd = str(step.args['cmd'])
            match = re.search(r"sh -c '\n(.*?)\n'\nGUEST", cmd, flags=re.DOTALL)
            if not match:
                raise CheckError(f'{nested_case.id}: could not extract inner guest script from node_sh cmd')
            return step, match.group(1)
    raise CheckError(f'{nested_case.id}: missing nested guest runtime node_sh step')


class _LocalFleet:
    """Minimal Fleet adapter for swamp/proof/runner/steps.py `node_sh`."""

    def __init__(self, env: dict[str, str] | None = None, cwd: str | None = None):
        self.env = env
        self.cwd = cwd

    def sh(self, node: str, cmd: str, timeout: int = 60, stdin_text: str | None = None):
        try:
            proc = subprocess.Popen(
                ['/bin/sh', '-c', cmd],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                env=self.env,
                cwd=self.cwd,
                start_new_session=True,
            )
        except OSError as exc:
            raise CheckError(f'failed to execute shell for {node}: {type(exc).__name__}') from exc

        try:
            stdout, stderr = proc.communicate(input=stdin_text, timeout=timeout)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            out, _ = proc.communicate()
            return subprocess.CompletedProcess(
                args=['/bin/sh', '-c', cmd],
                returncode=124,
                stdout=(out or '').replace(SYNTHETIC_TOKEN, '[REDACTED]'),
                stderr=f'command timed out after {timeout}s',
            )

        stdout = (stdout or '').replace(SYNTHETIC_TOKEN, '[REDACTED]')
        stderr = (stderr or '').replace(SYNTHETIC_TOKEN, '[REDACTED]')
        if proc.returncode < 0:
            sig_note = f'terminated by signal {-proc.returncode}'
            stderr = f'{sig_note}; {stderr.strip()}' if stderr.strip() else sig_note
        return subprocess.CompletedProcess(['/bin/sh', '-c', cmd], proc.returncode, stdout, stderr)


class _LocalRun:
    def __init__(self, fleet: _LocalFleet):
        self.fleet = fleet
        self.names: dict[str, str] = {}


def run_node_sh_assertions(step_args: dict, cmd: str, *, env: dict[str, str] | None = None,
                           cwd: str | None = None, stdin_text: str | None = None,
                           contains_override: list[str] | None = None,
                           timeout_override: int | None = None) -> tuple[list[str], str]:
    """Run `cmd` and evaluate it with the real `swamp/proof/runner/steps.py:node_sh`."""
    captured: dict[str, str] = {'stdout': ''}

    class _CapturingFleet(_LocalFleet):
        def sh(self, node: str, command: str, timeout: int = 60, stdin_text: str | None = None):
            done = super().sh(node, command, timeout=timeout, stdin_text=stdin_text)
            captured['stdout'] = done.stdout
            return done

    adapted = copy.deepcopy(step_args)
    adapted['cmd'] = cmd
    if stdin_text is not None:
        adapted['stdin'] = stdin_text
    else:
        adapted.pop('stdin', None)
    if contains_override is not None:
        adapted['contains'] = list(contains_override)
    if timeout_override is not None:
        adapted['timeout'] = timeout_override

    run = _LocalRun(_CapturingFleet(env=env, cwd=cwd))
    failures = swamp_steps.node_sh(run, adapted)
    return failures, captured['stdout']


def adapt_unprivileged_contains(contains: list[str]) -> tuple[list[str], list[str]]:
    """Strip only the `root ` owner prefix for unprivileged uid 60001 while keeping mode and path."""
    adapted: list[str] = []
    skipped_owner: list[str] = []
    for item in contains:
        text = str(item)
        if text.startswith('root '):
            skipped_owner.append(text)
            adapted.append(text[len('root '):])
        else:
            adapted.append(text)
    return adapted, skipped_owner


class LoopbackStubServer:
    """Loopback-only HTTP stub matching `swamp/proof/runner/steps.py` STUB_SERVER_CODE routing."""

    def __init__(self, routes: dict, port: int = 0):
        self.routes = copy.deepcopy(routes)
        self.recorded: list[dict] = []
        self.auth_headers: list[str | None] = []
        self._lock = threading.Lock()
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                pass

            def _handle(self):
                length = int(self.headers.get('Content-Length') or 0)
                raw = self.rfile.read(length).decode('utf-8', errors='replace') if length else ''
                if self.path == '/__stub/health':
                    self._send(200, {'ok': True})
                    return
                if self.path == '/__stub/requests':
                    with parent._lock:
                        payload = {'requests': list(parent.recorded)}
                    self._send(200, payload)
                    return
                with parent._lock:
                    path = self.path.replace(SYNTHETIC_TOKEN, '[REDACTED]')
                    parent.recorded.append({'method': self.command, 'path': path, 'body_len': len(raw)})
                    parent.auth_headers.append(self.headers.get('Authorization'))
                key = f'{self.command} {self.path}'
                spec_entry = parent.routes.get(key) or parent.routes.get(self.path) or parent.routes.get('*')
                if spec_entry is None:
                    self._send(404, {'error': 'stub route not matched', 'key': key})
                    return
                self._send(int(spec_entry.get('status', 200)), spec_entry.get('body', {}), spec_entry.get('headers') or {})

            def _send(self, status, body, headers=None):
                data = json.dumps(body).encode('utf-8') if not isinstance(body, str) else body.encode('utf-8')
                self.send_response(status)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(data)))
                for k, v in (headers or {}).items():
                    self.send_header(k, v)
                self.end_headers()
                self.wfile.write(data)

            do_GET = _handle
            do_POST = _handle
            do_PUT = _handle
            do_PATCH = _handle
            do_DELETE = _handle

        class _ReuseServer(http.server.ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._httpd = _ReuseServer(('127.0.0.1', port), Handler)
        self.port = self._httpd.server_address[1]
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    def __enter__(self):
        self._thread.start()
        return self

    def __exit__(self, exc_type, exc, tb):
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=5)


def render_orbit_codex_config(port: int) -> str:
    """Render simulated `/etc/codex/config.toml` mirroring `crates/ai-forwarder/src/files.rs:codex_config`."""
    return (
        '# Managed by Orbit.\n'
        'model_provider = "orbit"\n'
        'check_for_update_on_startup = false\n'
        '\n'
        '[model_providers.orbit]\n'
        'name = "Orbit"\n'
        f'base_url = "http://127.0.0.1:{port}/v1"\n'
        'wire_api = "responses"\n'
        'supports_websockets = false\n'
        '\n'
        '[model_providers.orbit.auth]\n'
        'command = "/bin/sh"\n'
        'args = ["-c", \'printf %s "$ROUTER_TOKEN"\']\n'
    )


def write_codex_config(config_path: Path, port: int) -> None:
    config_path.parent.mkdir(parents=True, exist_ok=True)
    config_path.write_text(render_orbit_codex_config(port), encoding='utf-8')
    os.chmod(config_path, 0o644)


def _clean_env(scratch_home: Path, path_value: str, extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {
        'HOME': str(scratch_home),
        'CODEX_HOME': str(scratch_home),
        'CLAUDE_CONFIG_DIR': str(scratch_home),
        'DISABLE_AUTOUPDATER': '1',
        'PATH': path_value,
    }
    if extra:
        env.update(extra)
    return env


def run_case_codex_catalog(codex_case, codex_pin: Pin, runtime_root: Path, config_path: Path,
                           *, routes_override: dict | None = None, port: int = FORWARDER_PORT,
                           act_contains_override: list[str] | None = None,
                           stub_expect_override: list[str] | None = None) -> dict:
    routes = extract_http_stub_routes(codex_case) if routes_override is None else routes_override
    inner_check, grep_line = extract_codex_inner_check_and_grep(codex_case)
    act_step = codex_case.stages[0].act[0]
    expect_config_step = codex_case.stages[0].expect[0]
    expect_stub_step = codex_case.stages[0].expect[1]

    with LoopbackStubServer(routes, port=port) as stub:
        write_codex_config(config_path, stub.port)
        with tempfile.TemporaryDirectory(prefix='codex-case-home-') as home_dir:
            home = Path(home_dir)
            act_cmd = (
                f'{inner_check}\n'
                'models=$(codex debug models 2>/dev/null) || echo codex-models-failed\n'
                f'{grep_line}\n'
            )
            act_failures, act_stdout = run_node_sh_assertions(
                act_step.args,
                act_cmd,
                env=_clean_env(home, _conn_path(runtime_root), {'ROUTER_TOKEN': SYNTHETIC_TOKEN}),
                cwd=str(home),
                contains_override=act_contains_override,
            )

        cfg_contains, skipped_owner = adapt_unprivileged_contains(expect_config_step.args.get('contains') or [])
        if stub.port != FORWARDER_PORT:
            cfg_contains = [item.replace(f':{FORWARDER_PORT}/v1', f':{stub.port}/v1') for item in cfg_contains]
        cfg_failures, _ = run_node_sh_assertions(
            expect_config_step.args,
            f'stat -c "%U %a" {config_path}; cat {config_path}',
            contains_override=cfg_contains,
        )

        # Fetch /__stub/requests via loopback with no proxy, then validate via real `steps.node_sh`.
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            with opener.open(f'http://127.0.0.1:{stub.port}/__stub/requests', timeout=5) as resp:
                stub_requests_body = resp.read().decode('utf-8')
        except (OSError, urllib.error.URLError) as exc:
            raise CheckError(f'loopback stub requests query failed ({type(exc).__name__})') from exc

        stub_contains = stub_expect_override if stub_expect_override is not None else expect_stub_step.args.get('contains')
        stub_failures, _ = run_node_sh_assertions(
            expect_stub_step.args,
            'cat',
            stdin_text=stub_requests_body,
            contains_override=stub_contains,
        )

        exact_expected_path = f'/v1/models?client_version={codex_pin.version}'
        exact_failures: list[str] = []
        if len(stub.recorded) != 1:
            exact_failures.append(f'stub expected exactly 1 request, got {len(stub.recorded)}: {stub.recorded}')
        else:
            req = stub.recorded[0]
            if req['method'] != 'GET' or req['path'] != exact_expected_path:
                exact_failures.append(f'stub expected GET {exact_expected_path}, got {req["method"]} {req["path"]}')
            if stub.auth_headers != [f'Bearer {SYNTHETIC_TOKEN}']:
                exact_failures.append('stub did not receive expected Bearer synthetic ROUTER_TOKEN')

        return {
            'case': codex_case.id,
            'act_failures': act_failures,
            'config_failures': cfg_failures,
            'stub_expect_failures': stub_failures,
            'exact_stub_failures': exact_failures,
            'recorded_requests': stub.recorded,
            'skipped_root_owner_checks': skipped_owner,
            'act_stdout': act_stdout.strip().splitlines(),
            'all_failures': act_failures + cfg_failures + stub_failures + exact_failures,
        }


def run_case_claude_copy(claude_case, runtime_root: Path, *, act_contains_override: list[str] | None = None) -> dict:
    act_step = claude_case.stages[0].act[0]
    expect_step = claude_case.stages[0].expect[0]
    inner_script = extract_claude_inner_script(claude_case)

    with tempfile.TemporaryDirectory(prefix='claude-case-home-') as home_dir:
        home = Path(home_dir)
        act_failures, act_stdout = run_node_sh_assertions(
            act_step.args,
            inner_script,
            env=_clean_env(home, _conn_path(runtime_root)),
            cwd=str(home),
            contains_override=act_contains_override,
        )

    exp_contains, skipped_owner = adapt_unprivileged_contains(expect_step.args.get('contains') or [])
    exp_failures, exp_stdout = run_node_sh_assertions(
        expect_step.args,
        str(expect_step.args['cmd']),
        contains_override=exp_contains,
    )

    return {
        'case': claude_case.id,
        'act_failures': act_failures,
        'expect_failures': exp_failures,
        'skipped_root_owner_checks': skipped_owner,
        'act_stdout': act_stdout.strip().splitlines(),
        'expect_stdout': exp_stdout.strip().splitlines(),
        'all_failures': act_failures + exp_failures,
    }


def run_case_nested_guests(nested_case, runtime_root: Path, *, contains_override: list[str] | None = None) -> dict:
    guest_step, guest_script = extract_nested_guest_step_and_script(nested_case)
    per_guest: dict[str, dict] = {}
    all_failures: list[str] = []

    for guest_label in ('instance-staged', 'instance-one'):
        with tempfile.TemporaryDirectory(prefix=f'nested-{guest_label}-') as home_dir:
            home = Path(home_dir)
            failures, stdout = run_node_sh_assertions(
                guest_step.args,
                guest_script,
                env=_clean_env(home, _conn_path(runtime_root)),
                cwd=str(home),
                contains_override=contains_override,
            )
            per_guest[guest_label] = {
                'failures': failures,
                'stdout': stdout.strip().splitlines(),
            }
            all_failures.extend(f'{guest_label}: {f}' for f in failures)

    return {
        'case': nested_case.id,
        'guests': per_guest,
        'all_failures': all_failures,
    }


def run_archive_safety_negatives() -> list[str]:
    failures: list[str] = []
    with tempfile.TemporaryDirectory(prefix='neg-tar-') as tmp:
        tmp_path = Path(tmp)

        claude_sym = tmp_path / 'claude-symlink.tgz'
        with tarfile.open(claude_sym, 'w:gz') as tf:
            info = tarfile.TarInfo('package/claude')
            info.type = tarfile.SYMTYPE
            info.linkname = '/bin/sh'
            tf.addfile(info)
        try:
            validate_tarball_members(claude_sym, allow_in_root_symlinks=False)
            failures.append('neg_archive_claude_symlink: symlink in Claude archive was not rejected')
        except ProofFailure as exc:
            if 'disallowed symlink' not in str(exc):
                failures.append(f'neg_archive_claude_symlink: unexpected reason: {exc}')

        codex_escape = tmp_path / 'codex-escape.tar.gz'
        with tarfile.open(codex_escape, 'w:gz') as tf:
            info = tarfile.TarInfo('bin/escape')
            info.type = tarfile.SYMTYPE
            info.linkname = '../../../etc/passwd'
            tf.addfile(info)
        try:
            validate_tarball_members(codex_escape, allow_in_root_symlinks=True)
            failures.append('neg_archive_codex_escape_symlink: escaping symlink in Codex archive was not rejected')
        except ProofFailure as exc:
            if 'escapes root' not in str(exc):
                failures.append(f'neg_archive_codex_escape_symlink: unexpected reason: {exc}')

        corrupt = tmp_path / 'corrupt.tar.gz'
        corrupt.write_bytes(b'not-a-valid-gzip-archive')
        try:
            validate_tarball_members(corrupt, allow_in_root_symlinks=True)
            failures.append('neg_archive_corrupt: corrupt archive was not rejected')
        except ProofFailure as exc:
            if 'cannot be safely unpacked' not in str(exc):
                failures.append(f'neg_archive_corrupt: unexpected reason: {exc}')

        dummy = tmp_path / 'dummy.tgz'
        dummy.write_bytes(b'not-the-pinned-archive')
        try:
            verify_sha256(dummy, '0' * 64, 'dummy')
            failures.append('neg_archive_digest: wrong sha256 was not rejected')
        except CheckError as exc:
            if 'sha256 mismatch' not in str(exc):
                failures.append(f'neg_archive_digest: unexpected reason: {exc}')
    return failures


def _missing_failures(node: str, needles: list[str]) -> list[str]:
    return [f'node_sh {node}: stdout missing {needle!r}' for needle in needles]


def _helper_missing_failures(node: str) -> list[str]:
    return [
        f"node_sh {node}: stdout missing 'code-mode-host=present'",
        f"node_sh {node}: stdout unexpectedly contains 'code-mode-host=missing'",
    ]


def _stale_needles(contains: list[str], pin_ver: str) -> tuple[list[str], list[str]]:
    orig = [str(x) for x in contains]
    stale = [x.replace(pin_ver, '0.0.0-stale') for x in orig]
    changed = [s for o, s in zip(orig, stale) if o != s]
    return stale, changed


def _check_codex_helper_mutation(cases: dict, pins: dict[str, Pin],
                                 runtime_root: Path, config_path: Path, *,
                                 port: int, expected_pkg_keyword: str) -> tuple[bool, str]:
    codex_pin = pins['codex']
    act1_node = cases['codex_catalog'].stages[0].act[0].args['on']
    guest_node = extract_nested_guest_step_and_script(cases['nested_guests'])[0].args['on']

    pkg_fails = validate_installed_packages(runtime_root, pins)
    pkg_ok = (
        len(pkg_fails) == 1
        and 'codex:bin/codex-code-mode-host' in pkg_fails[0]
        and expected_pkg_keyword in pkg_fails[0]
    )

    case1_res = run_case_codex_catalog(cases['codex_catalog'], codex_pin, runtime_root, config_path, port=port)
    want_case1 = _helper_missing_failures(act1_node)
    case1_ok = (
        case1_res['act_failures'] == want_case1
        and not case1_res['config_failures']
        and not case1_res['stub_expect_failures']
        and not case1_res['exact_stub_failures']
    )

    nested_res = run_case_nested_guests(cases['nested_guests'], runtime_root)
    want_nested = _helper_missing_failures(guest_node)
    nested_ok = all(g['failures'] == want_nested for g in nested_res['guests'].values())

    detail = (
        f'pkg_ok={pkg_ok} ({len(pkg_fails)}), '
        f'case1_ok={case1_ok} ({case1_res["act_failures"]}), '
        f'nested_ok={nested_ok} ({len(nested_res["all_failures"])})'
    )
    return pkg_ok and case1_ok and nested_ok, detail


def run_negative_controls(cases: dict, pins: dict[str, Pin],
                          runtime_root: Path, config_path: Path,
                          *, port: int = FORWARDER_PORT,
                          baseline_failures: list[str] | None = None) -> dict[str, dict]:
    claude_pin, codex_pin = pins['claude-code'], pins['codex']
    results: dict[str, dict] = {}

    def record(name: str, passed: bool, detail: str) -> None:
        results[name] = {'passed': passed, 'detail': detail}

    orig_config = config_path.read_text(encoding='utf-8') if config_path.exists() else None
    act1_step = cases['codex_catalog'].stages[0].act[0]
    stub_step = cases['codex_catalog'].stages[0].expect[1]
    act2_step = cases['claude_copy'].stages[0].act[0]
    guest_step, _ = extract_nested_guest_step_and_script(cases['nested_guests'])

    try:
        # 0. Establish unmutated input passes before judging mutations
        if baseline_failures is None:
            baseline_failures = (
                validate_installed_packages(runtime_root, pins)
                + validate_runtime_symlinks(runtime_root, pins)
                + run_case_codex_catalog(cases['codex_catalog'], codex_pin, runtime_root, config_path, port=port)['all_failures']
                + run_case_claude_copy(cases['claude_copy'], runtime_root)['all_failures']
                + run_case_nested_guests(cases['nested_guests'], runtime_root)['all_failures']
            )
        baseline_ok = not baseline_failures
        record(
            'unmutated_baseline',
            baseline_ok,
            'unmutated layout and all 3 cases passed' if baseline_ok else f'baseline_failures={len(baseline_failures)}',
        )

        if not baseline_ok:
            return results

        # 1. Wrong stub route / mismatched client_version
        wrong_routes = {
            'GET /v1/models?client_version=0.0.0-wrong': {
                'status': 200,
                'body': {'models': [{'slug': 'proof-codex-model'}]},
            },
            '*': {'status': 200, 'body': {}},
        }
        wrong_route_res = run_case_codex_catalog(
            cases['codex_catalog'],
            codex_pin,
            runtime_root,
            config_path,
            routes_override=wrong_routes,
            port=port,
            stub_expect_override=['/v1/models?client_version=0.0.0-wrong'],
        )
        slug_missing = f"node_sh {act1_step.args['on']}: stdout missing '\"slug\":\"proof-codex-model\"'"
        allowed_wrong_act = {
            slug_missing,
            f"node_sh {act1_step.args['on']}: stdout unexpectedly contains 'codex-models-failed'",
        }
        wrong_act_ok = (
            slug_missing in wrong_route_res['act_failures']
            and set(wrong_route_res['act_failures']).issubset(allowed_wrong_act)
        )
        wrong_stub_ok = wrong_route_res['stub_expect_failures'] == _missing_failures(
            stub_step.args['on'],
            ['/v1/models?client_version=0.0.0-wrong'],
        )
        wrong_rest_ok = not wrong_route_res['config_failures'] and not wrong_route_res['exact_stub_failures']
        record(
            'wrong_stub_route_version',
            wrong_act_ok and wrong_stub_ok and wrong_rest_ok,
            f'act_ok={wrong_act_ok} ({wrong_route_res["act_failures"]}), '
            f'stub_ok={wrong_stub_ok} ({wrong_route_res["stub_expect_failures"]}), '
            f'rest_ok={wrong_rest_ok}',
        )

        # 2. Stale case expectation version (reuses the same full case runners; fails ONLY on stale version needles)
        stale1, changed1 = _stale_needles(act1_step.args.get('contains') or [], codex_pin.version)
        res_stale1 = run_case_codex_catalog(
            cases['codex_catalog'],
            codex_pin,
            runtime_root,
            config_path,
            port=port,
            act_contains_override=stale1,
        )
        stale1_ok = (
            bool(changed1)
            and not any('proof-codex-model' in s for s in changed1)
            and res_stale1['act_failures'] == _missing_failures(act1_step.args['on'], changed1)
            and not res_stale1['config_failures']
            and not res_stale1['stub_expect_failures']
            and not res_stale1['exact_stub_failures']
        )

        stale2, changed2 = _stale_needles(act2_step.args.get('contains') or [], claude_pin.version)
        res_stale2 = run_case_claude_copy(cases['claude_copy'], runtime_root, act_contains_override=stale2)
        stale2_ok = (
            bool(changed2)
            and res_stale2['act_failures'] == _missing_failures(act2_step.args['on'], changed2)
            and not res_stale2['expect_failures']
        )

        stale3, changed3 = _stale_needles(guest_step.args.get('contains') or [], codex_pin.version)
        res_stale3 = run_case_nested_guests(cases['nested_guests'], runtime_root, contains_override=stale3)
        want_stale3 = _missing_failures(guest_step.args['on'], changed3)
        stale3_ok = bool(changed3) and all(g['failures'] == want_stale3 for g in res_stale3['guests'].values())

        record(
            'stale_case_version_expectation',
            stale1_ok and stale2_ok and stale3_ok,
            f'case1_ok={stale1_ok} ({len(res_stale1["act_failures"])}), '
            f'case2_ok={stale2_ok} ({len(res_stale2["act_failures"])}), '
            f'case3_ok={stale3_ok} ({len(res_stale3["all_failures"])})',
        )

        # 3 & 4. Helper removal and helper replaced with executable directory (mode 0755)
        helper_path = runtime_root / 'codex' / codex_pin.version / 'bin' / 'codex-code-mode-host'
        backup_dir = Path(tempfile.mkdtemp(prefix='helper-backup-'))
        backup_path = backup_dir / 'codex-code-mode-host'
        try:
            shutil.move(str(helper_path), str(backup_path))
            removed_ok, removed_detail = _check_codex_helper_mutation(
                cases, pins, runtime_root, config_path,
                port=port, expected_pkg_keyword='missing',
            )
            record('helper_removed', removed_ok, removed_detail)

            # Directory with mode 0755 passes shell `[ -x ]`, must still be rejected by package validator!
            helper_path.mkdir(mode=0o755)
            os.chmod(helper_path, 0o755)
            dir_fails = validate_installed_packages(runtime_root, pins)
            dir_ok = (
                len(dir_fails) == 1
                and 'codex:bin/codex-code-mode-host' in dir_fails[0]
                and 'directory' in dir_fails[0]
            )
            record('helper_is_directory', dir_ok, f'dir_fails={dir_fails}')
            helper_path.rmdir()
        finally:
            if helper_path.is_dir():
                helper_path.rmdir()
            elif helper_path.exists() or helper_path.is_symlink():
                helper_path.unlink()
            if backup_path.exists():
                shutil.move(str(backup_path), str(helper_path))
            shutil.rmtree(backup_dir, ignore_errors=True)

        # 5. Helper non-executable (chmod 0644)
        orig_mode = stat.S_IMODE(os.lstat(helper_path).st_mode)
        try:
            os.chmod(helper_path, 0o644)
            noexec_ok, noexec_detail = _check_codex_helper_mutation(
                cases, pins, runtime_root, config_path,
                port=port, expected_pkg_keyword='executable',
            )
            record('helper_not_executable', noexec_ok, noexec_detail)
        finally:
            os.chmod(helper_path, orig_mode)

        # 6. Symlink errors (wrong claude/current, wrong bin/claude, broken current/bin, wrong codex/current)
        symlink_mutations = (
            ('symlink_claude_current_wrong', runtime_root / 'claude' / 'current', '0.0.0-wrong', 'claude_current'),
            ('symlink_bin_claude_wrong', runtime_root / 'bin' / 'claude', '../claude/0.0.0-wrong/claude', 'bin_claude'),
            ('symlink_current_bin_broken', runtime_root / 'current' / 'bin', '../missing-bin', 'current_bin'),
            ('symlink_codex_current_wrong', runtime_root / 'codex' / 'current', '0.0.0-wrong', 'codex_current'),
        )
        for name, link_path, bad_target, kind in symlink_mutations:
            orig_target = os.readlink(link_path)
            try:
                _atomic_symlink(link_path, bad_target)
                sym_fails = validate_runtime_symlinks(runtime_root, pins)
                sym_ok = any(str(link_path) in f and repr(bad_target) in f for f in sym_fails)
                if kind == 'codex_current':
                    case_res = run_case_nested_guests(cases['nested_guests'], runtime_root)
                    no_exit_err = not any(': exit ' in f for f in case_res['all_failures'])
                    case_ok = no_exit_err and all(
                        any('codex-resolved=' in f for f in g['failures'])
                        and not any('claude-resolved=' in f for f in g['failures'])
                        for g in case_res['guests'].values()
                    )
                    case_fails = case_res['all_failures']
                else:
                    case_res = run_case_claude_copy(cases['claude_copy'], runtime_root)
                    no_exit_err = not any(': exit ' in f for f in case_res['all_failures'])
                    act_f = case_res['act_failures']
                    exp_f = case_res['expect_failures']
                    if kind == 'claude_current':
                        case_ok = (
                            no_exit_err
                            and all(any(f'{p}-resolved=' in f for f in act_f) for p in ('conn', 'bin', 'current'))
                            and not exp_f
                        )
                    elif kind == 'bin_claude':
                        case_ok = (
                            no_exit_err
                            and all(any(f'{p}-resolved=' in f for f in act_f) for p in ('conn', 'bin', 'current'))
                            and any('../claude/current/claude' in f for f in exp_f)
                        )
                    else:  # current_bin
                        case_ok = (
                            no_exit_err
                            and any('current-resolved=' in f for f in act_f)
                            and not any('conn-resolved=' in f or 'bin-resolved=' in f for f in act_f)
                            and not exp_f
                        )
                    case_fails = case_res['all_failures']
                record(name, sym_ok and case_ok, f'sym_ok={sym_ok} ({len(sym_fails)}), case_ok={case_ok} ({len(case_fails)})')
            finally:
                _atomic_symlink(link_path, orig_target)

        # 7. Archive safety, corrupt archive & digest mismatch
        tar_fails = run_archive_safety_negatives()
        record(
            'archive_safety_and_digest',
            not tar_fails,
            'rejected unsafe symlinks, corrupt archive, and wrong sha256' if not tar_fails else '; '.join(tar_fails),
        )
    finally:
        if orig_config is not None:
            config_path.write_text(orig_config, encoding='utf-8')
            os.chmod(config_path, 0o644)

    return results


def check_acp_versions(runtime_root: Path, pins: dict[str, Pin]) -> None:
    """Match the Linux Agent's version checks without inheriting user configuration."""
    for name in ('agy', 'grok'):
        pin = pins[name]
        with tempfile.TemporaryDirectory() as home:
            extra = ({'GEMINI_HOME': home, 'AGY_CLI_DISABLE_AUTO_UPDATE': 'true'} if name == 'agy'
                     else {'GROK_HOME': home, 'GROK_DISABLE_AUTOUPDATER': '1'})
            try:
                result = subprocess.run([name, '--version'], cwd=home, timeout=120,
                                        env=_clean_env(Path(home), _conn_path(runtime_root), extra),
                                        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
            except (OSError, subprocess.TimeoutExpired) as exc:
                raise ProofFailure(f'{name}: version probe failed') from exc
            got = result.stdout.rstrip('\n')
            want = pin.version if name == 'agy' else f'grok {pin.version}'
            if result.returncode or not (got == want or (name == 'grok' and got.startswith(want + ' '))):
                raise ProofFailure(f'{name}: expected version {pin.version}')


def cmd_self_test(ctx: dict[str, str]) -> int:
    ctx['stage'] = 'isolation'
    iso = verify_isolation(os.environ.get('PROOF_CANARY'))
    ctx['stage'] = 'archive_safety'
    tar_fails = run_archive_safety_negatives()
    if tar_fails:
        print(json.dumps({'ok': False, 'isolation': iso, 'archive_safety_failures': tar_fails}, indent=2))
        print(f'PROOF FAILURE stage={ctx["stage"]} reason=archive-safety-negative-failed', file=sys.stderr)
        return 10
    ctx['stage'] = 'offline_fixtures'
    import unittest
    suite = unittest.defaultTestLoader.discover(str(Path(__file__).parent), pattern='test_check.py')
    if not suite.countTestCases() or not unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful():
        raise ProofFailure('offline fixture checks failed')
    print(json.dumps({'ok': True, 'mode': 'self-test', 'isolation': iso}, indent=2))
    return 0


def cmd_run(platform: str, ctx: dict[str, str]) -> int:
    ctx['stage'] = 'isolation'
    iso = verify_isolation(os.environ.get('PROOF_CANARY'))
    runtime_root = Path('/opt/orbit-runtime')
    config_path = Path('/etc/codex/config.toml')

    ctx['stage'] = 'load_pins'
    pins = load_pins(REPO_ROOT / 'crates/core-yaml/core.yaml', platform)
    codex_pin = pins['codex']
    identities = {name: {'version': pin.version, 'sha256': pin.sha256} for name, pin in pins.items()}

    ctx['stage'] = 'install'
    install_managed_clis(runtime_root, pins, {name: REPO_ROOT / name for name in pins})

    ctx['stage'] = 'validate_layout'
    failures = validate_layout(runtime_root, pins)
    if failures:
        raise ProofFailure(', '.join(failures))
    if platform == DARWIN:
        print(json.dumps({'ok': True, 'mode': 'layout-only', 'platform': platform,
                          'isolation': iso, 'pins': identities}, indent=2))
        return 0

    ctx['stage'] = 'acp_versions'
    check_acp_versions(runtime_root, pins)
    ctx['stage'] = 'load_cases'
    cases = load_swamp_cases(REPO_ROOT)
    ctx['stage'] = 'case1_codex_catalog'
    case1 = run_case_codex_catalog(cases['codex_catalog'], codex_pin, runtime_root, config_path)
    ctx['stage'] = 'case2_claude_copy'
    case2 = run_case_claude_copy(cases['claude_copy'], runtime_root)
    ctx['stage'] = 'case3_nested_guests'
    case3 = run_case_nested_guests(cases['nested_guests'], runtime_root)

    ctx['stage'] = 'negative_controls'
    baseline_failures = (
        case1['all_failures']
        + case2['all_failures']
        + case3['all_failures']
    )
    negatives = run_negative_controls(
        cases,
        pins,
        runtime_root,
        config_path,
        baseline_failures=baseline_failures,
    )

    # Re-verify positive layout stayed cleanly restored after negative controls.
    ctx['stage'] = 'post_validate'
    post_failures = validate_layout(runtime_root, pins)

    failed_negatives = [name for name, res in negatives.items() if not res['passed']]
    failed_sections: list[str] = []
    if case1['all_failures']:
        failed_sections.append('case1_codex_catalog')
    if case2['all_failures']:
        failed_sections.append('case2_claude_copy')
    if case3['all_failures']:
        failed_sections.append('case3_nested_guests')
    if failed_negatives:
        failed_sections.append(f'negative_controls({",".join(failed_negatives)})')
    if post_failures:
        failed_sections.append('post_validate')
    all_ok = not failed_sections

    report = {
        'ok': all_ok,
        'isolation': iso,
        'pins': identities,
        'platform': platform,
        'layout': {
            'runtime_root': str(runtime_root),
            'runtime_view_mode': 'simplified (current/bin -> ../bin)',
            'codex_config_mode': 'simulated (Python render_orbit_codex_config)',
            'codex_executables': _executables(codex_pin),
            'acp_versions_checked': ['agy', 'grok'],
        },
        'cases': {
            'ai_router_codex_catalog': case1,
            'instance_fresh_copy_claude': case2,
            'instance_nested_two_guests': case3,
        },
        'negative_controls': negatives,
        'simulated_only': [
            'Simulated /etc/codex/config.toml rendering (Python render_orbit_codex_config mirrors crates/ai-forwarder/src/files.rs:codex_config; Orbit Rust config rendering and obsolete user-config cleanup without_obsolete_codex_provider are not executed)',
            'Simplified /opt/orbit-runtime/current/bin -> ../bin view (Orbit production creates a 12-hex hashed view directory with current -> <view>, <view>/bin -> ../bin, and sibling PHP/Node/Composer/Vite+ links and pruning in crates/agent/src/executor/roles/runtime.rs)',
            'Guest limits: no Incus container creation/exec (orbit-instances, orbit-nested), shifted host mounts, or separate guest filesystems (instance-staged and instance-one run as two clean-home invocations against one private tmpfs runtime root, so per-guest mount drift, stale per-container /usr/local binaries, and nested-fleet convergence/retry/teardown are not proved)',
            'systemd conn-server.service MainPID /proc/<pid>/environ and EnvironmentFile drop-in (clean env -i with Conn PATH and synthetic ROUTER_TOKEN used instead)',
            'Orbit Gateway AI Router API, bridge forwarder (:8319) and Gateway relay (loopback-only stub on 127.0.0.1:8319 used directly)',
            'Root file ownership (stat %U == root on /etc/codex/config.toml and /opt/orbit-runtime/claude/<ver>/claude; isolated check runs unprivileged as uid 60001 and verifies modes 644/755 instead)',
        ],
    }
    print(json.dumps(report, indent=2))
    if not all_ok:
        print(f'PROOF FAILURE stage=verify reason={_sanitize_reason(",".join(failed_sections))}', file=sys.stderr)
        return 10
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description='Isolated check for the 3 Swamp managed CLI verification cases.')
    parser.add_argument('--print-pins', metavar='CORE_YAML', help='Print local package identities as TSV.')
    parser.add_argument('--self-test', action='store_true', help='Run isolation and offline fixture checks.')
    parser.add_argument('--platform', choices=(LINUX, DARWIN), default=LINUX)
    args = parser.parse_args(argv)

    ctx: dict[str, str] = {'stage': 'init'}
    try:
        if args.print_pins:
            ctx['stage'] = 'load_pins'
            for pin in load_pins(Path(args.print_pins), args.platform).values():
                print(f'{pin.name}\t{pin.version}\t{pin.sha256}')
            return 0
        if args.self_test:
            return cmd_self_test(ctx)
        return cmd_run(args.platform, ctx)
    except ProofFailure as exc:
        print(f'PROOF FAILURE stage={ctx["stage"]} reason={_sanitize_reason(str(exc))}', file=sys.stderr)
        return 10
    except CheckError as exc:
        print(f'CHECK ERROR stage={ctx["stage"]} reason={_sanitize_reason(str(exc))}', file=sys.stderr)
        return 2
    except Exception as exc:
        print(f'CHECK ERROR stage={ctx["stage"]} reason=unexpected-{type(exc).__name__}', file=sys.stderr)
        return 2


if __name__ == '__main__':
    raise SystemExit(main())

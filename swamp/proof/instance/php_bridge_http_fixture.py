"""Real Laravel and Symfony responses through the pinned PHP Data Bridge, and the checks they must pass.

The `php_bridge_http` step stages a checked-in app (`proofs/fixtures/php-bridge/`) into a disposable development
Instance, starts a classic FrankenPHP sibling with `PHP_DATA_BRIDGE=off` next to the managed web service, and sends the
same three requests to both. This module holds what does not need a fleet: the app sources and their lock digests, the
shell the step runs in the container, and the per-response assertions. It keeps raw diagnostics and bodies out of its
facts.
"""
import base64
import binascii
import hashlib
import io
import json
import re
import shlex
import tarfile
from pathlib import Path

APPS_DIR = Path(__file__).resolve().parents[3] / 'proofs/fixtures/php-bridge'

# The pinned bridge (crates/core-yaml/core.yaml `php-data-bridge`); a test keeps the two in step.
BRIDGE_VERSION = '0.3.1'
BRIDGE_SHA256 = 'f13fa9716a769e6098dc717613cc8c8a2d12187f7792c5d2b7d2afa084fa99c4'

APPS = {
    'laravel': {'dir': 'laravel-app', 'package': 'laravel/framework', 'version': '12.77.0'},
    'symfony': {'dir': 'symfony-app', 'package': 'symfony/http-kernel', 'version': '8.2.1'},
}

# Where the app runs in the Instance: the Project's web root is `public`, under the workspace.
WORKSPACE = '/srv/workspace'
APP_UID = 33
CSP = "default-src 'self'"
INJECTION = 'window.__LARAVEL_TOOLBAR_DATA__'
HOST = 'orbit-proof.test'
MANAGED_PORT = 8080
SIBLING_PORT = 18080
SIBLING_METRICS_PORT = 18081
SIBLING_UNIT = 'orbit-proof-bridge-off'
SIBLING_DIR = '/run/orbit-proof-bridge-off'
MODES = ('enabled', 'disabled')

# The same three requests go to both modes.
REQUESTS = (
    ('html', {}),
    ('toolbar', {'X-Toolbar': '1'}),
    ('xhr', {'X-Requested-With': 'XMLHttpRequest'}),
)

# What PHP prints in a page when it cannot run the app or its prepend: a missing prepend answers HTTP 200 with these.
PHP_ERROR_PATTERN = re.compile(
    r'(?:^|<b>|\b)(?:PHP )?(?:Fatal error|Parse error|Warning|Notice|Deprecated|Recoverable fatal error)(?:</b>)?:'
    r'|Uncaught |Failed opening required|Failed to open stream',
    re.IGNORECASE | re.MULTILINE,
)
# Lines of the web services' logs that count as PHP errors or bridge faults. Only their number is recorded.
LOG_PATTERN = r'PHP (Fatal|Parse|Warning|Notice|Deprecated|Recoverable)|\[php-data-bridge\]|Failed opening required'
HISTORY_ID = re.compile(r'[a-f0-9]{16}')


def app_root(app):
    return APPS_DIR / APPS[app]['dir']


def app_files(app):
    """The checked-in files of an app, relative to its root: never `vendor/` or a cache."""
    root = app_root(app)
    files = []
    for path in sorted(root.rglob('*')):
        rel = path.relative_to(root)
        if rel.parts[0] in ('vendor', 'var') or not path.is_file():
            continue
        files.append(rel.as_posix())
    return files


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def lock_facts(app):
    """The committed lockfile's digest and the framework version it pins."""
    root = app_root(app)
    lock_bytes = (root / 'composer.lock').read_bytes()
    lock = json.loads(lock_bytes)
    wanted = APPS[app]['package']
    locked = next((p['version'] for p in lock['packages'] if p['name'] == wanted), None)
    return {
        'app': app,
        'composer_json_sha256': sha256((root / 'composer.json').read_bytes()),
        'composer_lock_sha256': sha256(lock_bytes),
        'framework_package': wanted,
        'framework_locked': locked,
        'packages': len(lock['packages']),
    }


def app_archive(app):
    """A reproducible gzip tar of the app's checked-in files."""
    buffer = io.BytesIO()
    root = app_root(app)
    with tarfile.open(fileobj=buffer, mode='w:gz') as archive:
        for rel in app_files(app):
            info = archive.gettarinfo(str(root / rel), arcname=rel)
            info.uid = info.gid = 0
            info.uname = info.gname = 'root'
            info.mtime = 0
            with open(root / rel, 'rb') as handle:
                archive.addfile(info, handle)
    return buffer.getvalue()


def history_dir():
    """The bridge's private history of the app: `<tmp>/php-data-bridge-<uid>/<sha256(app base path)>`."""
    return f'/tmp/php-data-bridge-{APP_UID}/{sha256(WORKSPACE.encode())}'


def classic_web(config):
    """A managed classic site: Orbit's file, `php_server`, and no worker."""
    lines = [line.strip() for line in config.splitlines()]
    return (config.startswith('# Managed by Orbit.\n') and 'frankenphp' in lines and 'php_server' in lines
            and not any(line.split()[:1] == ['worker'] for line in lines))


def sibling_caddyfile(config):
    """The managed configuration on loopback ports of its own, so both services run side by side."""
    if not classic_web(config):
        raise ValueError('the managed web service is not a classic FrankenPHP site')
    out, listeners = [], []
    for line in config.splitlines(keepends=True):
        found = re.fullmatch(r':(\d+) \{\n?', line)
        if found:
            listeners.append(int(found[1]))
            port = SIBLING_PORT if int(found[1]) == MANAGED_PORT else SIBLING_METRICS_PORT
            # A host in the address would also match Host; `bind` keeps every Host and only listens on loopback.
            line = f':{port} {{\n    bind 127.0.0.1\n'
        out.append(line)
    if len(listeners) != 2 or listeners.count(MANAGED_PORT) != 1:
        raise ValueError(f'expected the web and metrics listeners, found {listeners}')
    return ''.join(out)


def guard_facts(ini, guard):
    """The managed prepend: one `auto_prepend_file` to the guard, which loads only the pinned archive."""
    prepends = [line for line in ini.splitlines() if line.split('=', 1)[0].strip() == 'auto_prepend_file']
    problems = []
    if len(prepends) != 1 or 'orbit-bridge.php' not in prepends[0]:
        problems.append('the managed ini does not prepend the bridge guard exactly once')
    if f'/php-data-bridge/{BRIDGE_VERSION}-{BRIDGE_SHA256}.tar.gz' not in guard or BRIDGE_SHA256 not in guard:
        problems.append(f'the guard does not load the pinned {BRIDGE_VERSION} archive')
    if "getenv('PHP_DATA_BRIDGE') === 'off'" not in guard:
        problems.append('the guard does not honor PHP_DATA_BRIDGE=off')
    return problems


def request_script(port, headers, path='/'):
    """Shell that sends one request and prints `<curl exit> <Base64 headers> <Base64 body>`."""
    argv = ['curl', '--noproxy', '*', '-sS', '--max-time', '30', '-H', f'Host: {HOST}']
    for name, value in headers.items():
        argv += ['-H', f'{name}: {value}']
    argv.append(f'http://127.0.0.1:{port}{path}')
    return (': > "$d/h"; : > "$d/b"; rc=0; ' + shlex.join(argv) + ' -D "$d/h" -o "$d/b" 2>/dev/null || rc=$?; '
            'printf "%s %s %s\\n" "$rc" "$(base64 -w0 < "$d/h")" "$(base64 -w0 < "$d/b")"')


def batch_script(lines):
    return 'set -eu\nd=$(mktemp -d)\ntrap \'rm -rf "$d"\' EXIT\n' + '\n'.join(lines) + '\n'


def matrix_script():
    """Every request of both modes: enabled (managed) first, then disabled (the sibling), in REQUESTS order."""
    lines = []
    for mode in MODES:
        port = MANAGED_PORT if mode == 'enabled' else SIBLING_PORT
        lines += [request_script(port, headers) for _, headers in REQUESTS]
    return batch_script(lines)


def parse_reply(line):
    """One printed reply: curl's exit, the final status, lower-case header lists, and the body."""
    parts = line.split(' ')
    if len(parts) != 3:
        raise ValueError('a reply line has three fields')
    try:
        head = base64.b64decode(parts[1], validate=True).decode('iso-8859-1')
        body = base64.b64decode(parts[2], validate=True)
    except (binascii.Error, ValueError) as error:
        raise ValueError(f'a reply field is not Base64: {error}') from error
    return parse_http(int(parts[0]), head, body)


def parse_http(curl_exit, head, body):
    status, headers = None, {}
    # With redirects or 100-continue, curl writes several blocks: the last one answers.
    for block in [b for b in re.split(r'\r?\n\r?\n', head) if b.strip()][-1:]:
        lines = block.splitlines()
        found = re.match(r'HTTP/\S+ (\d{3})', lines[0])
        status = int(found[1]) if found else None
        for line in lines[1:]:
            if ':' in line:
                name, value = line.split(':', 1)
                headers.setdefault(name.strip().lower(), []).append(value.strip())
    return {'curl_exit': curl_exit, 'status': status, 'headers': headers, 'body': body}


def expected_marker(app, mode):
    """The fixture app's own page. `data-guard` and `data-bridge` count, from inside the app, which prepend files PHP
    ran for the request: the guard once in both modes, the bridge once only when enabled."""
    bridge = 1 if mode == 'enabled' else 0
    return (f'<main id="orbit-proof" data-app="{app}" data-version="{APPS[app]["version"]}"'
            f' data-guard="1" data-bridge="{bridge}">{app} ok</main>')


def decode_toolbar(value):
    try:
        data = json.loads(base64.b64decode(value, validate=True))
    except (binascii.Error, ValueError):
        return None
    return data if isinstance(data, dict) else None


def check_response(app, mode, kind, reply):
    """Assert one app response. Returns sanitized facts (no body, no payload) and the failures."""
    label = f'{app} {mode} {kind}'
    failures = []
    headers, body = reply['headers'], reply['body']
    text = body.decode('utf-8', 'replace')
    facts = {'app': app, 'mode': mode, 'request': kind, 'status': reply['status'],
             'body_bytes': len(body), 'body_sha256': sha256(body)}
    if reply['curl_exit']:
        failures.append(f'{label}: curl exit {reply["curl_exit"]}')
    if reply['status'] != 200:
        failures.append(f'{label}: HTTP {reply["status"]}, expected 200')
    if PHP_ERROR_PATTERN.search(text):
        failures.append(f'{label}: the body holds a PHP error message')
    if expected_marker(app, mode) not in text:
        failures.append(f'{label}: the body is not the {app} fixture page in {mode} mode')
    if INJECTION in text:
        failures.append(f'{label}: the body has a toolbar data injection')
    csp = headers.get('content-security-policy', [])
    facts['csp_intact'] = csp == [CSP]
    if csp != [CSP]:
        failures.append(f'{label}: Content-Security-Policy is {csp!r}, expected [{CSP!r}]')
    full, summary = headers.get('x-toolbar', []), headers.get('x-toolbar-summary', [])
    facts['toolbar_header'] = 'x-toolbar' if full else 'x-toolbar-summary' if summary else None
    if mode == 'disabled':
        if full or summary:
            failures.append(f'{label}: a disabled service sent a toolbar header')
        return facts, failures
    if len(full) + len(summary) != 1:
        failures.append(f'{label}: expected exactly one x-toolbar or x-toolbar-summary header, '
                        f'found {len(full)} and {len(summary)}')
        return facts, failures
    data = decode_toolbar((full or summary)[0])
    if data is None:
        failures.append(f'{label}: the toolbar header is not Base64 JSON')
        return facts, failures
    request_id = data.get('request_id')
    row = data.get('history_row') if isinstance(data.get('history_row'), dict) else {}
    want_xhr = kind == 'xhr'
    facts.update({'request_id': request_id if isinstance(request_id, str) and HISTORY_ID.fullmatch(request_id) else None,
                  'is_xhr': row.get('is_xhr'), 'history_available': data.get('history_available')})
    if facts['request_id'] is None:
        failures.append(f'{label}: the toolbar request_id is not 16 hex digits')
    if row.get('id') != request_id:
        failures.append(f'{label}: history_row.id does not match request_id')
    if row.get('is_xhr') is not want_xhr:
        failures.append(f'{label}: history_row.is_xhr is {row.get("is_xhr")!r}, expected {want_xhr}')
    if row.get('status_code') != 200:
        failures.append(f'{label}: history_row.status_code is {row.get("status_code")!r}')
    if data.get('history_available') is not True:
        failures.append(f'{label}: the bridge did not store the request history')
    return facts, failures


def check_history(app, kind, request_id, want_xhr, reply):
    """The managed service serves the stored request at `/_toolbar/requests/<id>`."""
    label = f'{app} enabled {kind} history'
    failures = []
    if reply['status'] != 200:
        return [f'{label}: HTTP {reply["status"]}, expected 200']
    try:
        data = json.loads(reply['body'])
    except ValueError:
        return [f'{label}: the history is not JSON']
    raw = data.get('raw') if isinstance(data, dict) else None
    summary = data.get('summary') if isinstance(data, dict) else None
    if not isinstance(raw, dict) or raw.get('request_id') != request_id:
        failures.append(f'{label}: raw.request_id does not match the response header')
    if not isinstance(summary, dict) or summary.get('is_xhr') is not want_xhr:
        failures.append(f'{label}: summary.is_xhr is not {want_xhr}')
    return failures


def check_no_history(app, kind, reply):
    """The disabled sibling does not serve the bridge history: the app's own 404 answers."""
    label = f'{app} disabled {kind} history'
    failures = []
    if reply['status'] != 404:
        failures.append(f'{label}: HTTP {reply["status"]}, expected the app 404')
    if b'"raw"' in reply['body'] or 'x-toolbar' in reply['headers']:
        failures.append(f'{label}: the disabled service served bridge history')
    return failures


def storage_script():
    """List the bridge's history tree: `<uid> <mode> <type> <path>` per entry, or nothing when absent."""
    base = f'/tmp/php-data-bridge-{APP_UID}'
    return (f'if [ -e {base} ]; then find {base} -printf "%U %m %y %p\\n" | sort; fi\n')


def parse_storage(text):
    entries = {}
    for line in text.splitlines():
        uid, mode, kind, path = line.split(' ', 3)
        entries[path] = (int(uid), mode, kind)
    return entries


def check_storage(entries, ids):
    """Private history (`www-data`, dirs 0700, files 0600) holding exactly the enabled requests' ids."""
    base, directory = f'/tmp/php-data-bridge-{APP_UID}', history_dir()
    failures = []
    for path, want in ((base, 'd'), (directory, 'd')):
        if entries.get(path) != (APP_UID, '700', want):
            failures.append(f'storage {path}: {entries.get(path)}, expected ({APP_UID}, 700, {want!r})')
    stored = set()
    for path, (uid, mode, kind) in entries.items():
        if path in (base, directory):
            continue
        name = path.rsplit('/', 1)[-1]
        if path.startswith(directory + '/') and name == 'prune.lock':
            continue
        if path.startswith(directory + '/') and name.endswith('.json') and HISTORY_ID.fullmatch(name[:-5]):
            stored.add(name[:-5])
            if (uid, mode, kind) != (APP_UID, '600', 'f'):
                failures.append(f'storage {path}: ({uid}, {mode}, {kind}), expected ({APP_UID}, 600, \'f\')')
            continue
        failures.append(f'storage {path}: unexpected entry ({uid}, {mode}, {kind})')
    missing = sorted(set(ids) - stored)
    if missing:
        failures.append(f'storage: no history file for {missing}')
    extra = sorted(stored - set(ids))
    if extra:
        failures.append(f'storage: history files for requests the proof did not send: {extra}')
    return failures


def check_log_counts(counts):
    """`counts` maps each web service to its number of PHP error or bridge fault log lines during the requests."""
    return [f'{service}: {count} PHP error or bridge fault log lines' for service, count in counts.items() if count]

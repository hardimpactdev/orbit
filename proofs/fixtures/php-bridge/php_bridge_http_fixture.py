"""Real Laravel and Symfony responses through the pinned PHP Data Bridge, and the checks they must pass.

A proof puts this folder on the Node that hosts a development Instance and runs it there as root:

  php_bridge_http_fixture.py cache DIR                    download what both committed locks name, once per golden world
  php_bridge_http_fixture.py stage APP CONTAINER DIR      put a checked-in app into the Instance, install its `vendor/`
                                                          from DIR without a network, and start a classic FrankenPHP
                                                          sibling with `PHP_DATA_BRIDGE=off` next to the managed service
  php_bridge_http_fixture.py check APP CONTAINER          send the same three requests to both and check every answer
  php_bridge_http_fixture.py stop APP CONTAINER           stop the sibling and confirm that nothing of it is left

Each command prints one JSON object of facts and digests, never a body, a payload or a log line, and exits 1 when it
holds `failures`.
"""
import base64
import binascii
import hashlib
import io
import json
import re
import shlex
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path

APPS_DIR = Path(__file__).resolve().parent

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


CONTAINER_PROJECT = 'orbit-instances'
COMPOSER_HOME = '/tmp/orbit-proof-composer'
RUNTIME_PATH = '/opt/orbit-runtime/php/8.5/bin:/opt/orbit-runtime/bin'
STAGE_SECONDS = 240


class Broken(Exception):
    """The proof cannot go on: something it needs did not happen."""


def node_sh(script, timeout=60):
    return subprocess.run(['sh', '-es'], input=script, capture_output=True, text=True, timeout=timeout)


def container_sh(container, script, timeout=60):
    """Run a POSIX shell script as root inside an Instance container on this Node. The first line of input opens the
    gate: Incus sends it only once every socket of the command is connected, so none ends before that."""
    argv = ['incus', 'exec', '--project', CONTAINER_PROJECT, container, '-T', '--',
            'sh', '-c', 'IFS= read -r _ && exec sh -es']
    return subprocess.run(argv, input='\n' + script, capture_output=True, text=True, timeout=timeout)


def key_values(text):
    return dict(line.split('=', 1) for line in text.splitlines() if '=' in line)


def heredoc(command, tag, data, then=''):
    """`command` reading `data` from a quoted here-document of Base64 text in short lines, piped into `then`."""
    pipe = f' | {then}' if then else ''
    return f"{command} <<'{tag}'{pipe}\n{base64.encodebytes(data).decode()}{tag}\n"

# Find the one managed web service and read what the sibling copies: its program, PATH, Caddyfile, and the two
# credentials systemd hands it (the ini that sets `auto_prepend_file` and the guard it names).
DISCOVER = r"""
set -- /etc/systemd/system/*-frankenphp.service.d/50-php-data-bridge.conf
[ "$#" -eq 1 ] && [ -f "$1" ] || { echo "expected one managed PHP Data Bridge drop-in" >&2; exit 3; }
unit=$(basename "$(dirname "$1")" .d)
prefix=${unit%-frankenphp.service}
systemctl is-active --quiet "$unit" || { echo "the managed web service $unit is not active" >&2; exit 3; }
pid=$(systemctl show -P MainPID "$unit")
environ() { tr '\0' '\n' < "/proc/$pid/environ" | sed -n "s/^$1=//p"; }
creds=$(environ PHPRC)
[ -n "$creds" ] && [ "$creds" = "$(environ CREDENTIALS_DIRECTORY)" ] || { echo "the managed ini is not its credential" >&2; exit 3; }
echo "unit=$unit"
echo "exec=$(systemctl show -P ExecStart "$unit" | sed -n 's/^{ path=\([^ ;]*\).*/\1/p')"
echo "path=$(environ PATH)"
echo "phprc=$creds"
echo "managed_env_off=$(tr '\0' '\n' < "/proc/$pid/environ" | grep -c '^PHP_DATA_BRIDGE=' || true)"
echo "caddyfile=$(base64 -w0 < "/etc/$prefix/frankenphp.Caddyfile")"
echo "ini=$(base64 -w0 < "$creds/php-frankenphp.ini")"
echo "guard=$(base64 -w0 < "$creds/orbit-bridge.php")"
"""


def stage_script(app, path, packages):
    """Replace the Project's checkout with the fixture app and install `vendor/` from the committed lock, once, out of
    `packages`, a tar of the downloads the lock names. Composer gets no network, so a missing one fails."""
    return f"""
ws={WORKSPACE}
find "$ws" -mindepth 1 -maxdepth 1 -exec rm -rf {{}} +
{heredoc('base64 -d', 'ORBIT_PROOF_APP', app_archive(app), 'tar -xzf - --no-same-owner -C "$ws"')}chown -R www-data:www-data "$ws"
cd "$ws"
echo "lock_before=$(sha256sum composer.lock | cut -d' ' -f1)"
install -d -m 0700 -o www-data -g www-data {COMPOSER_HOME}
{heredoc('base64 -d', 'ORBIT_PROOF_PACKAGES', packages, f'tar -xf - --no-same-owner -C {COMPOSER_HOME}')}chown -R www-data:www-data {COMPOSER_HOME}
if ! runuser -u www-data -- env HOME={COMPOSER_HOME} COMPOSER_HOME={COMPOSER_HOME} \\
    COMPOSER_CACHE_DIR={COMPOSER_HOME}/cache COMPOSER_DISABLE_NETWORK=1 PATH={shlex.quote(path)} \\
    composer install --no-interaction --prefer-dist --no-progress > {COMPOSER_HOME}/install.log 2>&1; then
  tail -n 15 {COMPOSER_HOME}/install.log >&2
  exit 4
fi
test -f vendor/autoload.php
echo "lock_after=$(sha256sum composer.lock | cut -d' ' -f1)"
echo "installed=$(runuser -u www-data -- env PATH={shlex.quote(path)} php -r '$p = json_decode(file_get_contents("vendor/composer/installed.json"), true)["packages"]; foreach ($p as $x) {{ if ($x["name"] === "{APPS[app]['package']}") echo $x["version"]; }}')"
"""


def sibling_script(creds, program, path, caddyfile):
    """Start the classic FrankenPHP sibling as `www-data`, with the managed ini and guard and `PHP_DATA_BRIDGE=off`."""
    d, s = SIBLING_DIR, SIBLING_UNIT
    return f"""
creds={shlex.quote(creds)}
rm -rf {d}
install -d -m 0700 -o www-data -g www-data {d}
install -m 0400 -o www-data -g www-data "$creds/php-frankenphp.ini" {d}/php-frankenphp.ini
install -m 0400 -o www-data -g www-data "$creds/orbit-bridge.php" {d}/orbit-bridge.php
{heredoc(f'base64 -d > {d}/frankenphp.Caddyfile', 'ORBIT_PROOF_CADDYFILE', caddyfile.encode())}
chown www-data:www-data {d}/frankenphp.Caddyfile
chmod 0400 {d}/frankenphp.Caddyfile
systemd-run --quiet --collect --unit={s} --uid=www-data --gid=www-data -p UMask=0007 \\
  -p WorkingDirectory={WORKSPACE} --setenv=HOME=/var/www --setenv=PATH={shlex.quote(path)} \\
  --setenv=PHPRC={d} --setenv=CREDENTIALS_DIRECTORY={d} --setenv=PHP_DATA_BRIDGE=off \\
  {shlex.quote(program)} run --config {d}/frankenphp.Caddyfile --adapter caddyfile
i=0
until curl --noproxy '*' -s -o /dev/null --max-time 2 http://127.0.0.1:{SIBLING_METRICS_PORT}/; do
  i=$((i + 1)); [ "$i" -lt 60 ] || {{ echo "the sibling did not listen" >&2; exit 5; }}; sleep 0.5
done
pid=$(systemctl show -P MainPID {s})
echo "sibling_env_off=$(tr '\\0' '\\n' < "/proc/$pid/environ" | grep -c '^PHP_DATA_BRIDGE=off$' || true)"
echo "sibling_user=$(stat -c %u "/proc/$pid")"
"""


def teardown_script():
    return f"""
systemctl stop {SIBLING_UNIT} 2>/dev/null || true
systemctl reset-failed {SIBLING_UNIT} 2>/dev/null || true
rm -rf {SIBLING_DIR} {COMPOSER_HOME}
echo "sibling_active=$(systemctl is-active {SIBLING_UNIT} 2>/dev/null || true)"
echo "listening=$(curl --noproxy '*' -s -o /dev/null --max-time 2 http://127.0.0.1:{SIBLING_PORT}/ && echo yes || echo no)"
echo "files=$(ls -d {SIBLING_DIR} {COMPOSER_HOME} 2>/dev/null | wc -l)"
"""


def confirmed(facts):
    return (facts.get('sibling_active') in ('inactive', 'unknown', 'failed') and facts.get('listening') == 'no'
            and facts.get('files') == '0')


def log_script(since):
    pattern = shlex.quote(LOG_PATTERN)
    return f"""
managed=$(basename "$(dirname /etc/systemd/system/*-frankenphp.service.d/50-php-data-bridge.conf)" .d)
for unit in "$managed" {SIBLING_UNIT}; do
  echo "$unit=$(journalctl -q -u "$unit" --since @{since} -o cat --no-pager | grep -cE {pattern} || true)"
done
"""


def must(done, what):
    if done.returncode:
        raise Broken(f'{what}: exit {done.returncode}: {done.stderr.strip()[-600:]}')
    return done.stdout


def cache(directory):
    """Let Composer download every package both locks name into `directory`, with the Node's own runtime."""
    directory = Path(directory)
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    for app in APPS:
        with tempfile.TemporaryDirectory() as work:
            with tarfile.open(fileobj=io.BytesIO(app_archive(app))) as archive:
                archive.extractall(work, filter='data')
            must(node_sh(f"""
cd {shlex.quote(work)}
export HOME={shlex.quote(work)} COMPOSER_ALLOW_SUPERUSER=1 COMPOSER_CACHE_DIR={shlex.quote(str(directory))}
PATH={RUNTIME_PATH}:$PATH composer install --no-interaction --prefer-dist --no-progress --no-scripts --no-plugins >&2
""", STAGE_SECONDS), f'download the packages of {app}')
    return {'files': sum(1 for p in directory.rglob('*') if p.is_file()), 'failures': []}


def packages(directory):
    """The downloads as Composer's cache folder, in one tar."""
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode='w') as archive:
        archive.add(directory, arcname='cache')
    return buffer.getvalue()


def stage(app, container, directory):
    lock = lock_facts(app)
    failures = []
    if lock['framework_locked'] != 'v' + APPS[app]['version']:
        failures.append(f"the lock pins {lock['framework_locked']}")
    managed = key_values(must(container_sh(container, DISCOVER), 'read the managed web service'))
    decoded = {key: base64.b64decode(managed.get(key, '')).decode() for key in ('caddyfile', 'ini', 'guard')}
    failures += guard_facts(decoded['ini'], decoded['guard'])
    if not managed.get('phprc', '').startswith('/run/credentials/'):
        failures.append('the managed service does not read its ini from its credentials')
    if managed.get('managed_env_off') != '0':
        failures.append('the managed service has PHP_DATA_BRIDGE in its environment')
    if not managed.get('exec') or not managed.get('path'):
        raise Broken('cannot read the managed FrankenPHP program or PATH')
    sibling = sibling_caddyfile(decoded['caddyfile'])
    installed = key_values(must(container_sh(container, stage_script(app, managed['path'], packages(directory)),
                                             STAGE_SECONDS), 'stage the app and install vendor/'))
    for key in ('lock_before', 'lock_after'):
        if installed.get(key) != lock['composer_lock_sha256']:
            failures.append(f'{key}: composer.lock differs from the committed one')
    if installed.get('installed') != lock['framework_locked']:
        failures.append(f"vendor/ holds {lock['framework_package']} {installed.get('installed')}")
    began = key_values(must(container_sh(container, sibling_script(managed['phprc'], managed['exec'], managed['path'],
                                                                   sibling), 90), 'start the sibling'))
    if began.get('sibling_env_off') != '1':
        failures.append('the sibling process does not have PHP_DATA_BRIDGE=off')
    if began.get('sibling_user') != str(APP_UID):
        failures.append(f"the sibling runs as uid {began.get('sibling_user')}")
    return {**lock, 'framework_installed': installed.get('installed'), 'bridge_version': BRIDGE_VERSION,
            'bridge_sha256': BRIDGE_SHA256, 'managed_unit': managed['unit'], 'sibling_unit': SIBLING_UNIT,
            'failures': failures}


def replies(container, lines):
    out = must(container_sh(container, batch_script(lines), 120), 'send the requests').splitlines()
    if len(out) != len(lines):
        raise Broken(f'{len(out)} replies for {len(lines)} requests')
    return [parse_reply(line) for line in out]


def check(app, container, ask=replies, sh=container_sh):
    """Send the same three requests to the managed service and the sibling, then check history, storage and logs."""
    since = must(sh(container, 'date +%s'), 'read the container clock').strip()
    time.sleep(1)  # Log lines of the requests come strictly after `since`.
    ports = {'enabled': MANAGED_PORT, 'disabled': SIBLING_PORT}
    answers = iter(ask(container, [request_script(ports[mode], headers) for mode in MODES for _, headers in REQUESTS]))
    responses, failures, passes = [], [], dict.fromkeys(MODES, 0)
    for mode in MODES:
        for kind, _ in REQUESTS:
            facts, problems = check_response(app, mode, kind, next(answers))
            passes[mode] += not problems
            responses.append({**facts, 'passed': not problems})
            failures += problems
    enabled = [f for f in responses if f['mode'] == 'enabled' and f.get('request_id')]
    paths = [f"/_toolbar/requests/{f['request_id']}" for f in enabled]
    fetched = ask(container, [request_script(port, {}, path) for port in ports.values() for path in paths]) if paths else []
    for facts, on, off in zip(enabled, fetched[:len(enabled)], fetched[len(enabled):]):
        failures += check_history(app, facts['request'], facts['request_id'], facts['request'] == 'xhr', on)
        failures += check_no_history(app, facts['request'], off)
    entries = parse_storage(must(sh(container, storage_script()), 'list the bridge history'))
    failures += check_storage(entries, [f['request_id'] for f in enabled])
    counts = {unit: int(n) for unit, n in key_values(must(sh(container, log_script(since)), 'count log lines')).items()}
    if len(counts) != 2:
        raise Broken("cannot count both web services' log lines")
    failures += check_log_counts(counts)
    return {'app': app, 'passes': passes, 'responses': responses, 'history': len(enabled),
            'storage_entries': len(entries), 'php_error_log_lines': counts, 'failures': failures}


def stop(app, container):
    facts = key_values(must(container_sh(container, teardown_script()), 'stop the sibling'))
    return {'app': app, **facts, 'failures': [] if confirmed(facts) else ['the sibling is not gone']}


def main(argv):
    commands = {'cache': (cache, 1), 'stage': (stage, 3), 'check': (check, 2), 'stop': (stop, 2)}
    command, *args = argv or ['']
    if command not in commands or len(args) != commands[command][1] or (command != 'cache' and args[0] not in APPS):
        raise SystemExit(__doc__)
    facts = commands[command][0](*args)
    print(json.dumps(facts))
    return 1 if facts['failures'] else 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))

"""Real Laravel and Symfony responses through the managed PHP Data Bridge and a `PHP_DATA_BRIDGE=off` sibling.

`php_bridge_app_fixture` stages a checked-in app with its committed lockfile into a disposable development Instance,
installs `vendor/` once, and starts a classic FrankenPHP sibling from the managed service's own configuration with
`PHP_DATA_BRIDGE=off` in its environment. `php_bridge_http_matrix` sends the same requests to both and checks every
response with `swamp/proof/instance/php_bridge_http_fixture.py`. Evidence holds facts and digests, never bodies or
toolbar payloads.
"""
import base64
import json
import shlex
import sys
import time
from pathlib import Path

import registry
import steps

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'instance'))
import php_bridge_http_fixture as fx  # noqa: E402

CONTAINER_PROJECT = 'orbit-instances'
COMPOSER_HOME = '/tmp/orbit-proof-composer'
STAGE_SECONDS = 900


def container_sh(run, node, container, script, timeout=60):
    """Run a POSIX shell script as root inside an Instance container on `node`."""
    cmd = shlex.join(['incus', 'exec', '--project', CONTAINER_PROJECT, str(container), '--', 'sh', '-es'])
    return run.fleet.sh(node, cmd, timeout=timeout, stdin_text=script)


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


def stage_script(app, path):
    """Replace the Project's checkout with the fixture app and install `vendor/` from the committed lock, once."""
    return f"""
ws={fx.WORKSPACE}
find "$ws" -mindepth 1 -maxdepth 1 -exec rm -rf {{}} +
{heredoc('base64 -d', 'ORBIT_PROOF_APP', fx.app_archive(app), 'tar -xzf - --no-same-owner -C "$ws"')}chown -R www-data:www-data "$ws"
cd "$ws"
echo "lock_before=$(sha256sum composer.lock | cut -d' ' -f1)"
install -d -m 0700 -o www-data -g www-data {COMPOSER_HOME}
if ! runuser -u www-data -- env HOME={COMPOSER_HOME} COMPOSER_HOME={COMPOSER_HOME} PATH={shlex.quote(path)} \\
    composer install --no-interaction --prefer-dist --no-progress > {COMPOSER_HOME}/install.log 2>&1; then
  tail -n 15 {COMPOSER_HOME}/install.log >&2
  exit 4
fi
test -f vendor/autoload.php
echo "lock_after=$(sha256sum composer.lock | cut -d' ' -f1)"
echo "installed=$(runuser -u www-data -- env PATH={shlex.quote(path)} php -r '$p = json_decode(file_get_contents("vendor/composer/installed.json"), true)["packages"]; foreach ($p as $x) {{ if ($x["name"] === "{fx.APPS[app]['package']}") echo $x["version"]; }}')"
"""


def sibling_script(creds, program, path, caddyfile):
    """Start the classic FrankenPHP sibling as `www-data`, with the managed ini and guard and `PHP_DATA_BRIDGE=off`."""
    d, s = fx.SIBLING_DIR, fx.SIBLING_UNIT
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
  -p WorkingDirectory={fx.WORKSPACE} --setenv=HOME=/var/www --setenv=PATH={shlex.quote(path)} \\
  --setenv=PHPRC={d} --setenv=CREDENTIALS_DIRECTORY={d} --setenv=PHP_DATA_BRIDGE=off \\
  {shlex.quote(program)} run --config {d}/frankenphp.Caddyfile --adapter caddyfile
i=0
until curl --noproxy '*' -s -o /dev/null --max-time 2 http://127.0.0.1:{fx.SIBLING_METRICS_PORT}/; do
  i=$((i + 1)); [ "$i" -lt 60 ] || {{ echo "the sibling did not listen" >&2; exit 5; }}; sleep 0.5
done
pid=$(systemctl show -P MainPID {s})
echo "sibling_env_off=$(tr '\\0' '\\n' < "/proc/$pid/environ" | grep -c '^PHP_DATA_BRIDGE=off$' || true)"
echo "sibling_user=$(stat -c %u "/proc/$pid")"
"""


class SiblingTeardown:
    """Stop the sibling and remove its files; confirm both, on every exit, before the Instance is destroyed."""

    def __init__(self, run, node, container, app):
        self.run, self.node, self.container, self.app = run, node, container, app
        self.stopped = False

    def finish(self, timeout):
        if self.stopped:
            return
        s = fx.SIBLING_UNIT
        script = f"""
systemctl stop {s} 2>/dev/null || true
systemctl reset-failed {s} 2>/dev/null || true
rm -rf {fx.SIBLING_DIR} {COMPOSER_HOME}
echo "sibling_active=$(systemctl is-active {s} 2>/dev/null || true)"
echo "listening=$(curl --noproxy '*' -s -o /dev/null --max-time 2 http://127.0.0.1:{fx.SIBLING_PORT}/ && echo yes || echo no)"
echo "files=$(ls -d {fx.SIBLING_DIR} {COMPOSER_HOME} 2>/dev/null | wc -l)"
"""
        done = container_sh(self.run, self.node, self.container, script, timeout=max(int(timeout), 30))
        facts = key_values(done.stdout)
        confirmed = (done.returncode == 0 and facts.get('sibling_active') in ('inactive', 'unknown', 'failed')
                     and facts.get('listening') == 'no' and facts.get('files') == '0')
        self.run.evidence_text(f'php-bridge-{self.app}-teardown.json', json.dumps({
            'app': self.app, 'sibling_unit': s, 'sibling_state': facts.get('sibling_active'),
            'sibling_listening': facts.get('listening'), 'sibling_files_left': facts.get('files'),
            'confirmed': confirmed}, indent=2))
        self.stopped = True
        if not confirmed:
            raise steps.Infra(f'php_bridge {self.app}: sibling teardown not confirmed (exit {done.returncode})')


def state(run):
    held = getattr(run, 'php_bridge', None)
    if held is None:
        held = run.php_bridge = {'fixtures': {}, 'results': {}}
    return held


# What decides whether the Agent applies the managed bridge (php_bridge.rs `reconcile`), read when DISCOVER finds no
# drop-in: the units and their state, the drop-ins systemd loaded, whether the Caddyfile is classic, the ini overrides
# that make the Agent yield, and the guest archives. Names, states and counts only: no file contents.
DIAGNOSE_CONTAINER = r"""
set +e
echo "dropins=$(ls -d /etc/systemd/system/*-frankenphp.service.d/50-php-data-bridge.conf 2>/dev/null | tr '\n' ' ')"
echo "dropin_dirs=$(ls /etc/systemd/system/*-frankenphp.service.d 2>/dev/null | tr '\n' ' ')"
for u in $(systemctl list-units --all --plain --no-legend '*-frankenphp.service' 2>/dev/null | awk '{print $1}'); do
  pid=$(systemctl show -P MainPID "$u")
  phprc=0
  [ "${pid:-0}" -gt 0 ] && phprc=$(tr '\0' '\n' < "/proc/$pid/environ" 2>/dev/null | grep -c '^PHPRC=')
  echo "unit.$u=$(systemctl show -P ActiveState "$u")/$(systemctl show -P SubState "$u") phprc=$phprc dropins=$(systemctl show -P DropInPaths "$u" | tr ' ' ',')"
done
for c in /etc/*/frankenphp.Caddyfile; do
  [ -f "$c" ] || continue
  echo "caddyfile.$c=managed:$(head -n 1 "$c" | grep -c '^# Managed by Orbit\.$') php_server:$(grep -c '^[[:space:]]*php_server' "$c") worker:$(grep -c '^[[:space:]]*worker' "$c") vite:$(grep -c '/__orbit/vite' "$c")"
done
echo "ini_overrides=$(ls /etc/orbit/php/php-frankenphp.ini /etc/orbit/php/php.ini 2>/dev/null | tr '\n' ' ')"
echo "guest_archives=$(ls /etc/*/php-data-bridge/ 2>/dev/null | tr '\n' ' ')"
echo "workspace_public=$([ -d /srv/workspace/public ] && echo yes || echo no)"
echo "uptime_seconds=$(cut -d. -f1 /proc/uptime)"
"""

# The node's verified cache feeds every development Instance; a drift only logs on the agent.
DIAGNOSE_NODE = r"""
set +e
for f in /var/cache/*/php-data-bridge/*.tar.gz; do
  [ -f "$f" ] && echo "cache.$f=$(sha256sum < "$f" | cut -d' ' -f1)"
done
echo "drift_log_lines=$(journalctl -q -u orbit-agent.service --since -3h -o cat --no-pager 2>/dev/null | grep -c 'PHP Data Bridge cache drift')"
"""


def diagnose(run, node, container, app):
    """Sanitized facts about why the managed bridge is missing, written to evidence and summarized for the failure."""
    inside = container_sh(run, node, container, DIAGNOSE_CONTAINER)
    outside = run.fleet.sh(node, DIAGNOSE_NODE, timeout=60)
    facts = {**key_values(inside.stdout), **key_values(outside.stdout)}
    caches = {key[len('cache.'):]: value for key, value in facts.items() if key.startswith('cache.')}
    facts['pinned_cache_verified'] = any(path.endswith(f'/{fx.BRIDGE_SHA256}.tar.gz') and digest == fx.BRIDGE_SHA256
                                         for path, digest in caches.items())
    run.evidence_text(f'php-bridge-{app}-diagnosis.json', json.dumps({'app': app, **facts}, indent=2))
    return '; '.join(f'{key}={value}' for key, value in facts.items())


@registry.step('php_bridge_app_fixture', ('setup',), {'on', 'app', 'container'}, lock='global', names_node=True)
def php_bridge_app_fixture(run, args):
    """Stage a fixture app with `vendor/` from its committed lock and start the `PHP_DATA_BRIDGE=off` sibling."""
    node, app, container = args['on'], str(args['app']), str(args['container'])
    if app not in fx.APPS:
        return [f'php_bridge_app_fixture: unknown app {app!r}, expected one of {sorted(fx.APPS)}']
    if not container:
        return [f'php_bridge_app_fixture {app}: the Instance has no container']
    lock = fx.lock_facts(app)
    if lock['framework_locked'] != 'v' + fx.APPS[app]['version']:
        return [f"php_bridge_app_fixture {app}: the lock pins {lock['framework_locked']}"]

    found = container_sh(run, node, container, DISCOVER)
    if found.returncode == 3:
        # The Agent did not apply the managed bridge to this development Instance: a finding, not infrastructure.
        return [f'php_bridge {app}: managed web service: {found.stderr.strip()[-200:]}; '
                f'{diagnose(run, node, container, app)}']
    if found.returncode:
        raise steps.Infra(f'php_bridge {app}: managed web service: exit {found.returncode}: '
                          f'{found.stderr.strip()[-300:]}; {diagnose(run, node, container, app)}')
    managed = key_values(found.stdout)
    decoded = {key: base64.b64decode(managed.get(key, '')).decode() for key in ('caddyfile', 'ini', 'guard')}
    failures = fx.guard_facts(decoded['ini'], decoded['guard'])
    if not managed.get('phprc', '').startswith('/run/credentials/'):
        failures.append(f'php_bridge {app}: the managed service does not read its ini from its credentials')
    if managed.get('managed_env_off') != '0':
        failures.append(f'php_bridge {app}: the managed service has PHP_DATA_BRIDGE in its environment')
    try:
        sibling = fx.sibling_caddyfile(decoded['caddyfile'])
    except ValueError as error:
        failures.append(f'php_bridge {app}: {error}')
    if failures or not managed.get('exec') or not managed.get('path'):
        return failures or [f'php_bridge {app}: cannot read the managed FrankenPHP program or PATH']

    staged = container_sh(run, node, container, stage_script(app, managed['path']), timeout=STAGE_SECONDS)
    if staged.returncode:
        raise steps.Infra(f'php_bridge {app}: stage the app and install vendor/: {staged.stderr.strip()[-600:]}')
    installed = key_values(staged.stdout)
    for key in ('lock_before', 'lock_after'):
        if installed.get(key) != lock['composer_lock_sha256']:
            failures.append(f'php_bridge {app}: {key} composer.lock digest {installed.get(key)} '
                            f"differs from the committed {lock['composer_lock_sha256']}")
    if installed.get('installed') != lock['framework_locked']:
        failures.append(f"php_bridge {app}: vendor/ holds {lock['framework_package']} {installed.get('installed')}")

    # Registered before the start, so a start whose reply is lost is still stopped.
    run.background.append(SiblingTeardown(run, node, container, app))
    started = container_sh(run, node, container, sibling_script(managed['phprc'], managed['exec'], managed['path'],
                                                                sibling), timeout=90)
    if started.returncode:
        raise steps.Infra(f'php_bridge {app}: start the sibling: {started.stderr.strip()[-300:]}')
    began = key_values(started.stdout)
    if began.get('sibling_env_off') != '1':
        failures.append(f'php_bridge {app}: the sibling process does not have PHP_DATA_BRIDGE=off')
    if began.get('sibling_user') != str(fx.APP_UID):
        failures.append(f"php_bridge {app}: the sibling runs as uid {began.get('sibling_user')}")

    facts = {**lock, 'framework_installed': installed.get('installed'), 'vendor_staged_before_requests': True,
             'bridge_version': fx.BRIDGE_VERSION, 'bridge_sha256': fx.BRIDGE_SHA256,
             'managed_unit': managed['unit'], 'sibling_unit': fx.SIBLING_UNIT,
             'sibling_php_data_bridge_off': began.get('sibling_env_off') == '1'}
    state(run)['fixtures'][app] = facts
    run.evidence_text(f'php-bridge-{app}-fixture.json', json.dumps(facts, indent=2))
    return failures


def replies(run, node, container, lines, timeout=120):
    done = container_sh(run, node, container, fx.batch_script(lines), timeout=timeout)
    if done.returncode:
        raise steps.Infra(f'php_bridge requests: exit {done.returncode}: {done.stderr.strip()[-300:]}')
    out = done.stdout.splitlines()
    if len(out) != len(lines):
        raise steps.Infra(f'php_bridge requests: {len(out)} replies for {len(lines)} requests')
    return [fx.parse_reply(line) for line in out]


@registry.step('php_bridge_http_matrix', ('act',), {'on', 'app', 'container'}, lock='global', names_node=True)
def php_bridge_http_matrix(run, args):
    """Send the same three requests to the managed service and the sibling, then check history, storage and logs."""
    node, app, container = args['on'], str(args['app']), str(args['container'])
    if app not in state(run)['fixtures']:
        return [f'php_bridge_http_matrix {app}: php_bridge_app_fixture did not stage this app']
    clock = container_sh(run, node, container, 'date +%s')
    since = clock.stdout.strip()
    if clock.returncode or not since.isdigit():
        raise steps.Infra(f'php_bridge {app}: read the container clock')
    time.sleep(1)  # Log lines of the requests come strictly after `since`.

    lines = [fx.request_script(port, headers) for port in (fx.MANAGED_PORT, fx.SIBLING_PORT)
             for _, headers in fx.REQUESTS]
    answers = iter(replies(run, node, container, lines))
    responses, failures, passes = [], [], {mode: 0 for mode in fx.MODES}
    for mode in fx.MODES:
        for kind, _ in fx.REQUESTS:
            facts, problems = fx.check_response(app, mode, kind, next(answers))
            facts['passed'] = not problems
            passes[mode] += not problems
            responses.append(facts)
            failures += problems

    enabled = [f for f in responses if f['mode'] == 'enabled' and f.get('request_id')]
    history = []
    if enabled:
        paths = [f"/_toolbar/requests/{f['request_id']}" for f in enabled]
        fetched = replies(run, node, container, [fx.request_script(fx.MANAGED_PORT, {}, p) for p in paths]
                          + [fx.request_script(fx.SIBLING_PORT, {}, p) for p in paths])
        for facts, on, off in zip(enabled, fetched[:len(enabled)], fetched[len(enabled):]):
            problems = (fx.check_history(app, facts['request'], facts['request_id'], facts['request'] == 'xhr', on)
                        + fx.check_no_history(app, facts['request'], off))
            history.append({'request': facts['request'], 'enabled_status': on['status'],
                            'disabled_status': off['status'], 'passed': not problems})
            failures += problems

    listed = container_sh(run, node, container, fx.storage_script())
    if listed.returncode:
        raise steps.Infra(f'php_bridge {app}: list the bridge history')
    entries = fx.parse_storage(listed.stdout)
    storage_failures = fx.check_storage(entries, [f['request_id'] for f in enabled])
    failures += storage_failures

    pattern = shlex.quote(fx.LOG_PATTERN)
    counted = container_sh(run, node, container, f"""
managed=$(basename "$(dirname /etc/systemd/system/*-frankenphp.service.d/50-php-data-bridge.conf)" .d)
for unit in "$managed" {fx.SIBLING_UNIT}; do
  echo "$unit=$(journalctl -q -u "$unit" --since @{since} -o cat --no-pager | grep -cE {pattern} || true)"
done
""")
    counts = {unit: int(n) for unit, n in key_values(counted.stdout).items() if n.isdigit()}
    if counted.returncode or len(counts) != 2:
        raise steps.Infra(f'php_bridge {app}: count the web services\' log lines')
    failures += fx.check_log_counts(counts)

    state(run)['results'][app] = passes
    run.evidence_text(f'php-bridge-{app}-responses.json', json.dumps({
        'app': app, 'passes': passes, 'responses': responses, 'history': history,
        'storage': {'directory': fx.history_dir(), 'entries': len(entries), 'passed': not storage_failures},
        'php_error_log_lines': counts, 'failures': failures}, indent=2))
    return failures


@registry.step('php_bridge_http_summary', ('expect',), {'enabled', 'disabled'}, {'apps'})
def php_bridge_http_summary(run, args):
    """Every app answered all its requests in both modes; record the passes with the lock digests."""
    held = state(run)
    apps = list(args.get('apps') or fx.APPS)
    enabled = sum(held['results'].get(app, {}).get('enabled', 0) for app in apps)
    disabled = sum(held['results'].get(app, {}).get('disabled', 0) for app in apps)
    summary = {'apps': apps, 'enabled_passes': enabled, 'disabled_passes': disabled,
               'bridge_version': fx.BRIDGE_VERSION,
               'composer_lock_sha256': {app: held['fixtures'].get(app, {}).get('composer_lock_sha256') for app in apps}}
    run.evidence_text('php-bridge-summary.json', json.dumps(summary, indent=2))
    failures = []
    if enabled != int(args['enabled']):
        failures.append(f"php_bridge: {enabled} enabled passes, expected {args['enabled']}")
    if disabled != int(args['disabled']):
        failures.append(f"php_bridge: {disabled} disabled passes, expected {args['disabled']}")
    return failures

"""Offline checks of the real-framework PHP Data Bridge proof: the response checker and its negative controls."""
import base64
import json
import re
import shlex
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

RUNNER_DIR = Path(__file__).resolve().parents[1]
REPO = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(RUNNER_DIR))
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'instance'))

import php_bridge_http_fixture as fx  # noqa: E402
import registry  # noqa: E402
import steps  # noqa: E402
from step_ops import php_bridge_http as step  # noqa: E402

# What PHP answered on a development Instance whose prepend file was missing: HTTP 200 and a fatal page.
MISSING_PREPEND_BODY = (
    b"<br />\n<b>Warning</b>:  Unknown: Failed to open stream: No such file or directory in <b>Unknown</b> on line "
    b"<b>0</b><br />\n<br />\n<b>Fatal error</b>:  Failed opening required "
    b"'/run/credentials/orbit-frankenphp.service/orbit-bridge.php' (include_path='.:') in <b>Unknown</b> on line "
    b"<b>0</b><br />\n"
)
IDS = {'html': '0123456789abcdef', 'toolbar': 'fedcba9876543210', 'xhr': 'a1b2c3d4e5f60718'}


def page(app, mode):
    return ('<!doctype html><html><head><title>Orbit proof</title></head><body>'
            + fx.expected_marker(app, mode) + '</body></html>').encode()


def toolbar(kind, request_id=None, is_xhr=None):
    request_id = request_id or IDS[kind]
    data = {'request_id': request_id, 'history_available': True,
            'history_row': {'id': request_id, 'is_xhr': kind == 'xhr' if is_xhr is None else is_xhr,
                            'status_code': 200, 'method': 'GET', 'uri': '/'}}
    return base64.b64encode(json.dumps(data).encode()).decode()


def reply(status=200, headers=None, body=b'', curl_exit=0):
    head = f'HTTP/1.1 {status} OK\r\n' + ''.join(f'{k}: {v}\r\n' for k, v in (headers or [])) + '\r\n'
    return fx.parse_http(curl_exit, head, body)


def line(status=200, headers=None, body=b''):
    head = f'HTTP/1.1 {status} OK\r\n' + ''.join(f'{k}: {v}\r\n' for k, v in (headers or [])) + '\r\n'
    return f'0 {base64.b64encode(head.encode()).decode()} {base64.b64encode(body).decode()}'


def app_reply(app, mode, kind, **extra):
    headers = [('Content-Type', 'text/html; charset=UTF-8'), ('Content-Security-Policy', fx.CSP)]
    if mode == 'enabled':
        headers.append(('x-toolbar', toolbar(kind)))
    headers += extra.get('more', [])
    return reply(200, headers, extra.get('body', page(app, mode)))


def history_reply(kind):
    body = json.dumps({'summary': {'id': IDS[kind], 'is_xhr': kind == 'xhr'}, 'raw': {'request_id': IDS[kind]}})
    return reply(200, [('Content-Type', 'application/json')], body.encode())


def storage(ids, mode='600'):
    base = f'/tmp/php-data-bridge-{fx.APP_UID}'
    rows = [f'33 700 d {base}', f'33 700 d {fx.history_dir()}']
    rows += [f'33 {mode} f {fx.history_dir()}/{i}.json' for i in ids]
    return fx.parse_storage('\n'.join(rows))


class ValidResponses(unittest.TestCase):
    def test_accepts_every_paired_response_of_both_apps(self):
        for app in fx.APPS:
            for mode in fx.MODES:
                for kind, _ in fx.REQUESTS:
                    with self.subTest(app=app, mode=mode, kind=kind):
                        facts, failures = fx.check_response(app, mode, kind, app_reply(app, mode, kind))
                        self.assertEqual(failures, [])
                        self.assertTrue(facts['csp_intact'])
                        self.assertEqual(facts['toolbar_header'], 'x-toolbar' if mode == 'enabled' else None)
                        if mode == 'enabled':
                            self.assertEqual((facts['request_id'], facts['is_xhr']), (IDS[kind], kind == 'xhr'))
                        self.assertNotIn('body', facts)

    def test_accepts_the_summary_header_of_a_large_payload(self):
        summary = reply(200, [('Content-Security-Policy', fx.CSP), ('x-toolbar-summary', toolbar('xhr'))],
                        page('symfony', 'enabled'))
        facts, failures = fx.check_response('symfony', 'enabled', 'xhr', summary)
        self.assertEqual(failures, [])
        self.assertEqual(facts['toolbar_header'], 'x-toolbar-summary')

    def test_accepts_served_history_private_storage_and_quiet_logs(self):
        for kind in IDS:
            self.assertEqual(fx.check_history('laravel', kind, IDS[kind], kind == 'xhr', history_reply(kind)), [])
            self.assertEqual(fx.check_no_history('laravel', kind, reply(404, [], b'<html>Not Found</html>')), [])
        entries = storage(IDS.values())
        entries[f'{fx.history_dir()}/prune.lock'] = (33, '660', 'f')
        self.assertEqual(fx.check_storage(entries, IDS.values()), [])
        self.assertEqual(fx.check_log_counts({'orbit-frankenphp.service': 0, fx.SIBLING_UNIT: 0}), [])

    def test_history_lives_under_the_hash_of_the_app_base_path(self):
        self.assertEqual(fx.history_dir(), '/tmp/php-data-bridge-33/'
                         'ff950439a0ad87efa4c6ca721a6ac4499ab72b67d463be9c95b2d24bb5d88de7')


class NegativeControls(unittest.TestCase):
    def test_rejects_the_missing_prepend_fatal_page_answered_with_http_200(self):
        for mode in fx.MODES:
            fatal = reply(200, [('Content-Type', 'text/html; charset=UTF-8'), ('X-Powered-By', 'PHP/8.5.13')],
                          MISSING_PREPEND_BODY)
            facts, failures = fx.check_response('laravel', mode, 'html', fatal)
            self.assertEqual(facts['status'], 200)
            self.assertTrue(any('PHP error message' in f for f in failures), failures)
            self.assertTrue(any('not the laravel fixture page' in f for f in failures), failures)
            self.assertTrue(any('Content-Security-Policy' in f for f in failures), failures)

    def test_rejects_a_fatal_appended_to_the_right_page(self):
        body = page('laravel', 'enabled') + b'\n<b>Fatal error</b>:  Allowed memory size exhausted'
        _, failures = fx.check_response('laravel', 'enabled', 'html', app_reply('laravel', 'enabled', 'html', body=body))
        self.assertEqual(failures, ['laravel enabled html: the body holds a PHP error message'])

    def test_rejects_a_response_from_the_wrong_app(self):
        _, failures = fx.check_response('laravel', 'enabled', 'html', app_reply('symfony', 'enabled', 'html'))
        self.assertEqual(failures, ['laravel enabled html: the body is not the laravel fixture page in enabled mode'])
        _, failures = fx.check_response('symfony', 'disabled', 'xhr', app_reply('laravel', 'disabled', 'xhr'))
        self.assertEqual(failures, ['symfony disabled xhr: the body is not the symfony fixture page in disabled mode'])

    def test_rejects_a_page_whose_prepend_did_not_run_as_the_mode_says(self):
        # The managed service without the bridge, or a sibling that still loaded it.
        _, failures = fx.check_response('laravel', 'enabled', 'html',
                                        app_reply('laravel', 'enabled', 'html', body=page('laravel', 'disabled')))
        self.assertIn('not the laravel fixture page', failures[0])
        twice = page('laravel', 'disabled').replace(b'data-guard="1"', b'data-guard="2"')
        _, failures = fx.check_response('laravel', 'disabled', 'html',
                                        app_reply('laravel', 'disabled', 'html', body=twice))
        self.assertIn('not the laravel fixture page', failures[0])

    def test_rejects_a_changed_csp_an_injection_and_a_disabled_toolbar_header(self):
        weak = reply(200, [('Content-Security-Policy', "default-src 'self' 'unsafe-inline'"),
                           ('x-toolbar', toolbar('html'))], page('laravel', 'enabled'))
        self.assertIn('Content-Security-Policy', fx.check_response('laravel', 'enabled', 'html', weak)[1][0])
        injected = page('laravel', 'enabled').replace(b'</body>', b'<script>window.__LARAVEL_TOOLBAR_DATA__={}</script></body>')
        self.assertIn('injection', fx.check_response('laravel', 'enabled', 'html',
                                                     app_reply('laravel', 'enabled', 'html', body=injected))[1][0])
        leaked = app_reply('symfony', 'disabled', 'html', more=[('x-toolbar-summary', toolbar('html'))])
        self.assertEqual(fx.check_response('symfony', 'disabled', 'html', leaked)[1],
                         ['symfony disabled html: a disabled service sent a toolbar header'])

    def test_rejects_a_missing_doubled_or_wrong_toolbar_header(self):
        bare = reply(200, [('Content-Security-Policy', fx.CSP)], page('laravel', 'enabled'))
        self.assertIn('exactly one', fx.check_response('laravel', 'enabled', 'html', bare)[1][0])
        both = app_reply('laravel', 'enabled', 'xhr', more=[('x-toolbar-summary', toolbar('xhr'))])
        self.assertIn('exactly one', fx.check_response('laravel', 'enabled', 'xhr', both)[1][0])
        wrong = reply(200, [('Content-Security-Policy', fx.CSP), ('x-toolbar', toolbar('html', is_xhr=True))],
                      page('laravel', 'enabled'))
        self.assertIn('is_xhr', fx.check_response('laravel', 'enabled', 'html', wrong)[1][0])
        garbage = reply(200, [('Content-Security-Policy', fx.CSP), ('x-toolbar', 'not json')], page('laravel', 'enabled'))
        self.assertIn('Base64 JSON', fx.check_response('laravel', 'enabled', 'html', garbage)[1][0])

    def test_rejects_wrong_history_leaky_storage_and_error_logs(self):
        other = reply(200, [], json.dumps({'summary': {'is_xhr': False}, 'raw': {'request_id': IDS['xhr']}}).encode())
        self.assertIn('raw.request_id', fx.check_history('laravel', 'html', IDS['html'], False, other)[0])
        served = reply(200, [], json.dumps({'raw': {'request_id': IDS['html']}}).encode())
        self.assertIn('served bridge history', fx.check_no_history('laravel', 'html', served)[1])
        self.assertEqual(len(fx.check_storage(storage(IDS.values(), mode='644'), IDS.values())), 3)
        self.assertIn('expected (33, 600', fx.check_storage(storage(IDS.values(), mode='644'), IDS.values())[0])
        self.assertIn('no history file', ''.join(fx.check_storage(storage(['0123456789abcdef']), IDS.values())))
        self.assertIn('did not send', ''.join(fx.check_storage(storage([*IDS.values(), '1111111111111111']),
                                                               IDS.values())))
        self.assertIn('expected', fx.check_storage({}, [])[0])
        self.assertEqual(fx.check_log_counts({fx.SIBLING_UNIT: 2}),
                         [f'{fx.SIBLING_UNIT}: 2 PHP error or bridge fault log lines'])


class Fixture(unittest.TestCase):
    def test_committed_locks_pin_the_framework_versions_without_toolbar_packages(self):
        for app, want in (('laravel', 'v12.77.0'), ('symfony', 'v8.2.1')):
            facts = fx.lock_facts(app)
            self.assertEqual(facts['framework_locked'], want)
            self.assertRegex(facts['composer_lock_sha256'], r'^[0-9a-f]{64}$')
            lock = json.loads((fx.app_root(app) / 'composer.lock').read_text())
            names = {p['name'] for p in lock['packages'] + lock['packages-dev']}
            self.assertFalse({n for n in names if re.search(r'debugbar|toolbar|web-profiler|telescope', n)})
            self.assertTrue(all(p['dist']['type'] == 'zip' for p in lock['packages']))
            self.assertIn('composer.lock', fx.app_files(app))
            self.assertIn('public/index.php', fx.app_files(app))
            self.assertFalse([f for f in fx.app_files(app) if f.startswith(('vendor/', 'var/'))])

    def test_the_case_projects_have_distinct_repository_identities(self):
        # The Gateway refuses a second Project with a repository another Project holds (409
        # project.repository_identity_conflict); project_fixture defaults every URL to laravel/prompts.
        import yaml
        cases = yaml.safe_load((REPO / 'swamp/proof/instance/create.cases.yaml').read_text())['cases']
        case = next(c for c in cases if c['id'] == 'php-data-bridge-real-framework-responses')
        urls = [s['project_fixture'].get('repository_url', 'https://github.com/laravel/prompts.git')
                for s in case['setup'] if 'project_fixture' in s]
        self.assertEqual(len(urls), 2)
        self.assertEqual(len(set(urls)), len(urls), urls)

    def test_the_bridge_pin_matches_core_yaml(self):
        core = (REPO / 'crates/core-yaml/core.yaml').read_text()
        section = core[core.index('  php-data-bridge:'):]
        self.assertIn(f'version: "{fx.BRIDGE_VERSION}"', section[:400])
        self.assertIn(f'sha256: {fx.BRIDGE_SHA256}', section[:600])

    def test_the_sibling_runs_the_rendered_managed_caddyfile_on_loopback(self):
        template = (REPO / 'crates/agent/assets/instances/frankenphp.Caddyfile').read_text()
        site = '    root * "/srv/workspace/public"\n    handle /__orbit/vite* {\n    }\n    handle {\n        php_server\n    }\n'
        managed = (template.replace('__ORBIT_PROXY__', '10.0.0.1').replace('__ORBIT_PORT__', '8080')
                   .replace('__ORBIT_METRICS_PORT__', '2020').replace('__ORBIT_SITE__', site))
        sibling = fx.sibling_caddyfile(managed)
        self.assertIn(':18080 {\n    bind 127.0.0.1\n', sibling)
        self.assertIn(':18081 {\n    bind 127.0.0.1\n', sibling)
        self.assertNotIn(':8080 {', sibling)
        self.assertEqual(sibling.replace(':18080 {\n    bind 127.0.0.1\n', ':8080 {\n')
                         .replace(':18081 {\n    bind 127.0.0.1\n', ':2020 {\n'), managed)
        with self.assertRaises(ValueError):
            fx.sibling_caddyfile(managed.replace('php_server\n', 'php_server {\n            worker index.php\n        }\n'))

    def test_guard_facts_need_the_pinned_archive_and_the_off_switch(self):
        guard = (REPO / 'crates/agent/assets/instances/php-bridge.php').read_text()
        ini = 'auto_prepend_file = "${CREDENTIALS_DIRECTORY}/orbit-bridge.php"\n'
        pinned = guard.replace('__ARCHIVE__', f'/etc/orbit/php-data-bridge/0.3.1-{fx.BRIDGE_SHA256}.tar.gz') \
                      .replace('__SHA256__', fx.BRIDGE_SHA256)
        self.assertEqual(fx.guard_facts(ini, pinned), [])
        self.assertEqual(len(fx.guard_facts(ini + ini, pinned.replace('0.3.1-', '0.3.0-'))), 2)

    def test_scripts_quote_their_arguments_and_parse(self):
        command = fx.request_script(8080, {'X-Requested-With': 'XMLHttpRequest'})
        words = shlex.split(command.split('rc=0; ', 1)[1].split(' 2>/dev/null', 1)[0])
        self.assertEqual(words[:3], ['curl', '--noproxy', '*'])
        self.assertIn('X-Requested-With: XMLHttpRequest', words)
        self.assertIn('http://127.0.0.1:8080/', words)
        scripts = [fx.matrix_script(), fx.storage_script(), step.DISCOVER, step.stage_script('symfony', '/usr/bin'),
                   step.sibling_script('/run/credentials/orbit-frankenphp.service', '/opt/php/bin/frankenphp',
                                       '/usr/bin', 'x\n')]
        for script in scripts:
            done = subprocess.run(['sh', '-n'], input=script, text=True, capture_output=True)
            self.assertEqual(done.returncode, 0, done.stderr)

    def test_reply_lines_round_trip(self):
        parsed = fx.parse_reply(line(200, [('X-Toolbar', 'abc'), ('Set', 'a'), ('Set', 'b')], b'body'))
        self.assertEqual((parsed['status'], parsed['body']), (200, b'body'))
        self.assertEqual(parsed['headers'], {'x-toolbar': ['abc'], 'set': ['a', 'b']})
        with self.assertRaises(ValueError):
            fx.parse_reply('0 onlytwo')


class FakeFleet:
    """Answers the container scripts the steps send, by what each script does."""

    def __init__(self, matrix):
        self.nodes = {'app-dev': {'instance': 'app-dev'}}
        self.matrix = matrix
        self.scripts = []
        self.teardown = 'sibling_active=inactive\nlistening=no\nfiles=0\n'

    def sh(self, node, command, timeout=60, stdin_text=None, read=False):
        self.scripts.append(stdin_text)
        script = stdin_text or ''
        if script.strip() == 'date +%s':
            out = '1000\n'
        elif '/_toolbar/requests/' in script:
            out = '\n'.join([line(200, [], json.dumps({'summary': {'is_xhr': k == 'xhr'},
                                                        'raw': {'request_id': IDS[k]}}).encode()) for k in IDS]
                            + [line(404, [], b'Not Found')] * 3) + '\n'
        elif 'find /tmp/php-data-bridge' in script:
            out = '\n'.join(f'{v[0]} {v[1]} {v[2]} {k}' for k, v in storage(IDS.values()).items()) + '\n'
        elif 'journalctl' in script:
            out = f'orbit-frankenphp.service=0\n{fx.SIBLING_UNIT}=0\n'
        elif 'systemctl stop' in script:
            out = self.teardown
        else:
            out = '\n'.join(self.matrix) + '\n'
        return subprocess.CompletedProcess([], 0, out, '')


class Run:
    def __init__(self, fleet):
        self.fleet = fleet
        self.background = []
        self.evidence = {}
        self.php_bridge = {'fixtures': {'laravel': fx.lock_facts('laravel')}, 'results': {}}

    def evidence_text(self, name, text):
        self.evidence[name] = text


def matrix_lines(app, body=None):
    rows = []
    for mode in fx.MODES:
        for kind, _ in fx.REQUESTS:
            headers = [('Content-Security-Policy', fx.CSP)] + ([('x-toolbar', toolbar(kind))] if mode == 'enabled' else [])
            rows.append(line(200, headers, body or page(app, mode)))
    return rows


class Steps(unittest.TestCase):
    def setUp(self):
        step.time.sleep = lambda _: None

    def test_steps_are_registered(self):
        table = registry.table()
        for name in ('php_bridge_app_fixture', 'php_bridge_http_matrix', 'php_bridge_http_summary'):
            self.assertIn(name, table)
        self.assertEqual(table['php_bridge_app_fixture'].phases, ('setup',))

    def test_matrix_records_twelve_sanitized_passes_across_both_apps(self):
        run = Run(FakeFleet(matrix_lines('laravel')))
        args = {'on': 'app-dev', 'app': 'laravel', 'container': 'instance-1'}
        self.assertEqual(step.php_bridge_http_matrix(run, args), [])
        self.assertEqual(run.php_bridge['results']['laravel'], {'enabled': 3, 'disabled': 3})
        evidence = run.evidence['php-bridge-laravel-responses.json']
        self.assertNotIn('laravel ok', evidence)
        self.assertNotIn('x-toolbar"', evidence.replace('"toolbar_header": "x-toolbar"', ''))
        run.php_bridge['results']['symfony'] = {'enabled': 3, 'disabled': 3}
        run.php_bridge['fixtures']['symfony'] = fx.lock_facts('symfony')
        self.assertEqual(step.php_bridge_http_summary(run, {'enabled': 6, 'disabled': 6}), [])
        summary = json.loads(run.evidence['php-bridge-summary.json'])
        self.assertEqual(summary['composer_lock_sha256']['symfony'], fx.lock_facts('symfony')['composer_lock_sha256'])

    def test_matrix_fails_on_the_missing_prepend_page_and_counts_no_pass(self):
        run = Run(FakeFleet(matrix_lines('laravel', body=MISSING_PREPEND_BODY)))
        failures = step.php_bridge_http_matrix(run, {'on': 'app-dev', 'app': 'laravel', 'container': 'instance-1'})
        self.assertTrue(failures)
        self.assertEqual(run.php_bridge['results']['laravel'], {'enabled': 0, 'disabled': 0})
        self.assertNotIn('Fatal error', run.evidence['php-bridge-laravel-responses.json'].split('"failures"')[0])
        self.assertTrue(step.php_bridge_http_summary(run, {'apps': ['laravel'], 'enabled': 3, 'disabled': 3}))

    def test_a_missing_managed_bridge_fails_with_sanitized_attribution(self):
        class Fleet:
            nodes = {'app-dev': {'instance': 'app-dev'}}

            def __init__(self):
                self.calls = []

            def sh(self, node, command, timeout=60, stdin_text=None, read=False):
                script = stdin_text or command
                self.calls.append(script)
                if 'exec=' in script:
                    return subprocess.CompletedProcess([], 3, '', 'expected one managed PHP Data Bridge drop-in\n')
                if 'dropin_dirs' in script:
                    out = ('dropins=\ndropin_dirs=\nunit.orbit-frankenphp.service=active/running phprc=0 dropins=\n'
                           'caddyfile./etc/orbit/frankenphp.Caddyfile=managed:1 php_server:2 worker:0 vite:1\n'
                           'ini_overrides=\nguest_archives=\n')
                else:
                    out = f'cache./var/cache/orbit/php-data-bridge/{fx.BRIDGE_SHA256}.tar.gz=deadbeef\ndrift_log_lines=2\n'
                return subprocess.CompletedProcess([], 0, out, '')

        run = Run(Fleet())
        failures = step.php_bridge_app_fixture(run, {'on': 'app-dev', 'app': 'laravel', 'container': 'instance-1'})
        self.assertEqual(len(failures), 1)
        self.assertIn('expected one managed PHP Data Bridge drop-in', failures[0])
        self.assertIn('drift_log_lines=2', failures[0])
        diagnosis = json.loads(run.evidence['php-bridge-laravel-diagnosis.json'])
        self.assertFalse(diagnosis['pinned_cache_verified'])
        self.assertEqual(diagnosis['unit.orbit-frankenphp.service'], 'active/running phprc=0 dropins=')
        self.assertEqual(run.background, [])  # Nothing was staged or started, so nothing to tear down.
        for script in (step.DIAGNOSE_CONTAINER, step.DIAGNOSE_NODE):
            self.assertEqual(subprocess.run(['sh', '-n'], input=script, text=True).returncode, 0)

    def test_teardown_is_confirmed_or_fails_the_case(self):
        fleet = FakeFleet([])
        run = Run(fleet)
        step.SiblingTeardown(run, 'app-dev', 'instance-1', 'laravel').finish(30)
        self.assertTrue(json.loads(run.evidence['php-bridge-laravel-teardown.json'])['confirmed'])
        fleet.teardown = 'sibling_active=active\nlistening=yes\nfiles=1\n'
        with self.assertRaises(steps.Infra):
            step.SiblingTeardown(run, 'app-dev', 'instance-1', 'symfony').finish(30)
        self.assertFalse(json.loads(run.evidence['php-bridge-symfony-teardown.json'])['confirmed'])


if __name__ == '__main__':
    unittest.main()

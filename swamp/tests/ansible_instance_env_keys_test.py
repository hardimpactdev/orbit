"""Run the production connection-key rule against a fake `incus` under a temp directory, unprivileged."""
import hashlib
import hmac
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / 'swamp/ansible/instance_env_keys.py'
PLAYBOOK = ROOT / 'swamp/ansible/instance-connection-environment.yml'
WORKFLOW = ROOT / 'swamp/workflows/workflow-operation-instance-connection-environment.yaml'
SECRET = 'pw-Secret$1"x'
# The Gateway's per-Instance fingerprint key, as the vault copy carries it.
FINGERPRINT_KEY = 'a' * 64


def fingerprint(key, value, fingerprint_key=FINGERPRINT_KEY):
    """The fingerprint the Gateway records for a value Orbit wrote: HMAC-SHA256 of the key, a NUL byte and the value."""
    return hmac.new(fingerprint_key.encode(), key.encode() + b'\0' + value, hashlib.sha256).hexdigest()
LINES = {
    'DB_CONNECTION': 'DB_CONNECTION="mysql"',
    'DB_HOST': 'DB_HOST="10.44.0.7"',
    'DB_PORT': 'DB_PORT="3306"',
    'DB_DATABASE': 'DB_DATABASE="servauto"',
    'DB_USERNAME': 'DB_USERNAME="servauto_app_default"',
    'DB_PASSWORD': 'DB_PASSWORD="pw-Secret\\$1\\"x"',
}


class EnvKeysTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='orbit-env-keys-')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / 'app').mkdir()
        self.envfile = self.root / 'app/.env'
        self.bin = self.root / 'bin'
        self.bin.mkdir()
        self.calls = self.root / 'calls.json'
        self.calls.write_text('[]')
        fake = self.bin / 'incus'
        fake.write_text('''#!/usr/bin/python3
import json, os, subprocess, sys
from pathlib import Path
root = Path(os.environ['KEYS_FIXTURE'])
args = sys.argv[1:]
calls = json.loads((root / 'calls.json').read_text())
calls.append(args)
(root / 'calls.json').write_text(json.dumps(calls))
if args[:3] != ['--project', 'fixture', 'exec'] and args[:4] != ['--project', 'fixture', 'file', 'delete']:
    sys.exit(91)
if 'delete' in args:
    if args[-1] != 'fixture/srv/workspace/app/.env.orbit-keys':
        sys.exit(92)
    try:
        (root / 'app/.env.orbit-keys').unlink()
    except FileNotFoundError:
        sys.stderr.write('Error: file does not exist\\n')
        sys.exit(1)
    sys.exit(0)
args = [x.replace('/srv/workspace/app', str(root / 'app')) for x in args[args.index('--') + 1:]]
sys.exit(subprocess.run(args).returncode)
''')
        fake.chmod(0o755)
        self.env = {**os.environ, 'PATH': str(self.bin) + ':' + os.environ['PATH'], 'KEYS_FIXTURE': str(self.root)}

    def run_rule(self, data=None, lines=None, check=True, remove=None, raw=None):
        """`remove` maps each key to withdraw to the value Orbit wrote for it; `raw` is the vault copy's removal part as given."""
        if data is not None:
            self.envfile.write_bytes(data)
        removal = raw if raw is not None else {} if remove is None else {
            'remove': {key: fingerprint(key, value) for key, value in remove.items()}, 'fingerprint_key': FINGERPRINT_KEY}
        given = {'lines': LINES if lines is None else lines, **removal}
        result = subprocess.run([sys.executable, '-c', SOURCE.read_text(), 'fixture', 'fixture', '/srv/workspace/app/.env'],
                                input=json.dumps(given).encode(), env=self.env, capture_output=True, check=False)
        self.assertNotIn(SECRET.encode(), result.stdout + result.stderr)
        self.assertNotIn(b'Secret', result.stdout + result.stderr)
        for call in json.loads(self.calls.read_text()):
            self.assertFalse(any('Secret' in argument for argument in call))
        if check:
            self.assertEqual(result.returncode, 0, result.stdout)
        return json.loads(result.stdout)

    def test_hand_set_keys_are_replaced_and_every_other_byte_stays(self):
        before = (b'\xef\xbb\xbf# servauto\nAPP_NAME="Servauto"\nAPP_KEY=base64:abc=\n\nDB_CONNECTION=mysql\nDB_HOST=127.0.0.1\r\n'
                  b'DB_PORT=3308\nDB_DATABASE=servauto\nDB_USERNAME=root\nDB_PASSWORD=old-secret\n# DB_HOST=commented\n'
                  b'MULTI="first\nDB_HOST=inside\nlast"\nVITE_APP_NAME="${APP_NAME}"\nLAST=no-newline')
        result = self.run_rule(before)
        self.assertEqual(result['status'], 'changed')
        self.assertEqual(result['written'], sorted(LINES))
        self.assertEqual(result['added'] + result['kept'] + result['unchanged'], [])
        expected = (b'\xef\xbb\xbf# servauto\nAPP_NAME="Servauto"\nAPP_KEY=base64:abc=\n\nDB_CONNECTION="mysql"\nDB_HOST="10.44.0.7"\r\n'
                    b'DB_PORT="3306"\nDB_DATABASE="servauto"\nDB_USERNAME="servauto_app_default"\nDB_PASSWORD="pw-Secret\\$1\\"x"\n'
                    b'# DB_HOST=commented\nMULTI="first\nDB_HOST=inside\nlast"\nVITE_APP_NAME="${APP_NAME}"\nLAST=no-newline')
        self.assertEqual(self.envfile.read_bytes(), expected)
        stamp = self.envfile.stat().st_mtime_ns
        again = self.run_rule()
        self.assertEqual((again['status'], again['unchanged']), ('unchanged', sorted(LINES)))
        self.assertEqual(self.envfile.stat().st_mtime_ns, stamp)
        self.assertFalse((self.root / 'app/.env.orbit-keys').exists())

    def test_missing_keys_are_added_at_the_end(self):
        result = self.run_rule(b'APP_NAME=x\nDB_HOST=old')
        self.assertEqual(result['written'], ['DB_HOST'])
        self.assertEqual(result['added'], sorted(set(LINES) - {'DB_HOST'}))
        data = self.envfile.read_bytes()
        self.assertTrue(data.startswith(b'APP_NAME=x\nDB_HOST="10.44.0.7"\n'))
        self.assertTrue(data.endswith(b'DB_USERNAME="servauto_app_default"\n'))
        self.assertEqual(data.count(b'DB_CONNECTION='), 1)

    def test_a_reference_value_stays_and_is_named(self):
        before = b'DB_HOST=old\nDB_PASSWORD="${MYSQL_PASSWORD}"\nexport DB_PORT=3308\nDB_DATABASE=a\nDB_DATABASE=b\n'
        result = self.run_rule(before, {k: LINES[k] for k in ['DB_HOST', 'DB_PASSWORD', 'DB_PORT', 'DB_DATABASE']})
        self.assertEqual(result['kept'], ['DB_PASSWORD'])
        self.assertEqual(sorted(result['written']), ['DB_DATABASE', 'DB_HOST', 'DB_PORT'])
        self.assertEqual(self.envfile.read_bytes(),
                         b'DB_HOST="10.44.0.7"\nDB_PASSWORD="${MYSQL_PASSWORD}"\nDB_PORT="3306"\nDB_DATABASE="servauto"\nDB_DATABASE="servauto"\n')

    def test_an_escaped_quote_on_a_continuation_line_does_not_end_the_value(self):
        before = b'KEY="multi\nline with \\"esc\nDB_HOST=inner\nend"\nDB_HOST=old\n'
        result = self.run_rule(before, {'DB_HOST': LINES['DB_HOST']})
        self.assertEqual(result['written'], ['DB_HOST'])
        self.assertEqual(self.envfile.read_bytes(), before.replace(b'DB_HOST=old', b'DB_HOST="10.44.0.7"'))

    def test_an_escaped_dollar_brace_that_orbit_wrote_is_a_value_not_a_reference(self):
        line = 'DB_PASSWORD="a\\${b"'
        self.run_rule(b'DB_PASSWORD=old\n', {'DB_PASSWORD': line})
        again = self.run_rule(lines={'DB_PASSWORD': line})
        self.assertEqual((again['unchanged'], again['kept']), (['DB_PASSWORD'], []))
        self.assertEqual(self.envfile.read_bytes(), line.encode() + b'\n')

    def test_multiline_values_are_grouped_as_phpdotenv_groups_them(self):
        for opener in [b'\xef\xbb\xbfA', b'1A', b'\xc3\xa9A', b'\x0bA', b'export\tA']:
            before = opener + b'="x\nDB_HOST=inner\n"\nDB_HOST=old\n'
            result = self.run_rule(before, {'DB_HOST': LINES['DB_HOST']})
            self.assertEqual(result['written'], ['DB_HOST'], opener)
            self.assertEqual(self.envfile.read_bytes(), before.replace(b'DB_HOST=old', b'DB_HOST="10.44.0.7"'), opener)

    def test_a_key_on_the_first_line_keeps_the_bom_and_quoted_names_count(self):
        result = self.run_rule(b'\xef\xbb\xbfDB_HOST=old\n"DB_PORT"=1\n', {k: LINES[k] for k in ['DB_HOST', 'DB_PORT']})
        self.assertEqual(sorted(result['written']), ['DB_HOST', 'DB_PORT'])
        self.assertEqual(self.envfile.read_bytes(), b'\xef\xbb\xbfDB_HOST="10.44.0.7"\nDB_PORT="3306"\n')

    def test_a_detached_apps_keys_are_removed_and_keys_orbit_never_wrote_stay(self):
        # Instance 4321, 2026-12-04: after `instance:websocket:remove`, the sync left all seven keys, the deleted app's secret too.
        # The values Orbit wrote, unchanged since: each line goes.
        reverb = {'BROADCAST_CONNECTION': b'reverb', 'REVERB_APP_ID': b'1001', 'REVERB_APP_KEY': b'key', 'REVERB_APP_SECRET': b'gone-secret', 'REVERB_HOST': b'reverb.orbit', 'REVERB_PORT': b'8443', 'REVERB_SCHEME': b'https'}
        before = (b'\xef\xbb\xbfBROADCAST_CONNECTION="reverb"\nAPP_NAME="Omega"\nREVERB_APP_ID="1001"\nREVERB_APP_KEY="key"\r\n'
                  b'REVERB_APP_SECRET="gone-secret"\n# REVERB_HOST=commented\nREVERB_HOST="reverb.orbit"\nREVERB_PORT="8443"\n'
                  b'VITE_REVERB_APP_KEY="${REVERB_APP_KEY}"\nREVERB_SCHEME="https"\nCUSTOM=kept')
        result = self.run_rule(before, lines={}, remove=reverb)
        self.assertEqual(result['status'], 'changed')
        self.assertEqual(result['removed'], sorted(reverb))
        self.assertEqual(result['written'] + result['added'] + result['kept'] + result['unchanged'], [])
        self.assertEqual(self.envfile.read_bytes(),
                         b'\xef\xbb\xbfAPP_NAME="Omega"\n# REVERB_HOST=commented\nVITE_REVERB_APP_KEY="${REVERB_APP_KEY}"\nCUSTOM=kept')
        self.assertFalse((self.root / 'app/.env.orbit-keys').exists())
        again = self.run_rule(lines={}, remove=reverb)
        self.assertEqual((again['status'], again['removed']), ('unchanged', []))

    def test_removal_beside_writes_keeps_a_reference_and_an_appended_assignment(self):
        # Orbit wrote REVERB_APP_SECRET=a; someone appended REVERB_APP_SECRET=b. Only Orbit's value goes.
        before = b'DB_HOST=old\nREVERB_APP_SECRET=a\nREVERB_APP_KEY="${OWN_KEY}"\nREVERB_APP_SECRET=b\n'
        result = self.run_rule(before, {'DB_HOST': LINES['DB_HOST']},
                               remove={'REVERB_APP_KEY': b'${OWN_KEY}', 'REVERB_APP_SECRET': b'a', 'ABSENT_KEY': b'x'})
        self.assertEqual((result['written'], result['removed'], result['kept']),
                         (['DB_HOST'], ['REVERB_APP_SECRET'], ['REVERB_APP_KEY', 'REVERB_APP_SECRET']))
        self.assertEqual(self.envfile.read_bytes(), b'DB_HOST="10.44.0.7"\nREVERB_APP_KEY="${OWN_KEY}"\nREVERB_APP_SECRET=b\n')

    def test_a_value_someone_replaced_or_appended_stays(self):
        # Orbit wrote BROADCAST_CONNECTION="reverb"; then someone replaced it by hand, or appended a second assignment.
        replaced = b'APP_NAME=x\nBROADCAST_CONNECTION=log\n'
        result = self.run_rule(replaced, lines={}, remove={'BROADCAST_CONNECTION': b'reverb'})
        self.assertEqual((result['status'], result['removed'], result['kept']), ('unchanged', [], ['BROADCAST_CONNECTION']))
        self.assertEqual(self.envfile.read_bytes(), replaced)
        appended = b'BROADCAST_CONNECTION="reverb"\nAPP_NAME=x\nBROADCAST_CONNECTION=log\n'
        result = self.run_rule(appended, lines={}, remove={'BROADCAST_CONNECTION': b'reverb'})
        self.assertEqual((result['removed'], result['kept']), (['BROADCAST_CONNECTION'], ['BROADCAST_CONNECTION']))
        self.assertEqual(self.envfile.read_bytes(), b'APP_NAME=x\nBROADCAST_CONNECTION=log\n')
        # Another Instance's fingerprint key matches nothing.
        result = self.run_rule(b'BROADCAST_CONNECTION="reverb"\n', lines={}, raw={
            'remove': {'BROADCAST_CONNECTION': fingerprint('BROADCAST_CONNECTION', b'reverb', 'b' * 64)}, 'fingerprint_key': FINGERPRINT_KEY})
        self.assertEqual((result['removed'], result['kept']), ([], ['BROADCAST_CONNECTION']))

    def test_the_value_is_compared_as_phpdotenv_reads_it(self):
        # The same value in another quoting is the value Orbit wrote; escapes read as phpdotenv reads them.
        before = b'BROADCAST_CONNECTION=reverb # by Orbit\nREVERB_APP_SECRET="a\\"b\\n\\$c"\nREVERB_HOST=\'x y\'\nAPP_NAME=x\n'
        result = self.run_rule(before, lines={}, remove={'BROADCAST_CONNECTION': b'reverb', 'REVERB_APP_SECRET': b'a"b\n$c', 'REVERB_HOST': b'x y'})
        self.assertEqual((result['removed'], result['kept']), (['BROADCAST_CONNECTION', 'REVERB_APP_SECRET', 'REVERB_HOST'], []))
        self.assertEqual(self.envfile.read_bytes(), b'APP_NAME=x\n')

    def test_a_literal_duplicate_goes_and_its_reference_twin_stays(self):
        before = b'REVERB_APP_SECRET=old\nAPP_NAME=x\nREVERB_APP_SECRET=${OWN_SECRET}\n'
        result = self.run_rule(before, lines={}, remove={'REVERB_APP_SECRET': b'old'})
        self.assertEqual((result['removed'], result['kept']), (['REVERB_APP_SECRET'], ['REVERB_APP_SECRET']))
        self.assertEqual(self.envfile.read_bytes(), b'APP_NAME=x\nREVERB_APP_SECRET=${OWN_SECRET}\n')

    def test_a_reference_only_in_a_comment_or_single_quotes_does_not_keep_a_secret(self):
        before = (b'REVERB_APP_SECRET="dummy" # formerly ${SHARED_SECRET}\nREVERB_APP_KEY=\'${OWN_KEY}\'\n'
                  b'REVERB_HOST=reverb.orbit #${OLD_HOST}\nAPP_NAME=x\n')
        result = self.run_rule(before, lines={}, remove={'REVERB_APP_KEY': b'${OWN_KEY}', 'REVERB_APP_SECRET': b'dummy', 'REVERB_HOST': b'reverb.orbit'})
        self.assertEqual((result['removed'], result['kept']), (['REVERB_APP_KEY', 'REVERB_APP_SECRET', 'REVERB_HOST'], []))
        self.assertEqual(self.envfile.read_bytes(), b'APP_NAME=x\n')

    def test_a_quoted_value_that_holds_a_reference_stays(self):
        before = b'REVERB_APP_SECRET="prefix-${SHARED_SECRET}" # shared\nREVERB_HOST=${HOST}\nAPP_NAME=x\n'
        result = self.run_rule(before, lines={}, remove={'REVERB_APP_SECRET': b'prefix-${SHARED_SECRET}', 'REVERB_HOST': b'${HOST}'})
        self.assertEqual((result['removed'], result['kept']), ([], ['REVERB_APP_SECRET', 'REVERB_HOST']))
        self.assertEqual(self.envfile.read_bytes(), before)

    def test_removing_the_only_line_without_a_final_newline_while_writing_another(self):
        result = self.run_rule(b'REVERB_HOST=old', {'DB_HOST': LINES['DB_HOST']}, remove={'REVERB_HOST': b'old'})
        self.assertEqual((result['removed'], result['added']), (['REVERB_HOST'], ['DB_HOST']))
        self.assertEqual(self.envfile.read_bytes(), b'DB_HOST="10.44.0.7"\n')
        self.run_rule(b'REVERB_HOST=old', lines={}, remove={'REVERB_HOST': b'old'})
        self.assertEqual(self.envfile.read_bytes(), b'')

    def test_removing_the_only_line_after_a_bom_keeps_the_bom(self):
        result = self.run_rule(b'\xef\xbb\xbfREVERB_HOST=old', {'DB_HOST': LINES['DB_HOST']}, remove={'REVERB_HOST': b'old'})
        self.assertEqual((result['removed'], result['added']), (['REVERB_HOST'], ['DB_HOST']))
        self.assertEqual(self.envfile.read_bytes(), b'\xef\xbb\xbfDB_HOST="10.44.0.7"\n')
        self.run_rule(b'\xef\xbb\xbfREVERB_HOST=old\n', lines={}, remove={'REVERB_HOST': b'old'})
        self.assertEqual(self.envfile.read_bytes(), b'\xef\xbb\xbf')
        # A BOM file whose first line stays keeps one BOM.
        self.run_rule(b'\xef\xbb\xbfAPP=1\nREVERB_HOST=old\n', lines={}, remove={'REVERB_HOST': b'old'})
        self.assertEqual(self.envfile.read_bytes(), b'\xef\xbb\xbfAPP=1\n')

    def test_a_bare_carriage_return_file_is_refused(self):
        before = b'A=1\rDB_HOST=old\r'
        self.assertEqual(self.run_rule(before, check=False)['error_detail'], 'line endings')
        self.assertEqual(self.envfile.read_bytes(), before)

    def test_owner_group_and_mode_survive_the_replace(self):
        self.envfile.write_bytes(b'DB_HOST=old\n')
        self.envfile.chmod(0o640)
        before = self.envfile.stat()
        self.run_rule()
        after = self.envfile.stat()
        self.assertEqual((before.st_uid, before.st_gid, before.st_mode), (after.st_uid, after.st_gid, after.st_mode))
        self.assertNotEqual(before.st_ino, after.st_ino)

    def test_unsafe_files_and_input_write_nothing(self):
        for data, detail in [(b'DB_HOST="open\nnever closes\n', 'line 1'), (b'DB_HOST="a\nb"\n', 'line 1')]:
            result = self.run_rule(data, check=False)
            self.assertEqual(result, {'error_code': 'env.configuration_invalid', 'error_detail': detail})
            self.assertEqual(self.envfile.read_bytes(), data)
        self.envfile.unlink()
        self.assertEqual(self.run_rule(check=False)['error_detail'], 'file absent')
        (self.root / 'app/target').write_bytes(b'DB_HOST=x\n')
        self.envfile.symlink_to(self.root / 'app/target')
        self.assertEqual(self.run_rule(check=False)['error_detail'], 'file link')
        self.assertEqual((self.root / 'app/target').read_bytes(), b'DB_HOST=x\n')
        self.envfile.unlink()
        self.envfile.write_bytes(b'A=1\n')
        for lines in [{'DB_HOST': 'OTHER="x"'}, {'db_host': 'db_host=x'}, {'DB_HOST': 'DB_HOST="x"\nEVIL=1'}, {'DB_HOST': 'DB_HOST="x"\r'}, {}]:
            self.assertEqual(self.run_rule(lines=lines, check=False)['error_detail'], 'input')
        good = fingerprint('REVERB_HOST', b'x')
        for raw in [{'remove': ['REVERB_HOST'], 'fingerprint_key': FINGERPRINT_KEY}, {'remove': 'A', 'fingerprint_key': FINGERPRINT_KEY},
                    {'remove': {'a=1': good}, 'fingerprint_key': FINGERPRINT_KEY}, {'remove': {'DB_HOST': good}, 'fingerprint_key': FINGERPRINT_KEY},
                    {'remove': {'REVERB_HOST': 'not-a-fingerprint'}, 'fingerprint_key': FINGERPRINT_KEY}, {'remove': {'REVERB_HOST': good}},
                    {'remove': {'REVERB_HOST': good}, 'fingerprint_key': 'short'}]:
            self.assertEqual(self.run_rule(lines={'DB_HOST': LINES['DB_HOST']}, raw=raw, check=False)['error_detail'], 'input')
        self.assertEqual(self.envfile.read_bytes(), b'A=1\n')

    def test_playbook_keeps_values_out_of_argv_and_logs(self):
        playbook = PLAYBOOK.read_text()
        write = playbook[playbook.index('- name: Write the connection keys'):playbook.index('- name: Require a safe key result')]
        self.assertIn('no_log: true', write)
        # A sync with only keys to remove still runs the writer: the sync after a detach removes the app's keys.
        self.assertIn("when: (plan['keys'] + plan.remove | default([])) | length > 0", write)
        self.assertIn("stdin: \"{{ lookup('ansible.builtin.env', 'ORBIT_CONNECTION_ENVIRONMENT') }}\"", write)
        self.assertEqual(playbook.count("'ORBIT_CONNECTION_ENVIRONMENT'"), 1)
        workflow = WORKFLOW.read_text()
        self.assertEqual(workflow.count('vault.get('), 1)
        self.assertIn('ORBIT_CONNECTION_ENVIRONMENT:', workflow)

    def test_a_failed_run_keeps_the_writers_receipt(self):
        # The writer changed the file, then a unit's restart failed: the failure result still names the keys the writer wrote, so the
        # Gateway records them as Orbit's writes. The receipt holds key names only.
        playbook = PLAYBOOK.read_text()
        rescue = playbook[playbook.index('      rescue:'):playbook.index('- name: Fail the environment phase')]
        self.assertIn("connection_keys.rc | default(1) == 0", rescue)
        self.assertIn("(connection_keys.stdout | from_json).status | default('') == 'changed'", rescue)
        self.assertIn("| combine({'environment': connection_keys.stdout | from_json}", rescue)
        self.assertIn("if connection_keys_receipt | default(false) | bool else {})", rescue)

    def test_the_config_clear_runs_as_app_with_its_groups(self):
        import yaml
        play = next(play for play in yaml.safe_load((ROOT / 'swamp/ansible/instance-connection-environment.yml').read_text()) if 'as_app' in play.get('vars', {}))
        # `runuser` gives `www-data` its groups, among them `www-data`, which opens the workspace that `agent` owns (ADR 0268); `incus exec
        # --user 1000 --group 1000` gives none, so its `cd` into the workspace failed and `failed_when: false` hid it.
        self.assertEqual(play['vars']['as_app'],
                         "{{ ['incus', 'exec', '--project', container.project, '--env', 'HOME=/var/www', container.name, '--', 'runuser', "
                         "'-u', 'www-data', '--'] }}")
        self.assertIn("as_app + ['sh', '-c', 'if [ -x \"$1\" ] && [ -f \"$2/artisan\" ]; then cd -- \"$2\" && \"$1\" artisan config:clear",
                      (ROOT / 'swamp/ansible/instance-connection-environment.yml').read_text())

if __name__ == '__main__':
    unittest.main()

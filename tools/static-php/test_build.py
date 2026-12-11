"""The static PHP build id names its inputs, a stale pin fails, the craft file gets every value it needs (mbregex with
mbstring), the check needs mb_split, and main's proof accepts only glibc and shows the CLI-only extensions in the CLI only.

Ported from hardimpactdev/orbit's tools/test_ci_static_php_build.py (66bd35c). Run: python3 -m unittest discover -s tools/static-php"""
import copy
import importlib.machinery
import importlib.util
import json
import re
from pathlib import Path
import tempfile
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
loader = importlib.machinery.SourceFileLoader('static_php_build', str(HERE / 'build.py'))
spec = importlib.util.spec_from_loader(loader.name, loader)
build = importlib.util.module_from_spec(spec)
loader.exec_module(build)

prove_loader = importlib.machinery.SourceFileLoader('static_php_prove', str(HERE / 'prove.py'))
prove = importlib.util.module_from_spec(importlib.util.spec_from_loader(prove_loader.name, prove_loader))
prove_loader.exec_module(prove)

check_loader = importlib.machinery.SourceFileLoader('static_php_check', str(HERE / 'check.py'))
check_mod = importlib.util.module_from_spec(importlib.util.spec_from_loader(check_loader.name, check_loader))
check_loader.exec_module(check_mod)

WORKFLOW = (ROOT / '.github/workflows/static-php.yml').read_text()
DEFINITION = json.loads((HERE / 'definition.json').read_text())


class StaticPhpBuildTest(unittest.TestCase):
    def changed(self, change):
        definition = copy.deepcopy(DEFINITION)
        change(definition)
        return build.definitions(definition)['8.5']

    def test_slow_compilation_stays_off_pull_requests_but_pin_validation_stays_automatic(self):
        definition, compilation = WORKFLOW.split('  build:', 1)
        self.assertIn('run: python3 tools/static-php/build.py verify-pins', definition)
        self.assertIn("if: github.event_name != 'pull_request' && needs.definition.outputs.missing != '[]'", compilation)

    def test_the_shipped_pin_names_its_definition(self):
        item = build.definitions(DEFINITION)['8.5']
        self.assertEqual(item['recorded'], {'build': item['build'], 'url': item['url']})
        self.assertEqual(item['tag'], f'static-php-{item["php_version"]}-{item["build"][:12]}')
        self.assertEqual(item['url'], f'https://github.com/hardimpactdev/orbit-omega/releases/download/{item["tag"]}/{item["tag"]}-linux-x86_64.tar.gz')
        self.assertNotIn('ffi', item['extensions'])
        self.assertIn('pdo_pgsql', item['extensions'])
        # PCOV is a CLI-only extension: the build makes it shared, so it is no static extension of either binary.
        self.assertEqual(item['cli_extensions'], ['pcov'])
        self.assertNotIn('pcov', item['extensions'])

    def test_every_input_changes_the_build_id(self):
        shipped = build.definitions(DEFINITION)['8.5']['build']
        changes = [
            lambda d: d['versions']['8.5'].update(php_version='8.5.14'),
            lambda d: d.update(frankenphp='1.13.6'),
            lambda d: d.update(static_php_cli='0' * 40),
            lambda d: d.update(without=['ffi', 'xsl']),
            lambda d: d.update(cli_extensions=['pcov', 'xsl']),
            lambda d: d['versions']['8.5']['extensions'].remove('zip'),
        ]
        ids = {self.changed(change)['build'] for change in changes}
        self.assertEqual(len(ids), len(changes))
        self.assertNotIn(shipped, ids)
        # The recorded pin is not an input: recording the build id and URL keeps the build.
        self.assertEqual(self.changed(lambda d: d['versions']['8.5'].update(build=None, url=None))['build'], shipped)

    def test_a_stale_pin_fails(self):
        stale = copy.deepcopy(DEFINITION)
        stale['frankenphp'] = '1.13.6'
        original = build.definitions
        build.definitions = lambda section=None: original(stale)
        try:
            with self.assertRaisesRegex(build.BuildError, r'(?s)versions\.8\.5\.build is .*versions\.8\.5\.url is'):
                build.verify_pins()
        finally:
            build.definitions = original

    def test_a_malformed_version_or_php_version_is_refused(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'definition.json'
            for version, change in (
                ('8.5"; id; "', lambda d: d['versions'].update({'8.5"; id; "': d['versions']['8.5']})),
                ('8.5', lambda d: d['versions']['8.5'].update(php_version='8.5.13 $(id)')),
                ('8.5', lambda d: d['versions']['8.5'].update(php_version='8.5')),
            ):
                bad = copy.deepcopy(DEFINITION)
                change(bad)
                path.write_text(json.dumps(bad))
                with self.subTest(version=version, change=change), self.assertRaises(check_mod.StaticPhpError):
                    check_mod.check_definition(version, Path(folder) / 'bin', path)

    def test_the_check_reads_another_commits_definition_as_data(self):
        other = copy.deepcopy(DEFINITION)
        other['versions']['8.5']['php_version'] = '8.5.99'
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'definition.json'
            path.write_text(json.dumps(other))
            with mock.patch.object(check_mod, 'check', return_value=[]) as run_check:
                check_mod.check_definition('8.5', Path(folder) / 'bin', path)
                self.assertEqual(run_check.call_args.args[2], '8.5.99')
                with self.assertRaisesRegex(check_mod.StaticPhpError, 'no version'):
                    check_mod.check_definition('9.9', Path(folder) / 'bin', path)

    def test_no_shell_step_interpolates_a_matrix_value(self):
        # A `${{ }}` inside `run:` is pasted into bash before it runs; matrix values reach shell steps only through env.
        runs, lines = [], WORKFLOW.splitlines()
        for index, line in enumerate(lines):
            key = re.match(r'( *)run: ?(.*)', line)
            if key:
                indent = len(key.group(1))
                block = [key.group(2)]
                for following in lines[index + 1:]:
                    if following.strip() and len(following) - len(following.lstrip()) <= indent:
                        break
                    block.append(following)
                runs.append('\n'.join(block))
        self.assertGreater(len(runs), 5)
        for run in runs:
            self.assertNotIn('${{ matrix.', run)

    def test_the_release_refuses_malformed_names_before_creating_it(self):
        publish = WORKFLOW[WORKFLOW.index('- name: Publish the release'):]
        self.assertIn('PHP_VERSION: ${{ matrix.build.php_version }}', publish)
        self.assertIn('--title "Static PHP ${PHP_VERSION} (${TAG})"', publish)
        for check in ('[[ "$PHP_VERSION" =~', '[[ "$TAG" =~', '[[ "$SOURCE" =~'):
            self.assertLess(publish.index(check), publish.index('gh release create'))
        definition = WORKFLOW[WORKFLOW.index('- name: List the builds without a release'):WORKFLOW.index('\n  build:\n')]
        self.assertLess(definition.index("jq -e '(.version"), definition.index('gh release view'))

    def test_extension_names_follow_static_php_cli(self):
        self.assertEqual(build.spc_names(['core', 'date', 'pdo_pgsql', 'standard', 'uri', 'zend opcache']), ['pdo_pgsql', 'opcache'])

    def test_mbstring_is_built_with_its_regex_functions(self):
        # static-php-cli passes --disable-mbregex unless `mbregex` is named; Laravel 11 and 12 call mb_split.
        self.assertEqual(build.spc_names(['mbstring', 'zip']), ['mbstring', 'mbregex', 'zip'])
        item = build.definitions(DEFINITION)['8.5']
        craft = dict(re.findall(r'^([a-z-]+): "([^"]*)"$', build.craft(item, Path('/tmp/frankenphp')), re.MULTILINE))
        self.assertIn('mbregex', craft['extensions'].split(','))
        # `php -m` lists mbregex as part of mbstring, so the check's extension list does not name it.
        self.assertNotIn('mbregex', item['extensions'])

    def test_the_check_needs_mb_split_in_both_binaries(self):
        check = build.CHECK
        missing = mock.Mock(returncode=0, stdout='no mb_split\n')
        present = mock.Mock(returncode=0, stdout='mb_split\n')
        with mock.patch.object(check['subprocess'], 'run', return_value=missing):
            self.assertEqual(check['regex_problems']('php', ['php', '-n']), ['php lacks mb_split: mbstring was built without mbregex.'])
        with mock.patch.object(check['subprocess'], 'run', return_value=present):
            self.assertEqual(check['regex_problems']('frankenphp', ['frankenphp', 'php-cli']), [])

    def test_the_craft_file_gets_every_value(self):
        item = build.definitions(DEFINITION)['8.5']
        craft = build.craft(item, Path('/tmp/frankenphp'))
        self.assertIn(f'php-version: "{item["php_version"]}"', craft)
        self.assertIn(f'php-src:https://www.php.net/distributions/php-{item["php_version"]}.tar.xz', craft)
        self.assertIn('frankenphp:/tmp/frankenphp', craft)
        self.assertIn('sapi: "cli,frankenphp"', craft)
        self.assertNotRegex(craft, r'@[A-Z_]+@')

    def test_the_craft_file_builds_the_cli_extensions_shared_and_never_static(self):
        item = build.definitions(DEFINITION)['8.5']
        # The top-level `key: "value"` lines of the craft file. The test needs only the standard library, so the check's Python runs it.
        craft = dict(re.findall(r'^([a-z-]+): "([^"]*)"$', build.craft(item, Path('/tmp/frankenphp')), re.MULTILINE))
        self.assertEqual(craft['shared-extensions'], 'pcov')
        self.assertNotIn('pcov', craft['extensions'].split(','))
        self.assertNotIn('ffi', craft['extensions'].split(','))

    def test_the_build_links_glibc_dynamically_for_the_baseline_cpu(self):
        env = build.build_env({'PATH': '/usr/bin', 'SPC_TARGET': 'x86_64-linux-musl', 'SPC_TOOLCHAIN': 'GccNativeToolchain'})
        # static-php-cli's Zig toolchain, with a glibc no newer than Ubuntu 26.04's and a named CPU, not the runner's.
        self.assertEqual(env, {'PATH': '/usr/bin', 'SPC_TARGET': 'x86_64-linux-gnu.2.17', 'SPC_TOOLCHAIN': ''})

    def test_the_release_checks_its_sums_beside_the_files(self):
        # SHA256SUMS names each file without a folder, so each check of it runs in the folder that holds the files.
        publish = WORKFLOW[WORKFLOW.index('- name: Publish the release'):]
        self.assertIn('working-directory: release', publish)
        self.assertNotIn('release/', publish)
        self.assertEqual(set(re.findall(r'sha256sum --check --strict \S+', WORKFLOW)), {'sha256sum --check --strict SHA256SUMS'})

    def test_a_manual_run_builds_and_publishes_one_resolved_commit_of_its_ref(self):
        # A pull request records its SHA-256 before it merges: main's workflow builds the given ref and publishes that commit.
        self.assertIn("ref: ${{ inputs.ref || github.sha }}", WORKFLOW)
        self.assertIn('echo "sha=$(git rev-parse HEAD)" >> "$GITHUB_OUTPUT"', WORKFLOW)
        self.assertEqual(WORKFLOW.count('ref: ${{ needs.definition.outputs.sha }}'), 2)
        publish = WORKFLOW[WORKFLOW.index('  publish:'):]
        self.assertIn("github.ref == 'refs/heads/main'", publish)
        self.assertIn('--target "$SOURCE"', publish)
        self.assertNotIn('GITHUB_SHA', publish)
        self.assertIn('Published builds are never replaced.', publish)
        self.assertIn('group: static-php-${{ github.ref }}-${{ inputs.ref }}', WORKFLOW)
        save = WORKFLOW[WORKFLOW.index('- name: Keep the proven build under its build id'):]
        self.assertIn("if: inputs.ref == ''", save.split('uses:', 1)[0])


def readelf(interpreter=None, needed=('libc.so.6',), glibc=('2.2.5', '2.17')):
    """What `readelf --wide --program-headers --dynamic --version-info` prints for one x86_64 file."""
    lines = ['Program Headers:']
    if interpreter:
        lines += ['  INTERP         0x000318 0x0000000000000318 0x0000000000000318 0x00001c 0x00001c R   0x1',
                  f'      [Requesting program interpreter: {interpreter}]']
    lines += ['  LOAD           0x000000 0x0000000000000000 0x0000000000000000 0x0a0e48 0x0a0e48 R   0x1000']
    if needed:
        lines += ['', f"Dynamic section at offset 0x2d7ab50 contains {len(needed) + 1} entries:", '  Tag        Type                         Name/Value']
        lines += [f' 0x0000000000000001 (NEEDED)             Shared library: [{library}]' for library in needed]
        lines += [' 0x000000000000001e (FLAGS)              BIND_NOW']
        lines += ['', "Version needs section '.gnu.version_r' contains 1 entry:", ' Addr: 0x0000000000000a48  Offset: 0x00000a48  Link: 7 (.dynstr)',
                  f'  000000: Version: 1  File: libc.so.6  Cnt: {len(glibc)}']
        lines += [f'  0x{16 * (index + 1):04x}:   Name: GLIBC_{version}  Flags: none  Version: {index + 2}' for index, version in enumerate(glibc)]
        lines += ['  0x0040:   Name: GLIBC_PRIVATE  Flags: none  Version: 9']
    else:
        lines += ['', 'There is no dynamic section in this file.']
    return '\n'.join(lines) + '\n'


class StaticPhpProofTest(unittest.TestCase):
    def test_a_binary_that_needs_only_glibc_passes(self):
        glibc = readelf('/lib64/ld-linux-x86-64.so.2', ['libc.so.6', 'libm.so.6', 'libpthread.so.0', 'libdl.so.2', 'librt.so.1',
                                                        'libresolv.so.2', 'libutil.so.1', 'ld-linux-x86-64.so.2'], ('2.2.5', '2.17', '2.43'))
        self.assertEqual(prove.linkage_problems('bin/php', glibc), [])
        # A CLI-only extension is a shared object: it needs libc but asks for no interpreter.
        self.assertEqual(prove.linkage_problems('modules/pcov.so', readelf(None, ['libc.so.6'])), [])

    def test_a_fully_static_binary_passes(self):
        self.assertEqual(prove.linkage_problems('bin/php', readelf(None, ())), [])

    def test_a_shared_library_other_than_glibc_fails(self):
        for library in ('libstdc++.so.6', 'libz.so.1'):
            with self.subTest(library=library):
                found = prove.linkage_problems('bin/php', readelf('/lib64/ld-linux-x86-64.so.2', ['libc.so.6', library]))
                self.assertEqual(found, [f'bin/php needs {library}; only glibc may stay shared.'])

    def test_another_program_interpreter_fails(self):
        found = prove.linkage_problems('bin/php', readelf('/lib/ld-musl-x86_64.so.1', ['libc.so.6']))
        self.assertEqual(found, ['bin/php asks for the program interpreter /lib/ld-musl-x86_64.so.1, not /lib64/ld-linux-x86-64.so.2.'])

    def test_a_glibc_newer_than_ubuntu_26_04_fails(self):
        found = prove.linkage_problems('bin/frankenphp', readelf('/lib64/ld-linux-x86-64.so.2', ['libc.so.6'], ('2.17', '2.44')))
        self.assertEqual(found, ["bin/frankenphp needs GLIBC_2.44, newer than Ubuntu 26.04's glibc 2.43."])
        # Versions compare as numbers, not text: 2.5 is older than 2.43.
        self.assertEqual(prove.linkage_problems('bin/php', readelf('/lib64/ld-linux-x86-64.so.2', ['libc.so.6'], ('2.5', '2.43'))), [])

    def test_the_cli_ini_loads_each_cli_extension_from_modules(self):
        self.assertEqual(prove.cli_ini(Path('/build/modules'), ['pcov']), 'extension=/build/modules/pcov.so\n')

    def test_the_cli_must_list_each_cli_extension(self):
        self.assertEqual(prove.cli_problems('[PHP Modules]\nCore\npcov\nzip\n', ['pcov']), [])
        self.assertEqual(prove.cli_problems('[PHP Modules]\nCore\nzip\n', ['pcov']), ['php -m with php-cli.ini lacks pcov.'])

    def test_the_served_probe_must_run_under_frankenphp_without_cli_extensions(self):
        self.assertEqual(prove.served_problems({'sapi': 'frankenphp', 'loaded': []}), [])
        self.assertEqual(prove.served_problems({'sapi': 'frankenphp', 'loaded': ['pcov']}),
                         ['frankenphp php-server loads pcov; only the PHP CLI may.'])
        self.assertEqual(prove.served_problems({'sapi': 'cli', 'loaded': []}), ['The served probe ran under the SAPI cli, not frankenphp.'])

    def test_the_served_probe_asks_for_each_cli_extension(self):
        self.assertIn("array_filter([\"pcov\"], 'extension_loaded')", prove.SERVED_PROBE % json.dumps(['pcov']))

    def test_the_proof_reads_the_cli_extensions_from_the_archive_and_gives_both_binaries_the_same_config(self):
        with tempfile.TemporaryDirectory() as scratch:
            folder, config = Path(scratch) / 'bin', Path(scratch) / 'php-config'
            folder.mkdir()
            (Path(scratch) / 'build.json').write_text(json.dumps({'cli_extensions': ['pcov']}))
            calls = []

            def run(argv, **kwargs):
                calls.append(argv)
                self.assertEqual(kwargs['env']['PHPRC'], str(config))
                return mock.Mock(stdout='Core\npcov\n')

            def serve(frankenphp, env, cli_extensions):
                calls.append('serve')
                self.assertEqual((env['PHPRC'], cli_extensions), (str(config), ['pcov']))
                return {'sapi': 'frankenphp', 'loaded': []}

            with mock.patch.object(prove, 'readelf', return_value=readelf('/lib64/ld-linux-x86-64.so.2')) as elf, \
                    mock.patch.object(prove.subprocess, 'run', run), mock.patch.object(prove, 'serve', serve):
                prove.prove(folder, config)
            self.assertEqual([call.args[0].name for call in elf.call_args_list], ['php', 'frankenphp', 'pcov.so'])
            self.assertEqual(calls, [[str(folder / 'php'), '-m'], 'serve'])
            self.assertEqual((config / 'php-cli.ini').read_text(), f'extension={Path(scratch) / "modules/pcov.so"}\n')

    def test_the_proof_refuses_before_any_binary_runs_when_a_file_needs_more_than_glibc(self):
        with tempfile.TemporaryDirectory() as scratch, \
                mock.patch.object(prove, 'readelf', return_value=readelf('/lib64/ld-linux-x86-64.so.2', ['libc.so.6', 'libz.so.1'])), \
                mock.patch.object(prove.subprocess, 'run') as run:
            (Path(scratch) / 'bin').mkdir()
            (Path(scratch) / 'build.json').write_text(json.dumps({'cli_extensions': ['pcov']}))
            with self.assertRaisesRegex(prove.ProofError, r'(?s)bin/php needs libz\.so\.1.*modules/pcov\.so needs libz\.so\.1'):
                prove.prove(Path(scratch) / 'bin', Path(scratch) / 'php-config')
            run.assert_not_called()

    def test_an_archive_without_cli_extensions_fails_with_a_clear_reason(self):
        with tempfile.TemporaryDirectory() as scratch:
            (Path(scratch) / 'bin').mkdir()
            (Path(scratch) / 'build.json').write_text(json.dumps({'extensions': ['zip']}))
            with self.assertRaisesRegex(prove.ProofError, 'build.json names no cli_extensions list'):
                prove.prove(Path(scratch) / 'bin', Path(scratch) / 'php-config')


class StaticPhpProofWorkflowTest(unittest.TestCase):
    def setUp(self):
        self.prove = WORKFLOW[WORKFLOW.index('\n  prove:\n'):WORKFLOW.index('\n  publish:\n')]

    def test_the_prove_job_runs_mains_proof_after_the_check_instead_of_refusing_every_interpreter(self):
        self.assertNotIn('INTERP', self.prove)
        # The proof is the run's own commit, so a manual run of a branch cannot change its own proof.
        checkout = self.prove[self.prove.index('- name: Check out the proof'):self.prove.index('- name: Download the build')]
        self.assertIn('ref: ${{ github.sha }}', checkout)
        self.assertIn('path: .proof', checkout)
        self.assertIn('python3 .proof/tools/static-php/prove.py build --bin "$STATIC" --config "$RUNNER_TEMP/php-config"', self.prove)
        self.assertNotIn('python3 tools/static-php/prove.py', self.prove)
        # No script of the ref runs before the proof: main's check.py checks the binaries against the ref's definition.
        self.assertIn('python3 .proof/tools/static-php/check.py --definition tools/static-php/definition.json', self.prove)
        self.assertNotIn('python3 tools/static-php/build.py', self.prove)
        self.assertNotIn('python3 tools/static-php/check.py', self.prove)
        # The check runs before php-cli.ini exists; the proof runs before any other step runs the binaries.
        self.assertLess(self.prove.index('tools/static-php/check.py'), self.prove.index('prove.py build'))
        self.assertLess(self.prove.index('prove.py build'), self.prove.index('"$STATIC/php" -v'))

    def test_fresh_laravel_11_and_12_apps_answer_200_from_frankenphp(self):
        self.assertIn('for laravel in 11 12; do', self.prove)
        self.assertIn('create-project --no-interaction --prefer-dist --no-install --no-scripts "laravel/laravel:^${laravel}.0"', self.prove)
        self.assertIn('config audit.block-insecure false', self.prove)
        self.assertIn('"$STATIC/frankenphp" php-server --root "$app/public"', self.prove)
        self.assertIn('[ "$status" = 200 ]', self.prove)
        self.assertIn('function_exists("mb_split")', self.prove)


if __name__ == '__main__':
    unittest.main()

"""The static PHP build id names its inputs, a stale pin fails, the craft file gets every value it needs (mbregex with
mbstring), the check needs mb_split, native linux-aarch64 builds alongside unchanged linux-x86_64, main's proof accepts
only the target ELF machine and glibc and shows the CLI-only extensions in the CLI only, and publication never replaces
an existing release asset.

Ported from hardimpactdev/orbit's tools/test_ci_static_php_build.py (66bd35c). Run: python3 -m unittest discover -s tools/static-php"""
import copy
import hashlib
import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tarfile
import tempfile
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
loader = importlib.machinery.SourceFileLoader('static_php_build', str(HERE / 'build.py'))
spec = importlib.util.spec_from_loader(loader.name, loader)
build = importlib.util.module_from_spec(spec)
loader.exec_module(build)

targets_loader = importlib.machinery.SourceFileLoader('static_php_targets', str(HERE / 'targets.py'))
targets = importlib.util.module_from_spec(importlib.util.spec_from_loader(targets_loader.name, targets_loader))
targets_loader.exec_module(targets)

prove_loader = importlib.machinery.SourceFileLoader('static_php_prove', str(HERE / 'prove.py'))
prove = importlib.util.module_from_spec(importlib.util.spec_from_loader(prove_loader.name, prove_loader))
prove_loader.exec_module(prove)

check_loader = importlib.machinery.SourceFileLoader('static_php_check', str(HERE / 'check.py'))
check_mod = importlib.util.module_from_spec(importlib.util.spec_from_loader(check_loader.name, check_loader))
check_loader.exec_module(check_mod)

WORKFLOW = (ROOT / '.github/workflows/static-php.yml').read_text()
DEFINITION = json.loads((HERE / 'definition.json').read_text())


def workflow_job(name):
    match = re.search(rf'^  {re.escape(name)}:\n([\s\S]*?)(?=^  [a-z0-9_-]+:\n|\Z)', WORKFLOW, re.MULTILINE)
    if not match:
        raise AssertionError(f'Workflow job {name!r} not found.')
    return match.group(0)


def step_run_script(job_text, step_name):
    marker = f'- name: {step_name}'
    start = job_text.index(marker)
    rest = job_text[start:]
    match = re.search(r'^( +)run:\s*\|\n([\s\S]*?)(?=^(?: {6}- name:| {6}- uses:| {2}[a-z0-9_-]+:)|\Z)', rest, re.MULTILINE)
    if not match:
        raise AssertionError(f'Step {step_name!r} has no multiline run block.')
    indent = len(match.group(1)) + 2
    lines = []
    for line in match.group(2).splitlines():
        if line.strip():
            lines.append(line[indent:] if len(line) >= indent and line[:indent] == ' ' * indent else line)
        else:
            lines.append('')
    return '\n'.join(lines) + '\n'


def evaluate_if(expression, context):
    token = re.compile(r'\b(?:needs\.[\w-]+\.(?:outputs\.[\w-]+|result)|github\.[\w.]+|vars\.\w+|inputs\.\w+)')
    text = re.sub(r'^\$\{\{|\}\}$', '', expression.strip()).strip()
    text = token.sub(lambda m: repr(context.get(m[0], '')), text)
    text = text.replace('always()', 'True').replace('&&', ' and ').replace('||', ' or ')
    text = re.sub(r'!(?!=)', ' not ', text)
    return bool(eval(text, {'__builtins__': {}}, {}))  # noqa: S307 - evaluates workflow `if:` expressions in tests


class StaticPhpBuildTest(unittest.TestCase):
    def changed(self, change):
        definition = copy.deepcopy(DEFINITION)
        change(definition)
        return build.definitions(definition)['8.5']

    def test_slow_compilation_stays_off_pull_requests_but_pin_validation_stays_automatic(self):
        definition = workflow_job('definition')
        self.assertIn('run: python3 tools/static-php/build.py verify-pins', definition)
        self.assertIn("if: github.event_name != 'pull_request' && needs.definition.outputs.missing != '[]'", workflow_job('build'))
        self.assertIn("if: github.event_name != 'pull_request' && needs.definition.outputs.missing_aarch64 != '[]'", workflow_job('build-aarch64'))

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
        self.assertGreater(len(runs), 10)
        for run in runs:
            self.assertNotIn('${{ matrix.', run)

    def test_the_release_refuses_malformed_names_before_creating_it(self):
        publish = workflow_job('publish')
        self.assertIn('PHP_VERSION: ${{ matrix.build.php_version }}', publish)
        self.assertIn('--title "Static PHP ${PHP_VERSION} (${TAG})"', publish)
        for check in ('[[ "$PHP_VERSION" =~', '[[ "$TAG" =~', '[[ "$SOURCE" =~',
                      '[[ "$X86_64_ASSET" ==', '[[ "$AARCH64_ASSET" =='):
            self.assertLess(publish.index(check), publish.index('gh release view'))
            self.assertLess(publish.index(check), publish.index('gh release create'))
        definition = workflow_job('definition')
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
        # Checksum files name each file without a folder, so every check of them runs in the folder that holds the files.
        checks = re.findall(r'sha256sum --check --strict (\S+)', WORKFLOW)
        self.assertTrue(checks)
        for target in checks:
            self.assertNotIn('/', target)
        non_comment = '\n'.join(line for line in WORKFLOW.splitlines() if not line.lstrip().startswith('#'))
        self.assertNotIn('--clobber', non_comment)

    def test_a_manual_run_builds_and_publishes_one_resolved_commit_of_its_ref(self):
        # A pull request records its SHA-256 before it merges: main's workflow builds the given ref and publishes that commit.
        self.assertIn("ref: ${{ inputs.ref || github.sha }}", WORKFLOW)
        self.assertIn('echo "sha=$(git rev-parse HEAD)" >> "$GITHUB_OUTPUT"', WORKFLOW)
        self.assertEqual(WORKFLOW.count('ref: ${{ needs.definition.outputs.sha }}'), 4)
        publish = workflow_job('publish')
        self.assertIn("github.ref == 'refs/heads/main'", publish)
        self.assertIn('--target "$SOURCE"', publish)
        self.assertNotIn('GITHUB_SHA', publish)
        self.assertIn('Published builds are never replaced.', publish)
        self.assertIn('group: static-php-${{ github.ref }}-${{ inputs.ref }}', WORKFLOW)
        for job_name in ('prove', 'prove-aarch64'):
            job = workflow_job(job_name)
            save = job[job.index('- name: Keep the proven build under its build id'):]
            self.assertIn("if: inputs.ref == ''", save.split('uses:', 1)[0])


class StaticPhpTargetsTest(unittest.TestCase):
    def test_linux_aarch64_reuses_the_unchanged_build_id_and_tag(self):
        x86 = build.definitions(DEFINITION)['8.5']
        arm = targets.definitions('linux-aarch64', DEFINITION)['8.5']
        self.assertEqual(arm['build'], x86['build'])
        self.assertEqual(arm['tag'], x86['tag'])
        self.assertEqual(arm['platform'], 'linux-aarch64')
        self.assertEqual(arm['target'], 'aarch64-linux-gnu.2.17')
        self.assertEqual(arm['asset'], f'{x86["tag"]}-linux-aarch64.tar.gz')
        self.assertEqual(arm['checksum_asset'], f'{x86["tag"]}-linux-aarch64.tar.gz.sha256')
        self.assertEqual(
            arm['url'],
            f'https://github.com/hardimpactdev/orbit/releases/download/{x86["tag"]}/{x86["tag"]}-linux-aarch64.tar.gz',
        )
        x86_via_targets = targets.definitions('linux-x86_64', DEFINITION)['8.5']
        self.assertEqual(x86_via_targets['asset'], x86['asset'])
        self.assertEqual(x86_via_targets['url'], x86['url'])

    def test_aarch64_build_env_uses_zig_glibc_baseline_target(self):
        env = targets.build_env({'PATH': '/usr/bin', 'SPC_TARGET': 'aarch64-linux-musl', 'SPC_TOOLCHAIN': 'GccNativeToolchain'}, 'linux-aarch64')
        self.assertEqual(env, {'PATH': '/usr/bin', 'SPC_TARGET': 'aarch64-linux-gnu.2.17', 'SPC_TOOLCHAIN': ''})
        x86_env = targets.build_env({'PATH': '/usr/bin', 'SPC_TARGET': 'x86_64-linux-musl', 'SPC_TOOLCHAIN': 'GccNativeToolchain'}, 'linux-x86_64')
        self.assertEqual(x86_env, {'PATH': '/usr/bin', 'SPC_TARGET': 'x86_64-linux-gnu.2.17', 'SPC_TOOLCHAIN': ''})
        with self.assertRaises(targets.BuildError):
            targets.build_env({}, 'linux-riscv64')

    def test_native_host_guard_refuses_cross_architecture_builds(self):
        with mock.patch.object(targets, 'host_machine', return_value='x86_64'):
            targets.require_native_host('linux-x86_64')
            with self.assertRaisesRegex(targets.BuildError, 'requires a native aarch64 Linux host'):
                targets.require_native_host('linux-aarch64')
        with mock.patch.object(targets, 'host_machine', return_value='aarch64'):
            targets.require_native_host('linux-aarch64')
            with self.assertRaisesRegex(targets.BuildError, 'requires a native x86_64 Linux host'):
                targets.require_native_host('linux-x86_64')

    def test_linux_x86_64_build_delegates_unchanged_to_build_py(self):
        with tempfile.TemporaryDirectory() as scratch, \
                mock.patch.object(targets, 'host_machine', return_value='x86_64'), \
                mock.patch.object(targets.BUILD, 'build') as base_build:
            out = Path(scratch)
            targets.build('8.5', 'linux-x86_64', out)
            base_build.assert_called_once_with('8.5', out)

    def test_linux_aarch64_build_packs_deterministic_archive_and_checksums(self):
        item = targets.definitions('linux-aarch64', DEFINITION)['8.5']
        with tempfile.TemporaryDirectory() as scratch:
            out = Path(scratch) / 'out'
            out.mkdir()
            calls = []

            def fake_fetch(repo, ref, dest):
                dest.mkdir(parents=True)
                calls.append(('fetch', repo, ref, dest.name))

            def fake_run(argv, **kwargs):
                calls.append(('run', [str(a) for a in argv], kwargs.get('env', {}).get('SPC_TARGET'), kwargs.get('env', {}).get('SPC_TOOLCHAIN')))
                if str(argv[0]) == 'php':
                    work = Path(kwargs['cwd'])
                    (work / 'buildroot/bin').mkdir(parents=True)
                    (work / 'buildroot/bin/php').write_bytes(b'arm64-php')
                    (work / 'buildroot/bin/frankenphp').write_bytes(b'arm64-frankenphp')
                    (work / 'buildroot/modules').mkdir(parents=True)
                    (work / 'buildroot/modules/pcov.so').write_bytes(b'arm64-pcov')
                    (work / 'source/php-src').mkdir(parents=True)
                    (work / 'source/php-src/php.ini-production').write_text('; production\n')
                    (work / 'downloads').mkdir(parents=True)
                    (work / 'downloads/.cache.json').write_text('{"php": "8.5.13"}\n')

            with mock.patch.object(targets, 'host_machine', return_value='aarch64'), \
                    mock.patch.object(targets.BUILD, 'fetch', fake_fetch), \
                    mock.patch.object(targets.BUILD, 'run', fake_run):
                targets.build('8.5', 'linux-aarch64', out)

            spc_call = [c for c in calls if c[0] == 'run' and c[1][0] == 'php'][0]
            self.assertEqual(spc_call[2], 'aarch64-linux-gnu.2.17')
            self.assertEqual(spc_call[3], '')

            archive = out / item['asset']
            self.assertTrue(archive.is_file())
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            expected_sum = f'{digest}  {item["asset"]}\n'
            self.assertEqual((out / 'SHA256SUMS').read_text(), expected_sum)
            self.assertEqual((out / item['checksum_asset']).read_text(), expected_sum)

            with tarfile.open(archive, 'r:gz') as tar:
                members = {m.name: m for m in tar.getmembers()}
                self.assertEqual(
                    sorted(members),
                    ['bin', 'bin/frankenphp', 'bin/php', 'build.json', 'modules', 'modules/pcov.so', 'php.ini-production', 'sources.json'],
                )
                for member in members.values():
                    self.assertEqual((member.uid, member.gid, member.uname, member.gname, member.mtime), (0, 0, '', '', 0))
                manifest = json.loads(tar.extractfile('build.json').read().decode())
                self.assertEqual(manifest['build'], item['build'])
                self.assertEqual(manifest['tag'], item['tag'])
                self.assertEqual(manifest['platform'], 'linux-aarch64')
                self.assertEqual(manifest['target'], 'aarch64-linux-gnu.2.17')
                self.assertEqual(manifest['cli_extensions'], ['pcov'])


def readelf(interpreter=None, needed=('libc.so.6',), glibc=('2.2.5', '2.17'), machine='Advanced Micro Devices X86-64'):
    """What `readelf --wide --file-header --program-headers --dynamic --version-info` prints for one ELF file."""
    lines = ['ELF Header:']
    if machine is not None:
        lines.append(f'  Machine:                           {machine}')
    lines += ['', 'Program Headers:']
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
        self.assertEqual(prove.linkage_problems('bin/php', glibc, 'linux-x86_64'), [])
        # A CLI-only extension is a shared object: it needs libc but asks for no interpreter.
        self.assertEqual(prove.linkage_problems('modules/pcov.so', readelf(None, ['libc.so.6']), 'linux-x86_64'), [])

    def test_an_aarch64_binary_that_needs_only_glibc_passes(self):
        glibc = readelf('/lib/ld-linux-aarch64.so.1', ['libc.so.6', 'libm.so.6', 'libpthread.so.0', 'libdl.so.2', 'librt.so.1',
                                                       'libresolv.so.2', 'libutil.so.1', 'ld-linux-aarch64.so.1'], ('2.17', '2.43'),
                        machine='AArch64')
        self.assertEqual(prove.linkage_problems('bin/php', glibc, 'linux-aarch64'), [])
        self.assertEqual(prove.linkage_problems('modules/pcov.so', readelf(None, ['libc.so.6'], ('2.17',), machine='AArch64'), 'linux-aarch64'), [])

    def test_a_fully_static_binary_passes(self):
        self.assertEqual(prove.linkage_problems('bin/php', readelf(None, ()), 'linux-x86_64'), [])
        self.assertEqual(prove.linkage_problems('bin/php', readelf(None, (), machine='AArch64'), 'linux-aarch64'), [])

    def test_cross_architecture_elf_machine_loader_and_ld_so_fail(self):
        x86_elf = readelf('/lib64/ld-linux-x86-64.so.2', ['libc.so.6', 'ld-linux-x86-64.so.2'], ('2.17',))
        arm_elf = readelf('/lib/ld-linux-aarch64.so.1', ['libc.so.6', 'ld-linux-aarch64.so.1'], ('2.17',), machine='AArch64')
        self.assertEqual(
            prove.linkage_problems('bin/php', x86_elf, 'linux-aarch64'),
            [
                'bin/php is for ELF machine Advanced Micro Devices X86-64, not AArch64.',
                'bin/php asks for the program interpreter /lib64/ld-linux-x86-64.so.2, not /lib/ld-linux-aarch64.so.1.',
                'bin/php needs ld-linux-x86-64.so.2; only glibc may stay shared.',
            ],
        )
        self.assertEqual(
            prove.linkage_problems('bin/php', arm_elf, 'linux-x86_64'),
            [
                'bin/php is for ELF machine AArch64, not Advanced Micro Devices X86-64.',
                'bin/php asks for the program interpreter /lib/ld-linux-aarch64.so.1, not /lib64/ld-linux-x86-64.so.2.',
                'bin/php needs ld-linux-aarch64.so.1; only glibc may stay shared.',
            ],
        )
        self.assertEqual(
            prove.linkage_problems('bin/php', readelf('/lib/ld-linux-aarch64.so.1', ['libc.so.6'], ('2.17',), machine=None), 'linux-aarch64'),
            ['bin/php reports no ELF machine header.'],
        )

    def test_a_shared_library_other_than_glibc_fails(self):
        for library in ('libstdc++.so.6', 'libz.so.1'):
            with self.subTest(library=library):
                found = prove.linkage_problems('bin/php', readelf('/lib64/ld-linux-x86-64.so.2', ['libc.so.6', library]), 'linux-x86_64')
                self.assertEqual(found, [f'bin/php needs {library}; only glibc may stay shared.'])
                arm_found = prove.linkage_problems('bin/php', readelf('/lib/ld-linux-aarch64.so.1', ['libc.so.6', library], ('2.17',), machine='AArch64'), 'linux-aarch64')
                self.assertEqual(arm_found, [f'bin/php needs {library}; only glibc may stay shared.'])

    def test_another_program_interpreter_fails(self):
        found = prove.linkage_problems('bin/php', readelf('/lib/ld-musl-x86_64.so.1', ['libc.so.6']), 'linux-x86_64')
        self.assertEqual(found, ['bin/php asks for the program interpreter /lib/ld-musl-x86_64.so.1, not /lib64/ld-linux-x86-64.so.2.'])
        arm_found = prove.linkage_problems('bin/php', readelf('/lib/ld-musl-aarch64.so.1', ['libc.so.6'], ('2.17',), machine='AArch64'), 'linux-aarch64')
        self.assertEqual(arm_found, ['bin/php asks for the program interpreter /lib/ld-musl-aarch64.so.1, not /lib/ld-linux-aarch64.so.1.'])

    def test_a_glibc_newer_than_ubuntu_26_04_fails(self):
        found = prove.linkage_problems('bin/frankenphp', readelf('/lib64/ld-linux-x86-64.so.2', ['libc.so.6'], ('2.17', '2.44')), 'linux-x86_64')
        self.assertEqual(found, ["bin/frankenphp needs GLIBC_2.44, newer than Ubuntu 26.04's glibc 2.43."])
        arm_found = prove.linkage_problems('bin/frankenphp', readelf('/lib/ld-linux-aarch64.so.1', ['libc.so.6'], ('2.17', '2.44'), machine='AArch64'), 'linux-aarch64')
        self.assertEqual(arm_found, ["bin/frankenphp needs GLIBC_2.44, newer than Ubuntu 26.04's glibc 2.43."])
        # Versions compare as numbers, not text: 2.5 is older than 2.43.
        self.assertEqual(prove.linkage_problems('bin/php', readelf('/lib64/ld-linux-x86-64.so.2', ['libc.so.6'], ('2.5', '2.43')), 'linux-x86_64'), [])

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
        for platform, loader, machine, manifest in (
            ('linux-x86_64', '/lib64/ld-linux-x86-64.so.2', 'Advanced Micro Devices X86-64', {'cli_extensions': ['pcov']}),
            ('linux-aarch64', '/lib/ld-linux-aarch64.so.1', 'AArch64', {'cli_extensions': ['pcov'], 'platform': 'linux-aarch64'}),
        ):
            with self.subTest(platform=platform), tempfile.TemporaryDirectory() as scratch:
                folder, config = Path(scratch).resolve() / 'bin', Path(scratch).resolve() / 'php-config'
                folder.mkdir()
                (Path(scratch) / 'build.json').write_text(json.dumps(manifest))
                calls = []

                def run(argv, **kwargs):
                    calls.append(argv)
                    self.assertEqual(kwargs['env']['PHPRC'], str(config))
                    return mock.Mock(stdout='Core\npcov\n')

                def serve(frankenphp, env, cli_extensions):
                    calls.append('serve')
                    self.assertEqual((env['PHPRC'], cli_extensions), (str(config), ['pcov']))
                    return {'sapi': 'frankenphp', 'loaded': []}

                with mock.patch.object(prove, 'readelf', return_value=readelf(loader, machine=machine)) as elf, \
                        mock.patch.object(prove.subprocess, 'run', run), mock.patch.object(prove, 'serve', serve):
                    prove.prove(folder, config, platform)
                self.assertEqual([call.args[0].name for call in elf.call_args_list], ['php', 'frankenphp', 'pcov.so'])
                self.assertEqual(calls, [[str(folder / 'php'), '-m'], 'serve'])
                self.assertEqual((config / 'php-cli.ini').read_text(), f'extension={folder.parent / "modules/pcov.so"}\n')

    def test_the_proof_refuses_mismatched_manifest_platform_before_running_binaries(self):
        with tempfile.TemporaryDirectory() as scratch, mock.patch.object(prove.subprocess, 'run') as run:
            (Path(scratch) / 'bin').mkdir()
            (Path(scratch) / 'build.json').write_text(json.dumps({'cli_extensions': ['pcov'], 'platform': 'linux-x86_64'}))
            with self.assertRaisesRegex(prove.ProofError, "build.json names platform 'linux-x86_64', expected 'linux-aarch64'"):
                prove.prove(Path(scratch) / 'bin', Path(scratch) / 'php-config', 'linux-aarch64')
            run.assert_not_called()

    def test_the_proof_refuses_before_any_binary_runs_when_a_file_needs_more_than_glibc(self):
        with tempfile.TemporaryDirectory() as scratch, \
                mock.patch.object(prove, 'readelf', return_value=readelf('/lib64/ld-linux-x86-64.so.2', ['libc.so.6', 'libz.so.1'])), \
                mock.patch.object(prove.subprocess, 'run') as run:
            (Path(scratch) / 'bin').mkdir()
            (Path(scratch) / 'build.json').write_text(json.dumps({'cli_extensions': ['pcov']}))
            with self.assertRaisesRegex(prove.ProofError, r'(?s)bin/php needs libz\.so\.1.*modules/pcov\.so needs libz\.so\.1'):
                prove.prove(Path(scratch) / 'bin', Path(scratch) / 'php-config', 'linux-x86_64')
            run.assert_not_called()

    def test_an_archive_without_cli_extensions_fails_with_a_clear_reason(self):
        with tempfile.TemporaryDirectory() as scratch:
            (Path(scratch) / 'bin').mkdir()
            (Path(scratch) / 'build.json').write_text(json.dumps({'extensions': ['zip']}))
            with self.assertRaisesRegex(prove.ProofError, 'build.json names no cli_extensions list'):
                prove.prove(Path(scratch) / 'bin', Path(scratch) / 'php-config', 'linux-x86_64')


class StaticPhpProofWorkflowTest(unittest.TestCase):
    def test_both_prove_jobs_run_mains_proof_after_the_check_on_their_native_runners(self):
        expected = {
            'prove': ('ubuntu-26.04', 'linux-x86_64'),
            'prove-aarch64': ('ubuntu-24.04-arm', 'linux-aarch64'),
        }
        for job_name, (runner, platform) in expected.items():
            with self.subTest(job=job_name):
                job = workflow_job(job_name)
                self.assertIn(f'runs-on: {runner}', job)
                self.assertNotIn('INTERP', job)
                # The proof is the run's own commit, so a manual run of a branch cannot change its own proof.
                checkout = job[job.index('- name: Check out the proof'):job.index('- name: Download the build')]
                self.assertIn('ref: ${{ github.sha }}', checkout)
                self.assertIn('path: .proof', checkout)
                prove_cmd = f'python3 .proof/tools/static-php/prove.py build --bin "$STATIC" --config "$RUNNER_TEMP/php-config" --platform {platform}'
                self.assertIn(prove_cmd, job)
                self.assertNotIn('python3 tools/static-php/prove.py', job)
                # No script of the ref runs before the proof: main's check.py checks the binaries against the ref's definition.
                self.assertIn('python3 .proof/tools/static-php/check.py --definition tools/static-php/definition.json', job)
                self.assertNotIn('python3 tools/static-php/build.py', job)
                self.assertNotIn('python3 tools/static-php/targets.py', job)
                self.assertNotIn('python3 tools/static-php/check.py', job)
                # The check runs before php-cli.ini exists; the proof runs before any other step runs the binaries.
                self.assertLess(job.index('tools/static-php/check.py'), job.index(prove_cmd))
                self.assertLess(job.index(prove_cmd), job.index('"$STATIC/php" -v'))

    def test_aarch64_build_uses_native_arm_runner_and_separate_cache_key(self):
        arm_build = workflow_job('build-aarch64')
        self.assertIn('runs-on: ubuntu-24.04-arm', arm_build)
        self.assertIn('key: static-php-${{ matrix.build.build }}-linux-aarch64', arm_build)
        self.assertIn('python3 tools/static-php/targets.py build --version "$VERSION" --platform linux-aarch64 --output "$RUNNER_TEMP/static-php"', arm_build)
        x86_build = workflow_job('build')
        self.assertIn('runs-on: ubuntu-26.04', x86_build)
        self.assertIn('key: static-php-${{ matrix.build.build }}\n', x86_build)
        self.assertIn('python3 tools/static-php/build.py build --version "$VERSION" --output "$RUNNER_TEMP/static-php"', x86_build)

    def test_fresh_laravel_11_and_12_apps_answer_200_from_frankenphp_on_both_architectures(self):
        for job_name in ('prove', 'prove-aarch64'):
            with self.subTest(job=job_name):
                job = workflow_job(job_name)
                self.assertIn('for laravel in 11 12; do', job)
                self.assertIn('create-project --no-interaction --prefer-dist --no-install --no-scripts "laravel/laravel:^${laravel}.0"', job)
                self.assertIn('config audit.block-insecure false', job)
                self.assertIn('"$STATIC/frankenphp" php-server --root "$app/public"', job)
                self.assertIn('[ "$status" = 200 ]', job)
                self.assertIn('function_exists("mb_split")', job)

    def test_verified_gate_requires_every_missing_architecture_to_pass_its_proof(self):
        verified = workflow_job('verified')
        match = re.search(r'^    if: >-\n((?:      .+\n)+)', verified, re.MULTILINE)
        self.assertIsNotNone(match)
        expr = ' '.join(line.strip() for line in match.group(1).splitlines())

        one = '[{"tag":"static-php-8.5.13-92bbfbb4cb2b"}]'
        cases = [
            ('new release, both pass', {
                'needs.definition.result': 'success',
                'needs.definition.outputs.publish': one,
                'needs.definition.outputs.missing': one,
                'needs.definition.outputs.missing_aarch64': one,
                'needs.build.result': 'success',
                'needs.prove.result': 'success',
                'needs.build-aarch64.result': 'success',
                'needs.prove-aarch64.result': 'success',
            }, True),
            ('new release, aarch64 proof fails', {
                'needs.definition.result': 'success',
                'needs.definition.outputs.publish': one,
                'needs.definition.outputs.missing': one,
                'needs.definition.outputs.missing_aarch64': one,
                'needs.build.result': 'success',
                'needs.prove.result': 'success',
                'needs.build-aarch64.result': 'success',
                'needs.prove-aarch64.result': 'failure',
            }, False),
            ('existing x86-only release, aarch64 passes while x86 is skipped', {
                'needs.definition.result': 'success',
                'needs.definition.outputs.publish': one,
                'needs.definition.outputs.missing': '[]',
                'needs.definition.outputs.missing_aarch64': one,
                'needs.build.result': 'skipped',
                'needs.prove.result': 'skipped',
                'needs.build-aarch64.result': 'success',
                'needs.prove-aarch64.result': 'success',
            }, True),
            ('existing x86-only release, aarch64 fails', {
                'needs.definition.result': 'success',
                'needs.definition.outputs.publish': one,
                'needs.definition.outputs.missing': '[]',
                'needs.definition.outputs.missing_aarch64': one,
                'needs.build.result': 'skipped',
                'needs.prove.result': 'skipped',
                'needs.build-aarch64.result': 'success',
                'needs.prove-aarch64.result': 'failure',
            }, False),
            ('both already published', {
                'needs.definition.result': 'success',
                'needs.definition.outputs.publish': '[]',
                'needs.definition.outputs.missing': '[]',
                'needs.definition.outputs.missing_aarch64': '[]',
                'needs.build.result': 'skipped',
                'needs.prove.result': 'skipped',
                'needs.build-aarch64.result': 'skipped',
                'needs.prove-aarch64.result': 'skipped',
            }, False),
            ('definition failed', {
                'needs.definition.result': 'failure',
                'needs.definition.outputs.publish': one,
                'needs.definition.outputs.missing': '[]',
                'needs.definition.outputs.missing_aarch64': one,
                'needs.build-aarch64.result': 'success',
                'needs.prove-aarch64.result': 'success',
            }, False),
        ]
        for label, context, want in cases:
            with self.subTest(label=label):
                self.assertEqual(evaluate_if(expr, context), want)


class StaticPhpPublishStepExecutionTest(unittest.TestCase):
    """Execute the real `Publish the release` bash step from static-php.yml against a stub `gh`."""

    SCRIPT = step_run_script(workflow_job('publish'), 'Publish the release')
    TAG = 'static-php-8.5.13-92bbfbb4cb2b'
    X86_ASSET = f'{TAG}-linux-x86_64.tar.gz'
    ARM_ASSET = f'{TAG}-linux-aarch64.tar.gz'
    SOURCE = 'a' * 40

    def _write_jq_shim(self, bin_dir):
        if shutil.which('jq'):
            return
        shim = bin_dir / 'jq'
        shim.write_text(
            '#!/usr/bin/env python3\n'
            'import json, sys\n'
            'args = sys.argv[1:]\n'
            'name = None\n'
            'if "--arg" in args:\n'
            '    i = args.index("--arg")\n'
            '    name = args[i + 2]\n'
            'expr = args[-1]\n'
            'data = json.loads(sys.stdin.read())\n'
            'if expr == ".assets | type == \\"array\\"":\n'
            '    sys.exit(0 if isinstance(data.get("assets"), list) else 1)\n'
            'if expr == ".assets | any(.name == $name)":\n'
            '    sys.exit(0 if any(a.get("name") == name for a in data.get("assets", [])) else 1)\n'
            'raise SystemExit(f"unsupported jq expr: {expr}")\n'
        )
        shim.chmod(0o755)

    def _run_publish(self, *, need_x86, need_arm, gh_view_exit, gh_view_output, tamper_arm=False):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            bin_dir = root / 'bin'
            bin_dir.mkdir()
            self._write_jq_shim(bin_dir)
            gh_log = root / 'gh.log'
            gh = bin_dir / 'gh'
            gh.write_text(
                '#!/usr/bin/env bash\n'
                'set -euo pipefail\n'
                'printf "%s\\n" "$*" >> "$GH_LOG"\n'
                'if [ "${1:-}" = "release" ] && [ "${2:-}" = "view" ]; then\n'
                '  printf "%s\\n" "$GH_VIEW_OUTPUT"\n'
                '  exit "$GH_VIEW_EXIT"\n'
                'fi\n'
                'exit 0\n'
            )
            gh.chmod(0o755)

            if need_x86:
                d = root / 'staged/x86_64'
                d.mkdir(parents=True)
                data = b'x86-archive-bytes'
                (d / self.X86_ASSET).write_bytes(data)
                digest = hashlib.sha256(data).hexdigest()
                (d / 'SHA256SUMS').write_text(f'{digest}  {self.X86_ASSET}\n')

            if need_arm:
                d = root / 'staged/aarch64'
                d.mkdir(parents=True)
                data = b'arm64-archive-bytes'
                (d / self.ARM_ASSET).write_bytes(data)
                digest = hashlib.sha256(b'other' if tamper_arm else data).hexdigest()
                line = f'{digest}  {self.ARM_ASSET}\n'
                (d / 'SHA256SUMS').write_text(line)
                (d / f'{self.ARM_ASSET}.sha256').write_text(line)

            env = {
                'PATH': f'{bin_dir}:{os.environ["PATH"]}',
                'GITHUB_REPOSITORY': 'hardimpactdev/orbit',
                'GH_TOKEN': 'test-token',
                'GH_LOG': str(gh_log),
                'GH_VIEW_EXIT': str(gh_view_exit),
                'GH_VIEW_OUTPUT': gh_view_output,
                'TAG': self.TAG,
                'PHP_VERSION': '8.5.13',
                'SOURCE': self.SOURCE,
                'NEED_X86_64': 'true' if need_x86 else 'false',
                'NEED_AARCH64': 'true' if need_arm else 'false',
                'X86_64_ASSET': self.X86_ASSET,
                'AARCH64_ASSET': self.ARM_ASSET,
            }
            done = subprocess.run(['bash', '-c', self.SCRIPT], cwd=root, env=env, capture_output=True, text=True, check=False)
            calls = gh_log.read_text().splitlines() if gh_log.exists() else []
            release_files = sorted(p.name for p in (root / 'release').iterdir()) if (root / 'release').exists() else []
            sums = (root / 'release/SHA256SUMS').read_text() if (root / 'release/SHA256SUMS').exists() else None
            return done, calls, release_files, sums

    def test_new_release_creates_with_both_architectures_and_combined_sha256sums(self):
        done, calls, files, sums = self._run_publish(need_x86=True, need_arm=True, gh_view_exit=1, gh_view_output='release not found')
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(
            files,
            ['SHA256SUMS', self.ARM_ASSET, f'{self.ARM_ASSET}.sha256', self.X86_ASSET, f'{self.X86_ASSET}.sha256'],
        )
        self.assertIn(self.X86_ASSET, sums)
        self.assertIn(self.ARM_ASSET, sums)
        self.assertEqual(len(calls), 2)
        self.assertTrue(calls[1].startswith(f'release create {self.TAG} '))
        self.assertNotIn('--clobber', calls[1])

    def test_existing_x86_only_release_uploads_only_aarch64_without_clobber_or_sha256sums(self):
        existing = json.dumps({'assets': [{'name': 'SHA256SUMS'}, {'name': self.X86_ASSET}]})
        done, calls, files, sums = self._run_publish(need_x86=False, need_arm=True, gh_view_exit=0, gh_view_output=existing)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(files, [self.ARM_ASSET, f'{self.ARM_ASSET}.sha256'])
        self.assertIsNone(sums)
        self.assertEqual(len(calls), 2)
        self.assertEqual(
            calls[1],
            f'release upload {self.TAG} --repo hardimpactdev/orbit ./{self.ARM_ASSET} ./{self.ARM_ASSET}.sha256',
        )
        self.assertNotIn('--clobber', calls[1])

    def test_existing_release_refuses_to_replace_an_already_published_asset(self):
        existing = json.dumps({'assets': [{'name': 'SHA256SUMS'}, {'name': self.X86_ASSET}, {'name': self.ARM_ASSET}]})
        done, calls, _, _ = self._run_publish(need_x86=False, need_arm=True, gh_view_exit=0, gh_view_output=existing)
        self.assertNotEqual(done.returncode, 0)
        self.assertIn('Published builds are never replaced.', done.stdout + done.stderr)
        self.assertEqual(len(calls), 1)  # only `gh release view`, never upload or create

    def test_api_error_fails_closed_without_creating_or_uploading(self):
        done, calls, _, _ = self._run_publish(need_x86=False, need_arm=True, gh_view_exit=1, gh_view_output='HTTP 502: Bad Gateway')
        self.assertNotEqual(done.returncode, 0)
        self.assertIn('Cannot read release', done.stdout + done.stderr)
        self.assertEqual(len(calls), 1)

    def test_tampered_checksum_fails_before_touching_github(self):
        done, calls, _, _ = self._run_publish(need_x86=False, need_arm=True, gh_view_exit=1, gh_view_output='release not found', tamper_arm=True)
        self.assertNotEqual(done.returncode, 0)
        self.assertEqual(calls, [])


if __name__ == '__main__':
    unittest.main()

"""Offline unit tests for the isolated managed CLI check."""
import io
import json
import os
import sys
import tarfile
import tempfile
import unittest
import urllib.request
from dataclasses import replace
from pathlib import Path

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check as mc  # noqa: E402

REPO_ROOT = Path(__file__).resolve().parents[3]


def _make_tgz(path: Path, entries: list[tuple[str, bytes | str, int]]) -> None:
    """Create a .tar.gz with regular files (bytes) or symlinks (str target)."""
    with tarfile.open(path, 'w:gz') as tf:
        for name, payload, mode in entries:
            info = tarfile.TarInfo(name)
            info.mode = mode
            if isinstance(payload, str):
                info.type = tarfile.SYMTYPE
                info.linkname = payload
                tf.addfile(info)
            else:
                info.size = len(payload)
                tf.addfile(info, io.BytesIO(payload))


CORE = REPO_ROOT / 'crates/core-yaml/core.yaml'
HEADERS = {
    'linux-x64': bytes.fromhex('7f454c4602010100000000000000000003003e0001000000').ljust(64, b'\0'),
    'linux-arm64': bytes.fromhex('7f454c460201010000000000000000000300b70001000000').ljust(64, b'\0'),
    'darwin-arm64': bytes.fromhex('cffaedfe0c0000010000000002000000').ljust(32, b'\0'),
}


def _fixtures(root, platform):
    """Build small independent vendor layouts, using only the versions from the recipe."""
    pins = mc.load_pins(CORE, platform)
    archives = {name: root / name for name in pins}
    binary = HEADERS[platform]
    system, cpu = platform.split('-')
    npm = {'name': f'@anthropic-ai/claude-code-{platform}', 'version': pins['claude-code'].version,
           'os': [system], 'cpu': [cpu]}
    _make_tgz(archives['claude-code'], [('package/claude', binary, 0o755),
                                        ('package/package.json', json.dumps(npm).encode(), 0o644)])
    _make_tgz(archives['agy'], [('antigravity', binary, 0o755)])
    archives['grok'].write_bytes(binary)
    target = {'linux-x64': 'x86_64-unknown-linux-musl', 'linux-arm64': 'aarch64-unknown-linux-musl',
              'darwin-arm64': 'aarch64-apple-darwin'}[platform]
    version = pins['codex'].version
    package = {'version': version, 'target': target, 'entrypoint': 'bin/codex',
               'execServer': 'bin/codex-exec-server', 'pathDir': 'codex-path', 'resourcesDir': 'codex-resources'}
    entries = [('codex-package.json', json.dumps(package).encode(), 0o644),
               ('codex-resources/voice/manifest.json',
                json.dumps({'appTarget': target, 'appVersion': version}).encode(), 0o644)]
    for rel in ('bin/codex', 'bin/codex-code-mode-host', 'bin/codex-exec-server', 'codex-path/rg',
                'codex-resources/voice/bin/codex-voice-host'):
        entries.append((rel, binary, 0o755))
    if system == 'linux':
        entries.append(('codex-resources/bwrap', binary, 0o755))
    _make_tgz(archives['codex'], entries)
    return {name: replace(pin, sha256=mc.sha256_file(archives[name])) for name, pin in pins.items()}, archives


class ManagedCliCheckTests(unittest.TestCase):
    def test_loads_pins_from_core_yaml_without_hardcoding(self):
        linux = mc.load_pins(CORE)
        arm = mc.load_pins(CORE, mc.LINUX_ARM64)
        mac = mc.load_pins(CORE, mc.DARWIN)
        self.assertEqual(set(linux), {'claude-code', 'codex', 'agy', 'grok'})
        for name, pin in linux.items():
            self.assertEqual(pin.version, mac[name].version)
            self.assertNotEqual(pin.sha256, mac[name].sha256)
            self.assertEqual(pin.version, arm[name].version)
            self.assertEqual(len({pin.sha256, arm[name].sha256, mac[name].sha256}), 3)
            for artifact in (pin, arm[name], mac[name]):
                self.assertRegex(artifact.version, mc.VERSION_RE)
                self.assertRegex(artifact.sha256, mc.SHA256_RE)
                self.assertIn(pin.version, artifact.url)

    def test_rejects_incomplete_or_mismatched_pairs_without_logging_input(self):
        with tempfile.TemporaryDirectory() as tmp:
            core = Path(tmp) / 'core.yaml'
            recipe = yaml.safe_load(CORE.read_text())
            artifacts = recipe['packages']['agy']['artifacts']
            mac = artifacts.pop('AGY_DARWIN_ARM64')
            core.write_text(yaml.safe_dump(recipe))
            with self.assertRaisesRegex(mc.CheckError, 'agy: expected Linux x64, Linux arm64 and Darwin arm64 artifacts'):
                mc.load_pins(core)
            artifacts['AGY_DARWIN_ARM64'] = mac
            mac['url'] = artifacts['AGY']['url'] + '?key=synthetic-secret'
            core.write_text(yaml.safe_dump(recipe))
            with self.assertRaisesRegex(mc.CheckError, 'unexpected darwin-arm64 URL') as failure:
                mc.load_pins(core)
            self.assertNotIn('synthetic-secret', str(failure.exception))

    def test_cases_take_every_version_from_the_pins(self):
        pins = mc.load_pins(CORE)
        pins['claude-code'] = replace(pins['claude-code'], version='9.8.7')
        pins['codex'] = replace(pins['codex'], version='6.5.4')
        cases = mc.build_cases(pins)
        claude, codex = '/opt/orbit-runtime/claude/9.8.7/claude', '/opt/orbit-runtime/codex/6.5.4/bin/codex'
        catalog, copy, nested = cases.codex_catalog, cases.claude_copy, cases.nested_guests

        self.assertEqual(set(catalog.routes), {'GET /v1/models?client_version=6.5.4', 'GET /v1/models', '*'})
        self.assertEqual(catalog.act.contains, (
            f'codex-resolved={codex}', 'code-mode-host=present', 'codex-version=codex-cli 6.5.4',
            '"slug":"proof-codex-model"'))
        self.assertEqual(catalog.config.contains, (
            'root 644', 'model_provider = "orbit"', '[model_providers.orbit.auth]', ':8319/v1'))
        self.assertEqual(catalog.requests.contains, ('/v1/models?client_version=6.5.4',))
        self.assertEqual(copy.act.contains, (
            f'conn-resolved={claude}', 'conn-version=9.8.7 (Claude Code)',
            f'bin-resolved={claude}', 'bin-version=9.8.7 (Claude Code)',
            f'current-resolved={claude}', 'current-version=9.8.7 (Claude Code)', 'local-claude=absent'))
        self.assertEqual(copy.release.contains, (f'root 755 {claude}', '9.8.7', '../claude/current/claude'))
        self.assertEqual(nested.guest.contains, (
            f'claude-resolved={claude}', f'codex-resolved={codex}', 'code-mode-host=present',
            'codex-version=codex-cli 6.5.4'))
        self.assertIn(f'[ "$codex" = {codex} ] || echo codex-wrong-path', nested.guest.script)
        for check in (catalog.act, catalog.config, catalog.requests, copy.act, copy.release, nested.guest):
            self.assertNotRegex(check.script, '@[A-Z_]+@')

    def test_codex_config_check_rejects_an_env_key_or_a_token_in_the_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            config = Path(tmp) / 'config.toml'
            mc.write_codex_config(config, mc.FORWARDER_PORT)
            check = mc.build_cases(mc.load_pins(CORE), config_path=config).codex_catalog.config
            check = replace(check, contains=mc.adapt_unprivileged_contains(check.contains)[0])
            self.assertEqual(mc.run_shell_check(check)[0], [])
            good = config.read_text()
            for line, needle in (('env_key = "ROUTER_TOKEN"', 'env_key'), (f'token = "{mc.SYNTHETIC_TOKEN}"', mc.REDACTED)):
                config.write_text(good + line + '\n')
                failures, stdout = mc.run_shell_check(check)
                self.assertEqual(failures, [f'codex-config: stdout unexpectedly contains {needle!r}'])
                self.assertNotIn(mc.SYNTHETIC_TOKEN, stdout)

    def test_tarball_member_safety(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            good = root / 'good.tgz'
            _make_tgz(good, [('package/claude', b'bin', 0o755)])
            self.assertEqual(mc.validate_tarball_members(good, allow_in_root_symlinks=False), ['package/claude'])

            in_root_sym = root / 'in-root.tar.gz'
            _make_tgz(in_root_sym, [('bin/codex', b'bin', 0o755), ('bin/alias', 'codex', 0o777)])
            self.assertIn('bin/alias', mc.validate_tarball_members(in_root_sym, allow_in_root_symlinks=True))
            with self.assertRaises(mc.ProofFailure):
                mc.validate_tarball_members(in_root_sym, allow_in_root_symlinks=False)

            escape_sym = root / 'escape.tar.gz'
            _make_tgz(escape_sym, [('bin/escape', '../../etc/passwd', 0o777)])
            with self.assertRaises(mc.ProofFailure):
                mc.validate_tarball_members(escape_sym, allow_in_root_symlinks=True)

            traversal = root / 'traversal.tar.gz'
            _make_tgz(traversal, [('../outside', b'bad', 0o644)])
            with self.assertRaises(mc.ProofFailure):
                mc.validate_tarball_members(traversal, allow_in_root_symlinks=True)

            corrupt = root / 'corrupt.tar.gz'
            corrupt.write_bytes(b'not-a-valid-gzip')
            with self.assertRaisesRegex(mc.ProofFailure, 'cannot be safely unpacked'):
                mc.validate_tarball_members(corrupt, allow_in_root_symlinks=True)

    def test_vendor_layouts_reject_wrong_platform_stale_manifest_and_missing_helper(self):
        for platform, wrong in ((mc.LINUX, mc.DARWIN), (mc.DARWIN, mc.LINUX), (mc.LINUX_ARM64, mc.LINUX)):
            with self.subTest(platform=platform), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                rt = root / 'orbit-runtime'
                pins, archives = _fixtures(root, platform)
                mc.install_managed_clis(rt, pins, archives)
                self.assertEqual(mc.validate_layout(rt, pins), [])
                for cli in ('claude', 'codex', 'agy', 'grok'):
                    name = 'claude-code' if cli == 'claude' else cli
                    entry = 'bin/codex' if cli == 'codex' else cli
                    binary = rt / cli / pins[name].version / entry
                    self.assertEqual((rt / 'current/bin' / cli).resolve(strict=True), binary)
                    self.assertEqual(binary.read_bytes(), HEADERS[platform])
                    binary.write_bytes(HEADERS[wrong])
                    self.assertEqual(mc.validate_layout(rt, pins),
                                     [f'{cli}:{entry}: expected {platform} executable'])
                    binary.write_bytes(HEADERS[platform])

                codex = rt / 'codex' / pins['codex'].version
                manifest = codex / 'codex-package.json'
                original = manifest.read_bytes()
                for key, value in (('version', '0.0.0-stale'), ('target', mc.CODEX_TARGET[wrong]),
                                   ('entrypoint', 'bin/other')):
                    manifest.write_text(json.dumps({**json.loads(original), key: value}))
                    self.assertEqual(mc.validate_layout(rt, pins), [f'codex-manifest: wrong {key}'])
                    manifest.write_bytes(original)

                helper = codex / 'bin/codex-code-mode-host'
                helper.unlink()
                self.assertEqual(mc.validate_layout(rt, pins),
                                 [f'codex:bin/codex-code-mode-host: missing {helper}'])
                helper.mkdir(mode=0o755)
                self.assertIn('found directory', mc.validate_layout(rt, pins)[0])
                helper.rmdir()
                helper.write_bytes(HEADERS[platform])
                helper.chmod(0o644)
                self.assertIn('expected executable', mc.validate_layout(rt, pins)[0])
                helper.chmod(0o755)
                self.assertEqual(mc.validate_layout(rt, pins), [])
                mc._atomic_symlink(rt / 'agy/current', '0.0.0-wrong')
                self.assertTrue(any('agy/current' in err for err in mc.validate_runtime_symlinks(rt, pins)))

    def test_digest_failure_precedes_any_extraction_and_missing_agy_entry_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rt = root / 'runtime'
            pins, archives = _fixtures(root, mc.LINUX)
            archives['grok'].write_bytes(HEADERS[mc.DARWIN])
            with self.assertRaisesRegex(mc.CheckError, 'grok: sha256 mismatch'):
                mc.install_managed_clis(rt, pins, archives)
            self.assertFalse(rt.exists())
            archives['grok'].write_bytes(HEADERS[mc.LINUX])
            _make_tgz(archives['agy'], [('agy', HEADERS[mc.LINUX], 0o755)])
            pins['agy'] = replace(pins['agy'], sha256=mc.sha256_file(archives['agy']))
            with self.assertRaisesRegex(mc.ProofFailure, 'agy: missing .*antigravity'):
                mc.install_managed_clis(rt, pins, archives)

    def test_acp_version_probes_reject_stale_versions_without_logging_output(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pins, archives = _fixtures(root, mc.LINUX)
            rt = root / 'runtime'
            mc.install_managed_clis(rt, pins, archives)
            for name in ('agy', 'grok'):
                output = pins[name].version if name == 'agy' else f'grok {pins[name].version} (build)'
                (rt / 'bin' / name).write_text(f"#!/bin/sh\necho '{output}'\n")
            mc.check_acp_versions(rt, pins)
            for name in ('agy', 'grok'):
                path = rt / 'bin' / name
                original = path.read_text()
                stale = original.replace(pins[name].version, pins[name].version + '0')
                path.write_text(stale + 'echo synthetic-secret >&2\n')
                with self.assertRaisesRegex(mc.ProofFailure, f'{name}: expected version') as failure:
                    mc.check_acp_versions(rt, pins)
                self.assertNotIn('synthetic-secret', str(failure.exception))
                path.write_text(original)

    def test_adapt_unprivileged_contains_preserves_mode_and_versioned_path(self):
        adapted, skipped = mc.adapt_unprivileged_contains((
            'root 755 /opt/orbit-runtime/claude/9.9.1/claude',
            '9.9.1',
            '../claude/current/claude',
        ))
        self.assertEqual(adapted, ('755 /opt/orbit-runtime/claude/9.9.1/claude', '9.9.1', '../claude/current/claude'))
        self.assertEqual(skipped, ['root 755 /opt/orbit-runtime/claude/9.9.1/claude'])

    def test_loopback_stub_serves_the_pinned_route_and_the_request_check_catches_a_wrong_one(self):
        routes = mc.catalog_routes('1.2.3')
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with mc.LoopbackStubServer(routes, port=0) as stub:
            with opener.open(f'http://127.0.0.1:{stub.port}/v1/models?client_version=1.2.3', timeout=5) as resp:
                body = resp.read().decode('utf-8')
            self.assertIn('proof-codex-model', body)
            with opener.open(f'http://127.0.0.1:{stub.port}/v1/models?client_version=9.9.9', timeout=5) as resp:
                self.assertEqual(json.load(resp), {})

            with opener.open(f'http://127.0.0.1:{stub.port}/__stub/requests', timeout=5) as resp:
                reqs = resp.read().decode('utf-8')

            check = mc.ShellCheck('router-requests', 'cat', contains=('/v1/models?client_version=1.2.3',))
            self.assertEqual(mc.run_shell_check(check, stdin_text=reqs)[0], [])
            wrong = replace(check, contains=('/v1/models?client_version=8.8.8',))
            self.assertEqual(mc.run_shell_check(wrong, stdin_text=reqs)[0],
                             ["router-requests: stdout missing '/v1/models?client_version=8.8.8'"])
            with opener.open(f'http://127.0.0.1:{stub.port}/?key={mc.SYNTHETIC_TOKEN}', timeout=5):
                pass
            self.assertEqual(stub.recorded[-1]['path'], '/?key=[REDACTED]')

    def test_shell_check_timeout_classifies_hang_and_redacts_token(self):
        fails, stdout = mc.run_shell_check(
            mc.ShellCheck('hang', 'printf "%s\n" "$ROUTER_TOKEN"; (sleep 30) & wait', contains=('never-printed',), timeout=1),
            env={'ROUTER_TOKEN': mc.SYNTHETIC_TOKEN, 'PATH': '/usr/bin:/bin'},
        )
        self.assertTrue(any('exit 124' in f and 'command timed out after 1s' in f for f in fails), fails)
        self.assertIn('[REDACTED]', stdout)
        self.assertNotIn(mc.SYNTHETIC_TOKEN, stdout)
        self.assertNotIn(mc.SYNTHETIC_TOKEN, ' '.join(fails))

    def test_negative_controls_establish_unmutated_baseline_and_exact_mutation_causes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rt = root / 'orbit-runtime'
            cfg = root / 'etc-codex' / 'config.toml'
            pins, archives = _fixtures(root, mc.LINUX)
            mc.install_managed_clis(rt, pins, archives)
            c_ver, x_ver = pins['claude-code'].version, pins['codex'].version
            claude_bin = rt / 'claude' / c_ver / 'claude'
            claude_bin.write_text(f'#!/bin/sh\necho "{c_ver} (Claude Code)"\n', encoding='utf-8')
            codex_bin = rt / 'codex' / x_ver / 'bin/codex'
            codex_script = (
                f'#!/usr/bin/env python3\n'
                f'import json, os, re, sys, urllib.request\n'
                f'if sys.argv[1:] == ["--version"]:\n'
                f'    print("codex-cli {x_ver}")\n'
                f'    sys.exit(0)\n'
                f'if sys.argv[1:] == ["debug", "models"]:\n'
                f'    cfg = open({str(cfg)!r}, encoding="utf-8").read()\n'
                f"    m = re.search(r'base_url = \"([^\"]+)\"', cfg)\n"
                f'    url = m.group(1) + "/models?client_version={x_ver}"\n'
                f'    req = urllib.request.Request(url, headers={{"Authorization": "Bearer " + os.environ.get("ROUTER_TOKEN", "")}})\n'
                f'    opener = urllib.request.build_opener(urllib.request.ProxyHandler({{}}))\n'
                f'    body = opener.open(req, timeout=5).read().decode("utf-8")\n'
                f'    print(json.dumps(json.loads(body), separators=(",", ":")))\n'
                f'    sys.exit(0)\n'
                f'sys.exit(1)\n'
            )
            codex_bin.write_text(codex_script, encoding='utf-8')
            os.chmod(codex_bin, 0o755)
            cases = mc.build_cases(pins, rt, cfg, root / 'local/claude')

            # 1. With working fake CLIs, unmutated baseline and all negative controls must pass.
            neg_ok = mc.run_negative_controls(cases, pins, rt, cfg, port=0)
            self.assertTrue(neg_ok['unmutated_baseline']['passed'], neg_ok)
            for required in ('wrong_stub_route_version', 'stale_case_version_expectation', 'helper_removed',
                             'helper_not_executable', 'helper_is_directory', 'symlink_claude_current_wrong'):
                self.assertIn(required, neg_ok)
            for name, res in neg_ok.items():
                self.assertTrue(res['passed'], f'{name} failed: {res}')

            # A broken baseline must stop before any mutation can claim success.
            broken_codex = codex_script.replace('print(json.dumps(json.loads(body), separators=(",", ":")))', 'print("{}")')
            codex_bin.write_text(broken_codex, encoding='utf-8')
            os.chmod(codex_bin, 0o755)
            neg_broken = mc.run_negative_controls(cases, pins, rt, cfg, port=0)
            self.assertFalse(neg_broken['unmutated_baseline']['passed'], neg_broken)
            self.assertEqual(set(neg_broken), {'unmutated_baseline'})


if __name__ == '__main__':
    unittest.main()

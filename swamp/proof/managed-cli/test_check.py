"""Offline unit tests for the isolated Swamp managed CLI verification helpers."""
import io
import json
import os
import sys
import tarfile
import tempfile
import unittest
import urllib.request
from pathlib import Path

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


class ManagedCliCheckTests(unittest.TestCase):
    def test_loads_pins_from_core_yaml_without_hardcoding(self):
        pins = mc.load_pins(REPO_ROOT / 'crates/core-yaml/core.yaml')
        self.assertEqual(set(pins.keys()), {'claude-code', 'codex'})
        for pin in pins.values():
            self.assertRegex(pin.version, mc.PLAIN_NAME_RE)
            self.assertRegex(pin.sha256, mc.SHA256_RE)
            self.assertIn(pin.version, pin.url)

    def test_loads_all_three_swamp_cases_and_extracts_steps(self):
        cases = mc.load_swamp_cases(REPO_ROOT)
        self.assertEqual(cases['codex_catalog'].id, mc.CASE_CODEX_CATALOG[1])
        self.assertEqual(cases['claude_copy'].id, mc.CASE_CLAUDE_COPY[1])
        self.assertEqual(cases['nested_guests'].id, mc.CASE_NESTED_GUESTS[1])
        self.assertIsNotNone(cases['nested_guests'].pending)

        routes = mc.extract_http_stub_routes(cases['codex_catalog'])
        self.assertIn('*', routes)
        self.assertTrue(any(k.startswith('GET /v1/models?client_version=') for k in routes))

        inner_check, grep_line = mc.extract_codex_inner_check_and_grep(cases['codex_catalog'])
        self.assertIn('codex-code-mode-host', inner_check)
        self.assertIn('proof-codex-model', grep_line)

        claude_inner = mc.extract_claude_inner_script(cases['claude_copy'])
        self.assertIn('local-claude=absent', claude_inner)

        step, guest_script = mc.extract_nested_guest_step_and_script(cases['nested_guests'])
        self.assertEqual(step.name, 'node_sh')
        self.assertIn('codex-code-mode-host', guest_script)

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

    def test_package_helper_and_symlink_validators(self):
        with tempfile.TemporaryDirectory() as tmp:
            rt = Path(tmp) / 'orbit-runtime'
            c_ver, x_ver = '9.9.1', '8.8.2'
            claude_bin = rt / 'claude' / c_ver / 'claude'
            claude_bin.parent.mkdir(parents=True)
            claude_bin.write_bytes(b'#!/bin/sh\necho ok\n')
            os.chmod(claude_bin, 0o755)

            codex_dir = rt / 'codex' / x_ver
            (codex_dir / 'bin').mkdir(parents=True)
            (codex_dir / 'codex-package.json').write_text(json.dumps({'version': x_ver}), encoding='utf-8')
            for rel in ('bin/codex', 'bin/codex-code-mode-host'):
                p = codex_dir / rel
                p.write_bytes(b'#!/bin/sh\necho ok\n')
                os.chmod(p, 0o755)
            mc.install_runtime_symlinks(rt, c_ver, x_ver)

            self.assertEqual(mc.validate_installed_packages(rt, c_ver, x_ver), [])
            self.assertEqual(mc.validate_runtime_symlinks(rt, c_ver, x_ver), [])

            # Helper replaced with executable directory (mode 0755) must fail.
            helper = codex_dir / 'bin' / 'codex-code-mode-host'
            helper.unlink()
            helper.mkdir(mode=0o755)
            os.chmod(helper, 0o755)
            errs = mc.validate_installed_packages(rt, c_ver, x_ver)
            self.assertTrue(any('directory' in e for e in errs), errs)

            # Helper removed must fail.
            helper.rmdir()
            errs = mc.validate_installed_packages(rt, c_ver, x_ver)
            self.assertTrue(any('missing' in e for e in errs), errs)

            # Non-executable helper must fail.
            helper.write_bytes(b'not-exec')
            os.chmod(helper, 0o644)
            errs = mc.validate_installed_packages(rt, c_ver, x_ver)
            self.assertTrue(any('executable' in e for e in errs), errs)
            os.chmod(helper, 0o755)

            # Broken symlink must fail.
            mc._atomic_symlink(rt / 'claude' / 'current', '0.0.0-wrong')
            sym_errs = mc.validate_runtime_symlinks(rt, c_ver, x_ver)
            self.assertTrue(sym_errs)

    def test_adapt_unprivileged_contains_preserves_mode_and_versioned_path(self):
        adapted, skipped = mc.adapt_unprivileged_contains([
            'root 755 /opt/orbit-runtime/claude/9.9.1/claude',
            '9.9.1',
            '../claude/current/claude',
        ])
        self.assertEqual(adapted, ['755 /opt/orbit-runtime/claude/9.9.1/claude', '9.9.1', '../claude/current/claude'])
        self.assertEqual(skipped, ['root 755 /opt/orbit-runtime/claude/9.9.1/claude'])

    def test_loopback_stub_and_real_runner_node_sh_catch_wrong_route(self):
        routes = {
            'GET /v1/models?client_version=1.2.3': {'status': 200, 'body': {'models': [{'slug': 'proof-codex-model'}]}},
            '*': {'status': 200, 'body': {}},
        }
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with mc.LoopbackStubServer(routes, port=0) as stub:
            with opener.open(f'http://127.0.0.1:{stub.port}/v1/models?client_version=1.2.3', timeout=5) as resp:
                body = resp.read().decode('utf-8')
            self.assertIn('proof-codex-model', body)

            with opener.open(f'http://127.0.0.1:{stub.port}/__stub/requests', timeout=5) as resp:
                reqs = resp.read().decode('utf-8')

            ok_fails, _ = mc.run_node_sh_assertions(
                {'on': 'gateway', 'contains': ['/v1/models?client_version=1.2.3']},
                'cat',
                stdin_text=reqs,
            )
            self.assertEqual(ok_fails, [])

            stale_fails, _ = mc.run_node_sh_assertions(
                {'on': 'gateway', 'contains': ['/v1/models?client_version=9.9.9-stale']},
                'cat',
                stdin_text=reqs,
            )
            self.assertTrue(stale_fails)


if __name__ == '__main__':
    unittest.main()

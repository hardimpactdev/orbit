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
from types import SimpleNamespace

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

            corrupt = root / 'corrupt.tar.gz'
            corrupt.write_bytes(b'not-a-valid-gzip')
            with self.assertRaisesRegex(mc.ProofFailure, 'cannot be safely unpacked'):
                mc.validate_tarball_members(corrupt, allow_in_root_symlinks=True)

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


    def test_node_sh_timeout_classifies_hang_and_redacts_token(self):
        fails, stdout = mc.run_node_sh_assertions(
            {'on': 'app-dev', 'contains': ['never-printed']},
            f'printf "%s\n" "{mc.SYNTHETIC_TOKEN}"; (sleep 30) & wait',
            timeout_override=1,
        )
        self.assertTrue(any('exit 124' in f and 'command timed out after 1s' in f for f in fails), fails)
        self.assertNotIn(mc.SYNTHETIC_TOKEN, stdout)
        self.assertNotIn(mc.SYNTHETIC_TOKEN, ' '.join(fails))

    def test_negative_controls_establish_unmutated_baseline_and_exact_mutation_causes(self):
        c_ver, x_ver = '9.9.1', '8.8.2'
        claude_pin = mc.Pin('claude-code', c_ver, 'https://example.invalid/claude.tgz', '0' * 64)
        codex_pin = mc.Pin('codex', x_ver, 'https://example.invalid/codex.tar.gz', '1' * 64)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rt = root / 'orbit-runtime'
            cfg = root / 'etc-codex' / 'config.toml'

            claude_bin = rt / 'claude' / c_ver / 'claude'
            claude_bin.parent.mkdir(parents=True)
            claude_bin.write_text(f'#!/bin/sh\necho "{c_ver} (Claude Code)"\n', encoding='utf-8')
            os.chmod(claude_bin, 0o755)

            codex_dir = rt / 'codex' / x_ver
            (codex_dir / 'bin').mkdir(parents=True)
            (codex_dir / 'codex-package.json').write_text(json.dumps({'version': x_ver}), encoding='utf-8')
            helper_bin = codex_dir / 'bin' / 'codex-code-mode-host'
            helper_bin.write_text('#!/bin/sh\nexit 0\n', encoding='utf-8')
            os.chmod(helper_bin, 0o755)

            codex_bin = codex_dir / 'bin' / 'codex'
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
            mc.install_runtime_symlinks(rt, c_ver, x_ver)

            # Build lightweight case objects with the same Swamp step layout, pointed at `rt`.
            codex_stdin = (
                "sh -c '\n"
                'p=$(command -v codex) && echo "codex-resolved=$(readlink -f "$p")" || echo codex-missing\n'
                '[ -x "$(dirname "$(readlink -f "$p")")/codex-code-mode-host" ] && echo code-mode-host=present || echo code-mode-host=missing\n'
                'echo "codex-version=$(codex --version)"\n'
                "'\n"
                'printf \'%s\\n\' "$models" | grep -o \'"slug":"proof-codex-model"\' | head -n 1\n'
            )
            claude_stdin = (
                "INNER='\n"
                'check() {\n'
                '  p=$(command -v claude) || { echo "$1-missing"; return; }\n'
                '  echo "$1-resolved=$(readlink -f "$p")"\n'
                '  echo "$1-version=$(claude --version)"\n'
                '}\n'
                'check conn\n'
                f'(PATH={rt}/bin:/usr/bin:/bin; check bin)\n'
                f'(PATH={rt}/current/bin:/usr/bin:/bin; check current)\n'
                'echo local-claude=absent\n'
                "'\n"
            )
            nested_cmd = (
                "sh -c '\n"
                'for t in claude codex; do\n'
                '  p=$(command -v $t) && echo "$t-resolved=$(readlink -f "$p")" || echo $t-missing\n'
                'done\n'
                'codex=$(readlink -f "$(command -v codex)")\n'
                f'[ "$codex" = {rt}/codex/{x_ver}/bin/codex ] || echo codex-wrong-path\n'
                '[ -x "$(dirname "$codex")/codex-code-mode-host" ] && echo code-mode-host=present || echo code-mode-host=missing\n'
                'echo "codex-version=$(codex --version)"\n'
                "'\nGUEST\n"
            )

            cases = {
                'codex_catalog': SimpleNamespace(
                    id='fake-codex-catalog',
                    setup=[SimpleNamespace(name='http_stub', args={
                        'as': 'cliproxy',
                        'routes': {
                            f'GET /v1/models?client_version={x_ver}': {
                                'status': 200,
                                'body': {'models': [{'slug': 'proof-codex-model'}]},
                            },
                            '*': {'status': 200, 'body': {}},
                        },
                    })],
                    stages=[SimpleNamespace(
                        act=[SimpleNamespace(name='node_sh', args={
                            'on': 'app-dev',
                            'stdin': codex_stdin,
                            'contains': [
                                f'codex-resolved={rt}/codex/{x_ver}/bin/codex',
                                'code-mode-host=present',
                                f'codex-version=codex-cli {x_ver}',
                                '"slug":"proof-codex-model"',
                            ],
                            'lacks': ['codex-missing', 'codex-models-failed', 'code-mode-host=missing'],
                        })],
                        expect=[
                            SimpleNamespace(name='node_sh', args={
                                'on': 'app-dev',
                                'contains': ['root 644', 'model_provider = "orbit"', '[model_providers.orbit.auth]', ':8319/v1'],
                                'lacks': ['env_key'],
                            }),
                            SimpleNamespace(name='node_sh', args={
                                'on': 'gateway',
                                'contains': [f'/v1/models?client_version={x_ver}'],
                            }),
                        ],
                    )],
                ),
                'claude_copy': SimpleNamespace(
                    id='fake-claude-copy',
                    stages=[SimpleNamespace(
                        act=[SimpleNamespace(name='node_sh', args={
                            'on': 'app-dev',
                            'stdin': claude_stdin,
                            'contains': [
                                f'conn-resolved={rt}/claude/{c_ver}/claude',
                                f'conn-version={c_ver} (Claude Code)',
                                f'bin-resolved={rt}/claude/{c_ver}/claude',
                                f'bin-version={c_ver} (Claude Code)',
                                f'current-resolved={rt}/claude/{c_ver}/claude',
                                f'current-version={c_ver} (Claude Code)',
                                'local-claude=absent',
                            ],
                            'lacks': ['-missing'],
                        })],
                        expect=[SimpleNamespace(name='node_sh', args={
                            'on': 'app-dev',
                            'cmd': f'stat -c "%U %a %n" {rt}/claude/{c_ver}/claude; readlink {rt}/claude/current {rt}/bin/claude',
                            'contains': [f'root 755 {rt}/claude/{c_ver}/claude', c_ver, '../claude/current/claude'],
                        })],
                    )],
                ),
                'nested_guests': SimpleNamespace(
                    id='fake-nested-guests',
                    stages=[SimpleNamespace(
                        act=[SimpleNamespace(name='node_sh', args={
                            'on': 'app-dev',
                            'cmd': nested_cmd,
                            'contains': [
                                f'claude-resolved={rt}/claude/{c_ver}/claude',
                                f'codex-resolved={rt}/codex/{x_ver}/bin/codex',
                                'code-mode-host=present',
                                f'codex-version=codex-cli {x_ver}',
                            ],
                            'lacks': ['-missing', 'codex-wrong-path', 'code-mode-host=missing'],
                        })],
                    )],
                ),
            }

            # 1. With working fake CLIs, unmutated baseline and all negative controls must pass.
            neg_ok = mc.run_negative_controls(cases, claude_pin, codex_pin, rt, cfg, port=0)
            self.assertTrue(neg_ok['unmutated_baseline']['passed'], neg_ok)
            for name, res in neg_ok.items():
                self.assertTrue(res['passed'], f'{name} failed: {res}')

            # 2. If codex omits the proof-model slug, baseline, stale-version, and helper-removed must FAIL
            # (proving those controls cannot pass due to an omitted proof-codex-model slug).
            broken_codex = codex_script.replace('print(json.dumps(json.loads(body), separators=(",", ":")))', 'print("{}")')
            codex_bin.write_text(broken_codex, encoding='utf-8')
            os.chmod(codex_bin, 0o755)
            neg_broken = mc.run_negative_controls(cases, claude_pin, codex_pin, rt, cfg, port=0)
            self.assertFalse(neg_broken['unmutated_baseline']['passed'], neg_broken)
            self.assertFalse(neg_broken['stale_case_version_expectation']['passed'], neg_broken)
            self.assertFalse(neg_broken['helper_removed']['passed'], neg_broken)
            self.assertFalse(neg_broken['helper_not_executable']['passed'], neg_broken)

if __name__ == '__main__':
    unittest.main()

#!/usr/bin/env python3
"""Hermetic tests for dev/macos-ci-scaleset/bootstrap.py and cross-checks against Rust pins."""

from __future__ import annotations

import hashlib
import io
import json
import os
import re
import stat
import tarfile
import tempfile
import unittest
from pathlib import Path

import bootstrap


REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT_DIR = Path(__file__).resolve().parent


def build_fixture_tarball(
    dest: Path,
    extra_entries: list[tuple[str, bytes, int]] | None = None,
    symlink_entries: list[tuple[str, str]] | None = None,
) -> tuple[str, str, dict[str, str]]:
    """Creates a synthetic hermetic runner tarball matching the official structure."""
    files = {
        "run.sh": (b"#!/bin/sh\nexit 0\n", 0o755),
        "run-helper.sh.template": (b"#!/bin/sh\nexit 0\n", 0o755),
        "bin/Runner.Listener": (b"listener-bin", 0o755),
        "bin/Runner.Listener.dll": (b"listener-dll", 0o644),
        "bin/Runner.Worker": (b"worker-bin", 0o755),
        "bin/Runner.Worker.dll": (b"worker-dll", 0o644),
        "externals/node24/lib/node_modules/npm/bin/npm-cli.js": (b"#!/usr/bin/env node\n", 0o755),
    }
    if extra_entries:
        for rel, body, mode in extra_entries:
            files[rel] = (body, mode)

    links = list(symlink_entries) if symlink_entries is not None else [
        ("externals/node24/bin/npm", "../lib/node_modules/npm/bin/npm-cli.js")
    ]

    with tarfile.open(dest, "w:gz") as tf:
        for rel, (body, mode) in sorted(files.items()):
            info = tarfile.TarInfo(name=f"./{rel}")
            info.size = len(body)
            info.mode = mode
            tf.addfile(info, io.BytesIO(body))
        for rel, target in sorted(links):
            info = tarfile.TarInfo(name=f"./{rel}")
            info.type = tarfile.SYMTYPE
            info.linkname = target
            info.mode = 0o777
            tf.addfile(info)

    tar_sha = bootstrap.sha256_file(dest)
    key_hashes = {
        k: hashlib.sha256(files[k][0]).hexdigest()
        for k in bootstrap.KEY_FILES
    }
    with tempfile.TemporaryDirectory() as tmp:
        stage = Path(tmp) / "extracted"
        stage.mkdir()
        bootstrap.safe_extract_tarball(dest, stage)
        tree_sha, _ = bootstrap.compute_tree_audit(stage, require_root_owned=False)
    return tar_sha, tree_sha, key_hashes


class BootstrapCrossCheckTests(unittest.TestCase):
    def test_bootstrap_script_matches_rust_contract_and_sha256(self) -> None:
        script_bytes = (SCRIPT_DIR / "orbit-ci-macos-bootstrap").read_bytes()
        self.assertEqual(
            bootstrap.sha256_bytes(script_bytes),
            bootstrap.BOOTSTRAP_SHA256,
            "orbit-ci-macos-bootstrap digest drifted from bootstrap.py",
        )
        types_rs = (REPO_ROOT / "crates/agent/src/macos/scaleset/types.rs").read_text(
            encoding="utf-8"
        )
        match = re.search(
            r'pub const MACOS_BOOTSTRAP_CONTRACT: &str = r#"(.*?)"#;',
            types_rs,
            re.DOTALL,
        )
        self.assertIsNotNone(match, "MACOS_BOOTSTRAP_CONTRACT not found in types.rs")
        assert match is not None
        self.assertEqual(
            script_bytes.decode("utf-8"),
            match.group(1),
            "dev/macos-ci-scaleset/orbit-ci-macos-bootstrap must match MACOS_BOOTSTRAP_CONTRACT byte-for-byte",
        )

    def test_pinned_constants_match_rust_system_rs(self) -> None:
        system_rs = (REPO_ROOT / "crates/agent/src/macos/scaleset/system.rs").read_text(
            encoding="utf-8"
        )
        self.assertIn(f'"{bootstrap.RUNNER_SHA256}"', system_rs)
        self.assertIn(f'"{bootstrap.RUNNER_TREE_SHA256}"', system_rs)
        self.assertIn(f'"{bootstrap.CONTROLLER_ROOT}"', system_rs)
        self.assertIn(f'"{bootstrap.RUNNER_TARBALL}"', system_rs)
        for rel, digest in bootstrap.KEY_FILES.items():
            self.assertIn(f'"{rel}"', system_rs)
            self.assertIn(f'"{digest}"', system_rs)


class BootstrapInstallerHermeticTests(unittest.TestCase):
    def test_install_verify_and_tamper_detection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "orbit-ci"
            tarball = Path(tmp) / "runner.tar.gz"
            tar_sha, tree_sha, key_hashes = build_fixture_tarball(tarball)
            bootstrap_src = SCRIPT_DIR / "orbit-ci-macos-bootstrap"

            manifest_path = bootstrap.install_runner(
                root=root,
                bootstrap_src=bootstrap_src,
                tarball_path=tarball,
                expected_tarball_sha256=tar_sha,
                expected_tree_sha256=tree_sha,
                expected_key_files=key_hashes,
                fixture_mode=True,
            )
            self.assertTrue(manifest_path.exists())
            self.assertEqual(stat.S_IMODE(os.lstat(root / "lock").st_mode), 0o700)
            self.assertEqual(stat.S_IMODE(os.lstat(root / "jobs").st_mode), 0o711)
            self.assertEqual(
                stat.S_IMODE(os.lstat(root / "libexec/orbit-ci-macos-bootstrap").st_mode),
                0o755,
            )

            report = bootstrap.verify_install(
                root=root,
                expected_tarball_sha256=tar_sha,
                expected_tree_sha256=tree_sha,
                expected_key_files=key_hashes,
                require_root_owned=False,
            )
            self.assertTrue(report["verified"])

            # 1. Tampering with bootstrap fails closed.
            ep = root / "libexec/orbit-ci-macos-bootstrap"
            orig_ep = ep.read_bytes()
            ep.write_bytes(orig_ep + b"# tampered\n")
            with self.assertRaisesRegex(bootstrap.BootstrapError, "SHA-256 mismatch"):
                bootstrap.verify_install(
                    root=root,
                    expected_tarball_sha256=tar_sha,
                    expected_tree_sha256=tree_sha,
                    expected_key_files=key_hashes,
                    require_root_owned=False,
                )
            ep.write_bytes(orig_ep)

            # 2. Polluting runner source with .credentials fails pristine check.
            cred = root / "runner" / bootstrap.RUNNER_VERSION / ".credentials"
            cred.write_text("{}", encoding="utf-8")
            with self.assertRaisesRegex(bootstrap.BootstrapError, "not pristine"):
                bootstrap.verify_install(
                    root=root,
                    expected_tarball_sha256=tar_sha,
                    expected_tree_sha256=tree_sha,
                    expected_key_files=key_hashes,
                    require_root_owned=False,
                )
            cred.unlink()

            # 3. Widening lock dir permissions fails locked controller check.
            os.chmod(root / "lock", 0o755)
            with self.assertRaisesRegex(bootstrap.BootstrapError, "mode 0700"):
                bootstrap.verify_install(
                    root=root,
                    expected_tarball_sha256=tar_sha,
                    expected_tree_sha256=tree_sha,
                    expected_key_files=key_hashes,
                    require_root_owned=False,
                )
            os.chmod(root / "lock", 0o700)

            # 4. Tampering with bin/Runner.Listener fails digest check.
            listener = root / "runner" / bootstrap.RUNNER_VERSION / "bin/Runner.Listener"
            listener.write_bytes(b"tampered")
            with self.assertRaisesRegex(bootstrap.BootstrapError, "SHA-256 mismatch"):
                bootstrap.verify_install(
                    root=root,
                    expected_tarball_sha256=tar_sha,
                    expected_tree_sha256=tree_sha,
                    expected_key_files=key_hashes,
                    require_root_owned=False,
                )

    def test_tarball_traversal_escaping_symlink_and_wrong_sha_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "orbit-ci"
            bootstrap_src = SCRIPT_DIR / "orbit-ci-macos-bootstrap"

            # Wrong tarball SHA rejected before extraction.
            good_tar = Path(tmp) / "good.tar.gz"
            _, tree_sha, key_hashes = build_fixture_tarball(good_tar)
            with self.assertRaisesRegex(bootstrap.BootstrapError, "SHA-256 mismatch"):
                bootstrap.install_runner(
                    root=root,
                    bootstrap_src=bootstrap_src,
                    tarball_path=good_tar,
                    expected_tarball_sha256="0" * 64,
                    expected_tree_sha256=tree_sha,
                    expected_key_files=key_hashes,
                    fixture_mode=True,
                )

            # Escaping symlink in tarball rejected.
            bad_link_tar = Path(tmp) / "bad-link.tar.gz"
            with tarfile.open(bad_link_tar, "w:gz") as tf:
                info = tarfile.TarInfo(name="./escape")
                info.type = tarfile.SYMTYPE
                info.linkname = "../../etc/passwd"
                tf.addfile(info)
            with self.assertRaisesRegex(bootstrap.BootstrapError, "escapes"):
                bootstrap.safe_extract_tarball(bad_link_tar, Path(tmp) / "out1")

            # Personal /Users path rejected.
            with self.assertRaisesRegex(bootstrap.BootstrapError, "personal /Users"):
                bootstrap.verify_dir_chain(
                    Path("/Users/nick/orbit-ci"),
                    require_root_owned=False,
                    allow_missing_tail=True,
                )

    def test_check_agent_config_enforces_nick_only_and_default_off(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cfg = Path(tmp) / "config.json"

            # Default off on non-nick is fine (inactive).
            cfg.write_text(json.dumps({"node": "mini", "primary_user": "nick"}))
            res = bootstrap.check_agent_config(cfg)
            self.assertFalse(res["opt_in_active"])

            # Opt-in on non-nick is refused.
            cfg.write_text(
                json.dumps(
                    {
                        "node": "mini",
                        "primary_user": "nick",
                        "ci_scaleset": {"enabled": True, "trusted_host": True},
                    }
                )
            )
            with self.assertRaisesRegex(bootstrap.BootstrapError, "only on node 'nick'"):
                bootstrap.check_agent_config(cfg)

            # Opt-in on nick with distinct primary_user passes.
            cfg.write_text(
                json.dumps(
                    {
                        "node": "nick",
                        "primary_user": "nick",
                        "ci_scaleset": {"enabled": True, "trusted_host": True},
                    }
                )
            )
            res = bootstrap.check_agent_config(cfg)
            self.assertTrue(res["opt_in_active"])

            # Personal /Users override refused.
            cfg.write_text(
                json.dumps(
                    {
                        "node": "nick",
                        "primary_user": "nick",
                        "ci_scaleset": {
                            "enabled": True,
                            "trusted_host": True,
                            "jobs_root": "/Users/nick/jobs",
                        },
                    }
                )
            )
            with self.assertRaisesRegex(bootstrap.BootstrapError, "non-personal"):
                bootstrap.check_agent_config(cfg)

            # Corrupt JSON or non-object ci_scaleset refused cleanly as BootstrapError.
            cfg.write_text("{not-json", encoding="utf-8")
            with self.assertRaisesRegex(bootstrap.BootstrapError, "invalid JSON"):
                bootstrap.check_agent_config(cfg)

            cfg.write_text(json.dumps({"node": "nick", "ci_scaleset": True}))
            with self.assertRaisesRegex(bootstrap.BootstrapError, "JSON object"):
                bootstrap.check_agent_config(cfg)

    def test_symlink_controller_dirs_corrupt_manifest_and_tools_bin_perms_fail_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "orbit-ci"
            tarball = Path(tmp) / "runner.tar.gz"
            tar_sha, tree_sha, key_hashes = build_fixture_tarball(tarball)
            bootstrap_src = SCRIPT_DIR / "orbit-ci-macos-bootstrap"

            # Symlinked lock dir refused during install before chmod/chown.
            root.mkdir()
            decoy = Path(tmp) / "decoy"
            decoy.mkdir()
            os.symlink(decoy, root / "lock")
            with self.assertRaisesRegex(bootstrap.BootstrapError, "refusing symlink"):
                bootstrap.install_runner(
                    root=root,
                    bootstrap_src=bootstrap_src,
                    tarball_path=tarball,
                    expected_tarball_sha256=tar_sha,
                    expected_tree_sha256=tree_sha,
                    expected_key_files=key_hashes,
                    fixture_mode=True,
                )
            (root / "lock").unlink()

            # Clean install then test missing/corrupt manifest and group-writable tools/bin.
            manifest_path = bootstrap.install_runner(
                root=root,
                bootstrap_src=bootstrap_src,
                tarball_path=tarball,
                expected_tarball_sha256=tar_sha,
                expected_tree_sha256=tree_sha,
                expected_key_files=key_hashes,
                fixture_mode=True,
            )
            os.chmod(root / "tools" / "bin", 0o775)
            with self.assertRaisesRegex(bootstrap.BootstrapError, "group- or world-writable"):
                bootstrap.verify_install(
                    root=root,
                    expected_tarball_sha256=tar_sha,
                    expected_tree_sha256=tree_sha,
                    expected_key_files=key_hashes,
                    require_root_owned=False,
                )
            os.chmod(root / "tools" / "bin", 0o755)

            orig_manifest = manifest_path.read_text(encoding="utf-8")
            manifest_path.write_text("{corrupt", encoding="utf-8")
            with self.assertRaisesRegex(bootstrap.BootstrapError, "invalid JSON"):
                bootstrap.verify_install(
                    root=root,
                    expected_tarball_sha256=tar_sha,
                    expected_tree_sha256=tree_sha,
                    expected_key_files=key_hashes,
                    require_root_owned=False,
                )
            manifest_path.unlink()
            with self.assertRaisesRegex(bootstrap.BootstrapError, "does not exist"):
                bootstrap.verify_install(
                    root=root,
                    expected_tarball_sha256=tar_sha,
                    expected_tree_sha256=tree_sha,
                    expected_key_files=key_hashes,
                    require_root_owned=False,
                )
            manifest_path.write_text(orig_manifest, encoding="utf-8")

            # Missing bootstrap entrypoint raises clean BootstrapError.
            ep = root / "libexec/orbit-ci-macos-bootstrap"
            ep.unlink()
            with self.assertRaisesRegex(bootstrap.BootstrapError, "does not exist"):
                bootstrap.verify_install(
                    root=root,
                    expected_tarball_sha256=tar_sha,
                    expected_tree_sha256=tree_sha,
                    expected_key_files=key_hashes,
                    require_root_owned=False,
                )


if __name__ == "__main__":
    unittest.main()

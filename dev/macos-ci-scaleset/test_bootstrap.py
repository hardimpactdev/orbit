#!/usr/bin/env python3
"""Hermetic tests for dev/macos-ci-scaleset/bootstrap.py and cross-checks against Rust pins."""

from __future__ import annotations

import ctypes
import errno
import hashlib
import io
import json
import os
import re
import stat
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest import mock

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

            # Re-check the installed tree without the original archive or any install step.
            tarball.unlink()
            verify = bootstrap.verify_install
            def verify_fixture(root, require_root_owned):
                self.assertTrue(require_root_owned)
                return verify(
                    root=root, require_root_owned=False,
                    expected_tarball_sha256=tar_sha, expected_tree_sha256=tree_sha,
                    expected_key_files=key_hashes,
                )

            with mock.patch.object(bootstrap, "verify_install", verify_fixture), mock.patch.object(
                bootstrap, "install_runner"
            ) as install, mock.patch.object(
                bootstrap, "check_runner_account_and_session", return_value={"uid": 503}
            ) as account, mock.patch("sys.stdout", new_callable=io.StringIO) as stdout:
                rc = bootstrap.main(["--verify", "--root", str(root)])
                self.assertEqual(rc, 0)
                self.assertTrue(json.loads(stdout.getvalue())["install"]["verified"])
                account.assert_called_once_with(primary_user=None, require_root=True)
                install.assert_not_called()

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

    def test_launchctl_missing_gui_domain_exit_112_classified_conservatively(self) -> None:
        # Exact verified macOS output on `nick` for missing gui/503 domain (exit 112).
        state, _ = bootstrap.classify_launchctl_gui_print(
            503, 112, "", "Could not find domain for user gui: 503\n"
        )
        self.assertEqual(state, "headless")

        # Older macOS phrasing with exit 113 and exact domain token.
        state, _ = bootstrap.classify_launchctl_gui_print(
            503, 113, "", 'Could not find domain for "gui/503"\n'
        )
        self.assertEqual(state, "headless")

        # Active gui/503 domain.
        state, _ = bootstrap.classify_launchctl_gui_print(
            503, 0, "gui/503 = {\n}", ""
        )
        self.assertEqual(state, "gui_active")

        # Ambiguous / mismatched / unexpected outputs fail closed as unknown.
        for rc, out, err in [
            (112, "", ""),
            (113, "", 'Could not find service "gui/503"\n'),
            (112, "", "Could not find domain for user gui: 501\n"),
            (112, "", "Could not find domain for user gui: 5030\n"),
            (112, "gui/503 = { ... }\n", "Could not find domain for user gui: 503\n"),
            (1, "", "Could not find domain for user gui: 503\n"),
        ]:
            state, _ = bootstrap.classify_launchctl_gui_print(503, rc, out, err)
            self.assertEqual(
                state,
                "unknown",
                f"expected unknown for rc={rc} stdout={out!r} stderr={err!r}",
            )

    def test_darwin_probe_uses_plain_process_groups_after_fork(self) -> None:
        parent = os.getpid()
        uid, gid = os.getuid(), os.getgid()
        library = mock.Mock()

        def getgroups(size, groups):
            self.assertNotEqual(os.getpid(), parent)
            self.assertEqual(os.getcwd(), "/")
            self.assertEqual(size, 16)
            self.assertEqual(groups._type_, ctypes.c_uint32)
            ctypes.set_errno(errno.EINVAL)
            groups[0] = first
            return count

        library.getgroups.side_effect = getgroups
        with tempfile.TemporaryDirectory() as tmp, mock.patch(
            "sys.platform", "darwin"
        ), mock.patch("ctypes.CDLL", return_value=library) as load, mock.patch(
            "os.getgroups", return_value=list(range(7))
        ), mock.patch("os.setgroups"), mock.patch("os.setgid"), mock.patch("os.setuid"):
            home = Path(tmp).resolve()
            original = Path.cwd()
            try:
                os.chdir(home)
                for count, first, reason in (
                    (1, gid, "can list"),
                    (2, gid, "2 process groups"),
                    (1, gid + 1, "getgroups returned gid="),
                    (-1, gid, f"getgroups failed (errno={errno.EINVAL})"),
                    (17, gid, f"getgroups failed (errno={errno.EOVERFLOW})"),
                ):
                    with self.subTest(count=count, first=first):
                        with self.assertRaises(bootstrap.BootstrapError) as raised:
                            bootstrap.probe_dir_isolated(home, drop_to=(uid, gid))
                        self.assertIn(reason, str(raised.exception))
                        self.assertEqual("chmod" in str(raised.exception), reason == "can list")
                        self.assertEqual(Path.cwd(), home)
                        # Calls in a forked child would not be recorded here.
                        load.assert_called_once_with("/usr/lib/libSystem.B.dylib", use_errno=True)
                        load.reset_mock()
            finally:
                os.chdir(original)

    def test_darwin_binding_and_drop_errors_do_not_suggest_acl_changes(self) -> None:
        with mock.patch("sys.platform", "darwin"), mock.patch(
            "ctypes.CDLL", side_effect=OSError("sensitive details")
        ), mock.patch("os.fork") as fork:
            with self.assertRaisesRegex(bootstrap.BootstrapError, "plain Darwin getgroups") as error:
                bootstrap.probe_dir_isolated(Path("/"), (503, 20))
            fork.assert_not_called()
            self.assertNotIn("sensitive", str(error.exception))
            self.assertNotIn("chmod", str(error.exception))

        with mock.patch("os.setgroups", side_effect=OSError(errno.EPERM, "sensitive details")):
            with self.assertRaisesRegex(bootstrap.BootstrapError, "setgroups failed") as error:
                bootstrap.probe_dir_isolated(Path("/"), (503, 20))
            self.assertIn(f"errno={errno.EPERM}", str(error.exception))
            self.assertNotIn("sensitive", str(error.exception))
            self.assertNotIn("chmod", str(error.exception))

    def test_personal_home_isolation_probe_and_collection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            drop_to = (65534, 65534) if os.geteuid() == 0 else None

            if drop_to:
                os.chmod(root, 0o711)  # Test the target, not a private temp parent.

            def mk_dir(name: str, mode: int) -> Path:
                p = root / name
                p.mkdir()
                if drop_to:
                    os.chown(p, *drop_to)
                os.chmod(p, mode)
                return p

            d0750 = mk_dir("h0750", 0o750)
            d0100 = mk_dir("h0100", 0o100)
            d0400 = mk_dir("h0400", 0o400)
            d0200 = mk_dir("h0200", 0o200)
            d0000 = mk_dir("h0000", 0o000)
            sym = root / "hsym"
            os.symlink(d0000, sym)

            try:
                with self.assertRaisesRegex(bootstrap.BootstrapError, "can list"):
                    bootstrap.probe_dir_isolated(d0750, drop_to=drop_to)
                with self.assertRaisesRegex(bootstrap.BootstrapError, "can traverse"):
                    bootstrap.probe_dir_isolated(d0100, drop_to=drop_to)
                with self.assertRaisesRegex(bootstrap.BootstrapError, "can list"):
                    bootstrap.probe_dir_isolated(d0400, drop_to=drop_to)
                with self.assertRaisesRegex(bootstrap.BootstrapError, "write access"):
                    bootstrap.probe_dir_isolated(d0200, drop_to=drop_to)

                # 0000 passes all effective list/traverse/chdir/access checks.
                bootstrap.probe_dir_isolated(d0000, drop_to=drop_to)

                # Missing path and symlink fail closed.
                with self.assertRaisesRegex(bootstrap.BootstrapError, "does not exist"):
                    bootstrap.probe_dir_isolated(root / "missing", drop_to=drop_to)
                with self.assertRaisesRegex(bootstrap.BootstrapError, "symlink"):
                    bootstrap.probe_dir_isolated(sym, drop_to=drop_to)

                # Non-root drop failure fails closed.
                if os.geteuid() != 0:
                    with self.assertRaisesRegex(
                        bootstrap.BootstrapError, "reduced runner identity"
                    ):
                        bootstrap.probe_dir_isolated(d0000, drop_to=(503, 20))

                # collect_personal_homes discovers non-runner personal dirs and rejects aliasing.
                fake_users = root / "Users"
                nckrtl = fake_users / "nckrtl"
                runner_home = fake_users / "ci-runner"
                nckrtl.mkdir(parents=True)
                runner_home.mkdir(parents=True)
                cur_uid = os.geteuid()
                if cur_uid != 0:
                    homes = bootstrap.collect_personal_homes(
                        runner_uid=503,
                        runner_home=runner_home,
                        primary_user_account=("nckrtl", cur_uid, nckrtl),
                        users_root=fake_users,
                    )
                    self.assertEqual(homes, [nckrtl])
                with self.assertRaisesRegex(bootstrap.BootstrapError, "must be distinct"):
                    bootstrap.collect_personal_homes(
                        runner_uid=503,
                        runner_home=runner_home,
                        primary_user_account=("ci-runner", 503, runner_home),
                        users_root=fake_users,
                    )
            finally:
                for p in (d0750, d0100, d0400, d0200, d0000):
                    os.chmod(p, 0o700)

    def test_isolate_home_acl_plan_apply_idempotent_and_rollback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            home = root / "nckrtl"
            home.mkdir(mode=0o750)

            # 1. Plan mode is strictly read-only and returns exact apply/verify/rollback commands.
            plan = bootstrap.isolate_home_acl(home, mode="plan")
            self.assertEqual(plan["mode"], "plan")
            self.assertEqual(plan["acl_spec"], "user:ci-runner deny list,search")
            self.assertIn('+a# 0 "user:ci-runner deny list,search"', str(plan["apply_shell"]))
            self.assertIn('-a "user:ci-runner deny list,search"', str(plan["rollback_shell"]))

            # 2. Simulate Nick host ACL state (`0750 staff` + `0: group:everyone deny delete`).
            acl_lines = ["0: group:everyone deny delete"]
            commands_seen: list[list[str]] = []
            probed: list[Path] = []

            def fake_run(cmd: list[str] | tuple[str, ...]) -> subprocess.CompletedProcess[str]:
                argv = list(cmd)
                commands_seen.append(argv)
                if argv[:2] == ["/bin/ls", "-led"]:
                    header = f"drwxr-x---+ 20 nckrtl staff 640 Dec 16 00:00 {home}\n"
                    body = "\n".join(f" {line}" for line in acl_lines)
                    return subprocess.CompletedProcess(argv, 0, header + body + "\n", "")
                if argv[:3] == ["/bin/chmod", "+a#", "0"]:
                    acl_lines.insert(0, f"0: {argv[3]}")
                    return subprocess.CompletedProcess(argv, 0, "", "")
                if argv[:2] == ["/bin/chmod", "-a"]:
                    target = argv[2]
                    acl_lines[:] = [l for l in acl_lines if target not in l]
                    return subprocess.CompletedProcess(argv, 0, "", "")
                raise AssertionError(f"unexpected command: {argv}")

            def fake_probe(path: Path, _drop: tuple[int, int] | None) -> None:
                probed.append(path)
                if not any("user:ci-runner deny list,search" in l for l in acl_lines):
                    raise bootstrap.BootstrapError("still listable")

            # Apply adds only the user-specific deny ACL, preserves deny-delete, and probes isolation.
            applied = bootstrap.isolate_home_acl(
                home,
                mode="apply",
                run_cmd=fake_run,
                probe_fn=fake_probe,
                allow_non_darwin=True,
            )
            self.assertTrue(applied["applied"])
            self.assertFalse(applied["already_present"])
            self.assertTrue(applied["verified_isolated"])
            self.assertEqual(probed, [home])
            self.assertIn("group:everyone deny delete", str(applied["acl_after"]))
            self.assertIn("user:ci-runner deny list,search", str(applied["acl_after"]))

            # Second apply is idempotent (no duplicate chmod +a#).
            chmod_before = sum(1 for c in commands_seen if c[0] == "/bin/chmod")
            again = bootstrap.isolate_home_acl(
                home,
                mode="apply",
                run_cmd=fake_run,
                probe_fn=fake_probe,
                allow_non_darwin=True,
            )
            self.assertFalse(again["applied"])
            self.assertTrue(again["already_present"])
            self.assertEqual(
                sum(1 for c in commands_seen if c[0] == "/bin/chmod"), chmod_before
            )

            # Rollback removes only the ci-runner ACE and leaves deny-delete intact.
            rolled = bootstrap.isolate_home_acl(
                home,
                mode="rollback",
                run_cmd=fake_run,
                probe_fn=fake_probe,
                allow_non_darwin=True,
            )
            self.assertTrue(rolled["rolled_back"])
            self.assertTrue(rolled["was_present"])
            self.assertIn("group:everyone deny delete", str(rolled["acl_after"]))
            self.assertNotIn("ci-runner", str(rolled["acl_after"]))

            # Symlinks and protected runner home are refused.
            sym_home = root / "sym-nckrtl"
            os.symlink(home, sym_home)
            with self.assertRaisesRegex(bootstrap.BootstrapError, "symlink"):
                bootstrap.isolate_home_acl(sym_home, mode="plan")

    def test_quarantine_status_reports_distinct_slot_diagnostics_and_recovery_hint(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            state_dir = root / "agent-state"
            slots_dir = state_dir / "scaleset" / "slots"
            slots_dir.mkdir(parents=True)
            controller_root = root / "orbit-ci"
            (controller_root / "jobs" / "slot-0" / "run-q0").mkdir(parents=True)
            (controller_root / "jobs" / "slot-1").mkdir(parents=True)

            (slots_dir / "slot-0.json").write_text(
                json.dumps(
                    {
                        "state": "quarantined",
                        "run_id": "run-q0",
                        "reason": "detached helper survived grace",
                        "scope": {"scope": "unknown_process_same_boot", "boot_id": "boot-1"},
                    }
                ),
                encoding="utf-8",
            )
            (slots_dir / "slot-1.json").write_text("{corrupt-json", encoding="utf-8")

            report = bootstrap.inspect_quarantine_state(state_dir, controller_root)
            self.assertEqual(report["quarantined_slots"], ["slot-0", "slot-1"])
            self.assertEqual(report["slots"]["slot-0"]["state"], "quarantined")
            self.assertEqual(report["slots"]["slot-0"]["leftover_job_entries"], ["run-q0"])
            self.assertEqual(report["slots"]["slot-1"]["state"], "corrupt")
            self.assertIn("ps -u ci-runner", str(report["safe_recovery"]))


if __name__ == "__main__":
    unittest.main()

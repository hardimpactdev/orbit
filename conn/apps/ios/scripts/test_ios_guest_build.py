"""Offline tests for ios_guest_build.py (disposable nick-vm unsigned build + offscreen simulator tests).

Runs automatically in CI via:
    python3 -I -m unittest discover -s apps/ios/scripts -p 'test_*.py'   # from conn/

No live Mac commands, no network, no heavy builds.
"""

from __future__ import annotations

import ast
import io
import json
import os
from pathlib import Path
import plistlib
import shutil
import stat
import sys
import tarfile
import tempfile
import types
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ios_guest_build as G  # noqa: E402
import ios_release as R  # noqa: E402
import test_ios_release as T  # noqa: E402


PROJECT_YML = """name: Conn
options:
  bundleIdPrefix: com.nckrtl
  deploymentTarget:
    iOS: "27.0"
settings:
  base:
    DEVELOPMENT_TEAM: 9SVJ4SYB9B
    MARKETING_VERSION: "0.1.0"
    CURRENT_PROJECT_VERSION: "130"
packages:
  DesignKit:
    path: ../../../../design-kit/DesignKit
targets:
  Conn:
    type: application
    platform: iOS
    settings:
      base:
        PRODUCT_BUNDLE_IDENTIFIER: com.nckrtl.conn.ios
"""


def write_tar_gz(dest: Path, files: dict[str, bytes | str], *, symlinks: dict[str, str] | None = None) -> None:
    with tarfile.open(dest, "w:gz") as tf:
        for name, content in files.items():
            data = content.encode("utf-8") if isinstance(content, str) else content
            info = tarfile.TarInfo(name=name)
            info.size = len(data)
            info.mode = 0o755 if name.endswith(".sh") else 0o644
            tf.addfile(info, io.BytesIO(data))
        for name, target in (symlinks or {}).items():
            info = tarfile.TarInfo(name=name)
            info.type = tarfile.SYMTYPE
            info.linkname = target
            tf.addfile(info)


class GuestHarness:
    def __init__(self, root: Path) -> None:
        self.root = root
        self.home = root / "guest-home"
        self.home.mkdir(mode=0o700)
        self.bin_dir = root / "bin"
        self.bin_dir.mkdir(mode=0o700)
        self.fake_dir = root / "fake"
        self.fake_dir.mkdir(mode=0o700)
        self.log_path = root / "guest.log"
        self.log_path.write_text("", encoding="utf-8")
        self.ios_macho, _ = T.build_ios_macho()

        self.reset_fakes()
        self.write_default_archives()
        self._install_fakes()

    def set_fake(self, name: str, data: str | bytes) -> None:
        p = self.fake_dir / name
        if isinstance(data, bytes):
            p.write_bytes(data)
        else:
            p.write_text(data, encoding="utf-8")

    def reset_fakes(self) -> None:
        self.set_fake("vmm_present", "1\n")
        self.set_fake("hostname", "orbit-polar-aaaaaaaa-145\n")
        self.set_fake("xcodegen_rc", "0")
        self.set_fake("xcodegen_pbx_dk", G.EXPECTED_DESIGNKIT_REL)
        self.set_fake("bindings_rc", "0")
        self.set_fake("build_core_rc", "0")
        self.set_fake("test_rc", "0")
        self.set_fake("archive_rc", "0")
        self.set_fake("archive_extra_forbidden", "")
        self.set_fake("archive_exe.bin", self.ios_macho)
        self.set_fake("sim_delete_rc", "0")
        self.set_fake("rescan_rc", "0")
        self.set_fake("runtimes_before_rescan.json", "")
        self.set_fake("runtimes.json", json.dumps({
            "runtimes": [{
                "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-27-0",
                "platform": "iOS",
                "version": "27.0",
                "isAvailable": True,
            }]
        }))
        self.set_fake("devicetypes.json", json.dumps({
            "devicetypes": [{
                "identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-16-Pro",
                "name": "iPhone 16 Pro",
                "productFamily": "iPhone",
            }]
        }))
        self.set_test_results(unit_passed=50, unit_failed=0, unit_skipped=0, ui_passed=4, ui_failed=0, ui_skipped=12)

    def set_test_results(
        self,
        *,
        unit_passed: int,
        unit_failed: int,
        unit_skipped: int,
        ui_passed: int,
        ui_failed: int,
        ui_skipped: int,
        result: str | None = None,
    ) -> None:
        passed = unit_passed + ui_passed
        failed = unit_failed + ui_failed
        skipped = unit_skipped + ui_skipped
        total = passed + failed + skipped
        overall = result if result is not None else ("Passed" if failed == 0 else "Failed")
        self.set_fake("test_summary.json", json.dumps({
            "result": overall,
            "totalTestCount": total,
            "passedTests": passed,
            "failedTests": failed,
            "skippedTests": skipped,
            "expectedFailures": 0,
            "testFailures": [] if failed == 0 else [{"testName": "testFail"}],
        }))

        def cases(p: int, f: int, s: int) -> list[dict[str, object]]:
            out: list[dict[str, object]] = []
            for i in range(p):
                out.append({"nodeType": "Test Case", "name": f"testPass{i}()", "result": "Passed"})
            for i in range(f):
                out.append({"nodeType": "Test Case", "name": f"testFail{i}()", "result": "Failed"})
            for i in range(s):
                out.append({"nodeType": "Test Case", "name": f"testSkip{i}()", "result": "Skipped"})
            return out

        self.set_fake("test_nodes.json", json.dumps({
            "testNodes": [{
                "nodeType": "Test Plan",
                "name": "Conn",
                "children": [
                    {
                        "nodeType": "Unit test bundle",
                        "name": "ConnTests",
                        "children": [{"nodeType": "Test Suite", "name": "All", "children": cases(unit_passed, unit_failed, unit_skipped)}],
                    },
                    {
                        "nodeType": "UI test bundle",
                        "name": "ConnUITests",
                        "children": [{"nodeType": "Test Suite", "name": "All", "children": cases(ui_passed, ui_failed, ui_skipped)}],
                    },
                ],
            }]
        }))

    def write_default_archives(
        self,
        *,
        project_yml: str = PROJECT_YML,
        include_designkit_pkg: bool = True,
        orbit_symlinks: dict[str, str] | None = None,
    ) -> None:
        orbit_files: dict[str, bytes | str] = {
            "conn/apps/ios/project.yml": project_yml,
            "conn/apps/ios/Conn/App.swift": "// app\n",
            "conn/apps/ios/ConnCore/Generated/conn_ffi.swift": "// bindings\n",
            "conn/apps/ios/ConnTests/Unit.swift": "// unit\n",
            "conn/apps/ios/ConnUITests/UI.swift": "// ui\n",
            "conn/apps/ios/scripts/ios-bindings.sh": (
                "#!/bin/bash\n"
                'echo "ios-bindings $*" >> "$FAKE_LOG"\n'
                'exit "$(cat "$FAKE_DIR/bindings_rc")"\n'
            ),
            "conn/apps/ios/scripts/build-core.sh": (
                "#!/bin/bash\n"
                'echo "build-core $*" >> "$FAKE_LOG"\n'
                'rc="$(cat "$FAKE_DIR/build_core_rc")"\n'
                'if [ "$rc" = "0" ]; then mkdir -p apps/ios/build/ConnCore.xcframework; fi\n'
                'exit "$rc"\n'
            ),
        }
        write_tar_gz(self.home / "polar-orbit.tar.gz", orbit_files, symlinks=orbit_symlinks)
        dk_files: dict[str, bytes | str] = {}
        if include_designkit_pkg:
            dk_files["DesignKit/Package.swift"] = "// swift-tools-version: 6.0\n"
        else:
            dk_files["DesignKit/README.txt"] = "missing package\n"
        write_tar_gz(self.home / "polar-design-kit.tar.gz", dk_files)

    def runtime(self, *, platform: str = "darwin") -> G.GuestRuntime:
        return G.GuestRuntime(
            platform=platform,
            home=self.home,
            xcodebuild_bin=self.bin_dir / "xcodebuild",
            xcrun_bin=self.bin_dir / "xcrun",
            ditto_bin=self.bin_dir / "ditto",
            sysctl_bin=self.bin_dir / "sysctl",
            hostname_bin=self.bin_dir / "hostname",
            bash_bin=Path("/bin/bash"),
            xcodegen_candidates=(self.bin_dir / "xcodegen",),
            extra_env={
                "FAKE_DIR": str(self.fake_dir),
                "FAKE_LOG": str(self.log_path),
            },
        )

    def read_log(self) -> str:
        return self.log_path.read_text(encoding="utf-8")

    def _write_exe(self, name: str, body: str) -> None:
        p = self.bin_dir / name
        p.write_text(f"#!{sys.executable}\n{body}\n", encoding="utf-8")
        os.chmod(p, 0o700)

    def _install_fakes(self) -> None:
        self._write_exe("sysctl", """
import os, pathlib, sys
f = pathlib.Path(os.environ["FAKE_DIR"])
if sys.argv[1:] == ["-n", "kern.hv_vmm_present"]:
    sys.stdout.write((f / "vmm_present").read_text())
    sys.exit(0)
sys.exit(1)
""")
        self._write_exe("hostname", """
import os, pathlib, sys
f = pathlib.Path(os.environ["FAKE_DIR"])
if sys.argv[1:] == ["-s"]:
    sys.stdout.write((f / "hostname").read_text())
    sys.exit(0)
sys.exit(1)
""")
        self._write_exe("xcodegen", """
import os, pathlib, sys
f = pathlib.Path(os.environ["FAKE_DIR"])
with open(os.environ["FAKE_LOG"], "a") as lg:
    lg.write("xcodegen " + " ".join(sys.argv[1:]) + "\\n")
rc = int((f / "xcodegen_rc").read_text().strip())
if rc == 0:
    spec = pathlib.Path(sys.argv[sys.argv.index("--spec") + 1])
    proj = spec.parent / "Conn.xcodeproj"
    proj.mkdir(exist_ok=True)
    dk = (f / "xcodegen_pbx_dk").read_text().strip()
    (proj / "project.pbxproj").write_text(f'relativePath = "{dk}";\\n')
sys.exit(rc)
""")
        self._write_exe("xcrun", """
import os, pathlib, sys
f = pathlib.Path(os.environ["FAKE_DIR"])
with open(os.environ["FAKE_LOG"], "a") as lg:
    lg.write("xcrun " + " ".join(sys.argv[1:]) + "\\n")
args = sys.argv[1:]
if args == ["simctl", "list", "runtimes", "--json"]:
    pre = (f / "runtimes_before_rescan.json").read_text()
    if pre and not (f / "rescan_done").exists():
        sys.stdout.write(pre)
    else:
        sys.stdout.write((f / "runtimes.json").read_text())
    sys.exit(0)
if args == ["simctl", "runtime", "rescan"]:
    rc = int((f / "rescan_rc").read_text().strip())
    if rc == 0:
        (f / "rescan_done").write_text("1")
    sys.exit(rc)
if args == ["simctl", "list", "devicetypes", "--json"]:
    sys.stdout.write((f / "devicetypes.json").read_text())
    sys.exit(0)
if args[:2] == ["simctl", "create"]:
    sys.stdout.write("SIM-UUID-1234-5678\\n")
    sys.exit(0)
if args[:2] == ["simctl", "shutdown"]:
    sys.exit(0)
if args[:2] == ["simctl", "delete"]:
    sys.exit(int((f / "sim_delete_rc").read_text().strip()))
if args[:4] == ["xcresulttool", "get", "test-results", "summary"]:
    sys.stdout.write((f / "test_summary.json").read_text())
    sys.exit(0)
if args[:4] == ["xcresulttool", "get", "test-results", "tests"]:
    sys.stdout.write((f / "test_nodes.json").read_text())
    sys.exit(0)
sys.exit(98)
""")
        self._write_exe("xcodebuild", """
import os, pathlib, plistlib, sys
f = pathlib.Path(os.environ["FAKE_DIR"])
with open(os.environ["FAKE_LOG"], "a") as lg:
    lg.write("xcodebuild " + " ".join(sys.argv[1:]) + "\\n")
args = sys.argv[1:]
ver = next((a.split("=", 1)[1] for a in args if a.startswith("MARKETING_VERSION=")), "0.1.0")
bld = next((a.split("=", 1)[1] for a in args if a.startswith("CURRENT_PROJECT_VERSION=")), "145")
if "test" in args:
    rc = int((f / "test_rc").read_text().strip())
    if rc == 0:
        res_path = pathlib.Path(args[args.index("-resultBundlePath") + 1])
        res_path.mkdir(parents=True, exist_ok=True)
    sys.exit(rc)
if "archive" in args:
    rc = int((f / "archive_rc").read_text().strip())
    if rc == 0:
        arch = pathlib.Path(args[args.index("-archivePath") + 1])
        app = arch / "Products" / "Applications" / "Conn.app"
        app.mkdir(parents=True, exist_ok=True)
        os.chmod(app, 0o755)
        info = {
            "CFBundleDisplayName": "Conn",
            "CFBundleExecutable": "Conn",
            "CFBundleIdentifier": "com.nckrtl.conn.ios",
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": ver,
            "CFBundleVersion": bld,
            "CFBundleSupportedPlatforms": ["iPhoneOS"],
            "DTPlatformName": "iphoneos",
            "UIDeviceFamily": [1],
        }
        ip = app / "Info.plist"
        ip.write_bytes(plistlib.dumps(info, fmt=plistlib.FMT_BINARY))
        os.chmod(ip, 0o644)
        exe = app / "Conn"
        exe.write_bytes((f / "archive_exe.bin").read_bytes())
        os.chmod(exe, 0o755)
        assets = app / "Assets.car"
        assets.write_bytes(b"assets")
        os.chmod(assets, 0o644)
        forb = (f / "archive_extra_forbidden").read_text().strip()
        if forb:
            fp = app / forb
            fp.mkdir(parents=True, exist_ok=True)
    sys.exit(rc)
sys.exit(98)
""")
        self._write_exe("ditto", """
import os, pathlib, stat, struct, sys, zlib
with open(os.environ["FAKE_LOG"], "a") as lg:
    lg.write("ditto " + " ".join(sys.argv[1:]) + "\\n")
args = sys.argv[1:]
src = pathlib.Path(args[-2])
dst = pathlib.Path(args[-1])
base = src.parent
entries = []
def walk(cur):
    st = os.lstat(cur)
    rel = cur.relative_to(base).as_posix()
    mode = st.st_mode & 0o7777
    if stat.S_ISDIR(st.st_mode):
        entries.append((rel + "/", 0o040000 | mode, b""))
        for child in sorted(os.listdir(cur)):
            walk(cur / child)
    else:
        entries.append((rel, 0o100000 | mode, cur.read_bytes()))
walk(src)
locals_buf, centrals_buf = [], []
offset = 0
for name, unix_mode, data in entries:
    nb = name.encode("utf-8")
    crc = zlib.crc32(data) & 0xFFFFFFFF
    loc = struct.pack("<IHHHHHIIIHH", 0x04034B50, 20, 0, 0, 0, 0, crc, len(data), len(data), len(nb), 0)
    cen = struct.pack("<IHHHHHHIIIHHHHHII", 0x02014B50, 0x031E, 20, 0, 0, 0, 0, crc, len(data), len(data), len(nb), 0, 0, 0, 0, unix_mode << 16, offset)
    locals_buf.extend((loc, nb, data))
    centrals_buf.extend((cen, nb))
    offset += len(loc) + len(nb) + len(data)
cd = b"".join(centrals_buf)
eocd = struct.pack("<IHHHHIIH", 0x06054B50, 0, 0, len(entries), len(entries), len(cd), offset, 0)
dst.write_bytes(b"".join(locals_buf) + cd + eocd)
""")


class TestIosGuestBuild(unittest.TestCase):
    def make_harness(self) -> GuestHarness:
        td = tempfile.TemporaryDirectory(prefix="conn-ios-guest-test-")
        self.addCleanup(td.cleanup)
        return GuestHarness(Path(td.name))

    def test_happy_path_builds_tests_offscreen_deletes_sim_and_produces_ios_release_compatible_zip(self) -> None:
        h = self.make_harness()
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            expected_marketing_version="0.1.0",
            output_report_name="polar-build-report.json",
            rt=h.runtime(),
        )
        self.assertEqual(code, 0, res)
        self.assertEqual(res["status"], "ok")
        self.assertTrue(res["simulator_deleted"])
        self.assertEqual(res["tests"]["bundles"]["ConnTests"]["passed"], 50)
        self.assertEqual(res["tests"]["bundles"]["ConnUITests"]["passed"], 4)
        self.assertTrue((h.home / "polar-build-report.json").is_file())

        # Produced unsigned ZIP must pass ios_release.py's strict host validators directly!
        zip_bytes = (h.home / "polar-unsigned.zip").read_bytes()
        members = R.parse_and_validate_zip(zip_bytes, allow_signed_artifacts=False)
        files = {m.path: m for m in members if m.kind == "file"}
        R.validate_info_plist(files["Conn.app/Info.plist"].data or b"", "0.1.0", "145")
        R.inspect_ios_arm64_macho(files["Conn.app/Conn"].data or b"", require_ios_platform=True)

        # Verify exact step order and simulator deletion without opening Simulator.app
        log = h.read_log()
        self.assertIn("xcodegen generate", log)
        self.assertIn("ios-bindings --check", log)
        self.assertIn("build-core", log)
        self.assertIn("simctl create", log)
        self.assertIn("xcodebuild test", log)
        self.assertIn("simctl delete SIM-UUID-1234-5678", log)
        self.assertIn("CODE_SIGNING_ALLOWED=NO", log)
        self.assertIn("generic/platform=iOS", log)
        self.assertNotIn("open -a Simulator", log)

    def test_refuses_physical_nick_host_and_non_vm(self) -> None:
        h = self.make_harness()
        h.set_fake("vmm_present", "0\n")
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=h.runtime(),
        )
        self.assertEqual(code, 1)
        self.assertEqual(res["error_code"], "host_refused")

        h.set_fake("vmm_present", "1\n")
        h.set_fake("hostname", "nick\n")
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=h.runtime(),
        )
        self.assertEqual(code, 1)
        self.assertEqual(res["error_code"], "host_refused")

    def test_simulator_is_deleted_even_when_tests_fail_or_skip_unit_tests(self) -> None:
        h = self.make_harness()
        h.set_fake("test_rc", "65")
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=h.runtime(),
        )
        self.assertEqual(code, 1)
        self.assertEqual(res["error_code"], "tests_failed")
        self.assertIn("simctl delete SIM-UUID-1234-5678", h.read_log())
        self.assertFalse((h.home / "polar-unsigned.zip").exists())

        # Unit test skip in ConnTests -> refused (and simulator deleted)
        h.reset_fakes()
        h.log_path.write_text("", encoding="utf-8")
        h.set_test_results(unit_passed=49, unit_failed=0, unit_skipped=1, ui_passed=4, ui_failed=0, ui_skipped=0)
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=h.runtime(),
        )
        self.assertEqual(code, 1)
        self.assertEqual(res["error_code"], "tests_failed")
        self.assertIn("simctl delete SIM-UUID-1234-5678", h.read_log())

        # Zero passed UI tests in ConnUITests -> refused
        h.reset_fakes()
        h.set_test_results(unit_passed=50, unit_failed=0, unit_skipped=0, ui_passed=0, ui_failed=0, ui_skipped=12)
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=h.runtime(),
        )
        self.assertEqual(code, 1)
        self.assertEqual(res["error_code"], "tests_failed")

    def test_rejects_path_swaps_tar_escapes_missing_designkit_and_signed_or_sim_archive(self) -> None:
        h = self.make_harness()

        # Path traversal in CLI arg
        code, res = G.execute_guest_build(
            orbit_archive_name="../escape.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=h.runtime(),
        )
        self.assertEqual(code, 1)
        self.assertEqual(res["error_code"], "unsafe_path")

        # Escaping symlink inside tar.gz
        h.write_default_archives(orbit_symlinks={"conn/apps/ios/evil": "../../../../../etc/passwd"})
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=h.runtime(),
        )
        self.assertEqual(code, 1)
        self.assertEqual(res["error_code"], "archive_unsafe")

        # Missing sibling DesignKit/Package.swift
        h.write_default_archives(include_designkit_pkg=False)
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=h.runtime(),
        )
        self.assertEqual(code, 1)
        self.assertEqual(res["error_code"], "designkit_missing")

        # Archived Conn.app containing forbidden _CodeSignature
        h.write_default_archives()
        h.set_fake("archive_extra_forbidden", "_CodeSignature")
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=h.runtime(),
        )
        self.assertEqual(code, 1)
        self.assertEqual(res["error_code"], "release_build_invalid")

        # Archived Conn.app with simulator Mach-O
        h.reset_fakes()
        sim_macho, _ = T.build_ios_macho(platform=R.PLATFORM_IOSSIMULATOR)
        h.set_fake("archive_exe.bin", sim_macho)
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=h.runtime(),
        )
        self.assertEqual(code, 1)
        self.assertEqual(res["error_code"], "release_build_invalid")

    def test_guest_script_is_python_3_9_compatible(self) -> None:
        src = (Path(__file__).resolve().parent / "ios_guest_build.py").read_text(encoding="utf-8")
        tree = ast.parse(src, feature_version=(3, 9))
        # Ensure zero PEP 604 `X | Y` union expressions remain anywhere in guest script annotations
        for node in ast.walk(tree):
            self.assertFalse(isinstance(node, ast.BinOp) and isinstance(node.op, ast.BitOr))

    def test_accepts_validated_homebrew_cellar_xcodegen_symlink_and_rejects_arbitrary_links(self) -> None:
        h = self.make_harness()
        brew = h.root / "homebrew"
        cellar_bin = brew / "Cellar" / "xcodegen" / "2.49.1" / "bin"
        brew_bin = brew / "bin"
        cellar_bin.mkdir(mode=0o755, parents=True)
        brew_bin.mkdir(mode=0o755, parents=True)
        real_xg = cellar_bin / "xcodegen"
        shutil.copyfile(h.bin_dir / "xcodegen", real_xg)
        os.chmod(real_xg, 0o755)
        link_xg = brew_bin / "xcodegen"
        link_xg.symlink_to("../Cellar/xcodegen/2.49.1/bin/xcodegen")

        rt_brew = G.GuestRuntime(
            platform="darwin",
            home=h.home,
            xcodebuild_bin=h.bin_dir / "xcodebuild",
            xcrun_bin=h.bin_dir / "xcrun",
            ditto_bin=h.bin_dir / "ditto",
            sysctl_bin=h.bin_dir / "sysctl",
            hostname_bin=h.bin_dir / "hostname",
            bash_bin=Path("/bin/bash"),
            xcodegen_candidates=(link_xg,),
            extra_env={"FAKE_DIR": str(h.fake_dir), "FAKE_LOG": str(h.log_path)},
        )
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=rt_brew,
        )
        self.assertEqual(code, 0, res)

        # Arbitrary symlink escaping Homebrew prefix -> refused (`tool_unsafe`)
        evil_bin = h.root / "evil-xcodegen"
        shutil.copyfile(real_xg, evil_bin)
        os.chmod(evil_bin, 0o755)
        link_xg.unlink()
        link_xg.symlink_to(evil_bin)
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=rt_brew,
        )
        self.assertEqual(code, 1)
        self.assertEqual(res["error_code"], "tool_unsafe")

        # Symlink to wrong formula under Cellar -> refused (`tool_unsafe`)
        other_bin = brew / "Cellar" / "other" / "1.0" / "bin"
        other_bin.mkdir(mode=0o755, parents=True)
        shutil.copyfile(real_xg, other_bin / "xcodegen")
        os.chmod(other_bin / "xcodegen", 0o755)
        link_xg.unlink()
        link_xg.symlink_to("../Cellar/other/1.0/bin/xcodegen")
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=rt_brew,
        )
        self.assertEqual(code, 1)
        self.assertEqual(res["error_code"], "tool_unsafe")

        # Group/world-writable Cellar binary -> refused (`tool_unsafe`)
        link_xg.unlink()
        link_xg.symlink_to("../Cellar/xcodegen/2.49.1/bin/xcodegen")
        os.chmod(real_xg, 0o777)
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=rt_brew,
        )
        self.assertEqual(code, 1)
        self.assertEqual(res["error_code"], "tool_unsafe")

    def test_guest_simctl_runtime_rescan_recovers_once_and_fails_closed_when_still_absent(self) -> None:
        h = self.make_harness()
        # First list runtimes returns empty (fresh VM clone); single rescan makes runtime visible
        h.set_fake("runtimes_before_rescan.json", json.dumps({"runtimes": []}))
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=h.runtime(),
        )
        self.assertEqual(code, 0, res)
        self.assertTrue(res["simulator_runtime_rescanned"])
        self.assertEqual(h.read_log().count("xcrun simctl runtime rescan"), 1)

        # Still empty after rescan -> fail closed (`simulator_unavailable`), never loops
        h.reset_fakes()
        h.log_path.write_text("", encoding="utf-8")
        (h.fake_dir / "rescan_done").unlink(missing_ok=True)
        h.set_fake("runtimes_before_rescan.json", json.dumps({"runtimes": []}))
        h.set_fake("runtimes.json", json.dumps({"runtimes": []}))
        code, res = G.execute_guest_build(
            orbit_archive_name="polar-orbit.tar.gz",
            designkit_archive_name="polar-design-kit.tar.gz",
            build_number="145",
            output_zip_name="polar-unsigned.zip",
            work_dir_name="polar-work-145",
            rt=h.runtime(),
        )
        self.assertEqual(code, 1)
        self.assertEqual(res["error_code"], "simulator_unavailable")
        self.assertEqual(h.read_log().count("xcrun simctl runtime rescan"), 1)

    def test_homebrew_0775_cellar_permissions_and_group_ownership(self) -> None:
        h = self.make_harness()
        brew = h.root / "homebrew"
        cellar_dir = brew / "Cellar"
        formula_dir = cellar_dir / "xcodegen"
        ver_dir = formula_dir / "2.49.1"
        cellar_bin = ver_dir / "bin"
        brew_bin = brew / "bin"
        cellar_bin.mkdir(mode=0o755, parents=True)
        brew_bin.mkdir(mode=0o755, parents=True)
        real_xg = cellar_bin / "xcodegen"
        shutil.copyfile(h.bin_dir / "xcodegen", real_xg)
        os.chmod(real_xg, 0o755)
        link_xg = brew_bin / "xcodegen"
        link_xg.symlink_to("../Cellar/xcodegen/2.49.1/bin/xcodegen")

        real_lstat = os.lstat

        def make_patched_lstat(overrides: dict[Path, tuple[int, int, int]]):
            inode_overrides = {
                (st.st_dev, st.st_ino): spec
                for p, spec in overrides.items()
                for st in (real_lstat(p),)
            }

            def fake_lstat(path: os.PathLike[str] | str) -> os.stat_result:
                st = real_lstat(path)
                key = (st.st_dev, st.st_ino)
                if key in inode_overrides:
                    mode_bits, uid, gid = inode_overrides[key]
                    vals = list(st)
                    vals[stat.ST_MODE] = stat.S_IFMT(st.st_mode) | mode_bits
                    vals[stat.ST_UID] = uid
                    vals[stat.ST_GID] = gid
                    return os.stat_result(vals)
                return st

            return fake_lstat

        cur_uid = os.geteuid()

        # 1. Standard macOS Homebrew 0775 Cellar owned by current UID + gid 80 (admin) -> accepted
        with mock.patch.object(G.os, "lstat", side_effect=make_patched_lstat({cellar_dir: (0o775, cur_uid, 80)})):
            self.assertEqual(G._validate_xcodegen_candidate(link_xg), real_xg.resolve())

        # 2. 0775 Cellar owned by root (uid 0) + named wheel/admin group -> accepted
        for group_name in ("admin", "wheel"):
            with (
                mock.patch.object(G.os, "lstat", side_effect=make_patched_lstat({cellar_dir: (0o775, 0, 9999)})),
                mock.patch.object(G.grp, "getgrgid", return_value=types.SimpleNamespace(gr_name=group_name)),
            ):
                self.assertEqual(G._validate_xcodegen_candidate(link_xg), real_xg.resolve())

        # 3. 0775 Cellar with untrusted group -> refused (`tool_unsafe`)
        with (
            mock.patch.object(G.os, "lstat", side_effect=make_patched_lstat({cellar_dir: (0o775, cur_uid, 20)})),
            mock.patch.object(G.grp, "getgrgid", return_value=types.SimpleNamespace(gr_name="staff")),
        ):
            with self.assertRaises(G.GuestBuildError) as ctx:
                G._validate_xcodegen_candidate(link_xg)
            self.assertEqual(ctx.exception.code, "tool_unsafe")

        # 4. 0775 Cellar with unknown gid (KeyError from grp.getgrgid) -> refused (`tool_unsafe`)
        with (
            mock.patch.object(G.os, "lstat", side_effect=make_patched_lstat({cellar_dir: (0o775, cur_uid, 42424)})),
            mock.patch.object(G.grp, "getgrgid", side_effect=KeyError(42424)),
        ):
            with self.assertRaises(G.GuestBuildError) as ctx:
                G._validate_xcodegen_candidate(link_xg)
            self.assertEqual(ctx.exception.code, "tool_unsafe")

        # 5. 0775 Cellar owned by another non-root UID even with gid 80 -> refused (`tool_unsafe`)
        other_uid = cur_uid + 1000
        with mock.patch.object(G.os, "lstat", side_effect=make_patched_lstat({cellar_dir: (0o775, other_uid, 80)})):
            with self.assertRaises(G.GuestBuildError) as ctx:
                G._validate_xcodegen_candidate(link_xg)
            self.assertEqual(ctx.exception.code, "tool_unsafe")

        # 6. World-writable 0777 Cellar even with current UID + gid 80 -> refused (`tool_unsafe`)
        with mock.patch.object(G.os, "lstat", side_effect=make_patched_lstat({cellar_dir: (0o777, cur_uid, 80)})):
            with self.assertRaises(G.GuestBuildError) as ctx:
                G._validate_xcodegen_candidate(link_xg)
            self.assertEqual(ctx.exception.code, "tool_unsafe")

        # 7. Group-writable 0775 on xcodegen/<ver>/bin leaf dir or binary itself -> still refused (`tool_unsafe`)
        for forbidden_path in (formula_dir, ver_dir, cellar_bin, real_xg):
            with mock.patch.object(
                G.os,
                "lstat",
                side_effect=make_patched_lstat({
                    cellar_dir: (0o775, cur_uid, 80),
                    forbidden_path: (0o775, cur_uid, 80),
                }),
            ):
                with self.assertRaises(G.GuestBuildError) as ctx:
                    G._validate_xcodegen_candidate(link_xg)
                self.assertEqual(ctx.exception.code, "tool_unsafe", f"must reject 0775 on {forbidden_path}")

    def test_simulator_target_prefers_canonical_runtime_and_intersects_supported_device_types(self) -> None:
        h = self.make_harness()
        tmpdir = h.root / "sim-tmp"
        tmpdir.mkdir(mode=0o700)

        h.set_fake("devicetypes.json", json.dumps({
            "devicetypes": [
                {
                    "identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-18-Pro",
                    "name": "iPhone 18 Pro",
                    "productFamily": "iPhone",
                },
                {
                    "identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-18-Pro-Max",
                    "name": "iPhone 18 Pro Max",
                    "productFamily": "iPhone",
                },
                {
                    "identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-Duo",
                    "name": "iPhone Duo",
                    "productFamily": "iPhone",
                },
                {
                    "identifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Pro-13-inch",
                    "name": "iPad Pro 13-inch",
                    "productFamily": "iPad",
                },
            ]
        }))

        # 1. Dual 27.2 runtimes where specialized iOS-27-2-iPhone19-4 appears BEFORE canonical iOS-27-2
        h.set_fake("runtimes.json", json.dumps({
            "runtimes": [
                {
                    "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-27-2-iPhone19-4",
                    "platform": "iOS",
                    "version": "27.2",
                    "isAvailable": True,
                    "supportedDeviceTypes": [
                        {
                            "identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-Duo",
                            "name": "iPhone Duo",
                            "productFamily": "iPhone",
                        },
                    ],
                },
                {
                    "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-27-2",
                    "platform": "iOS",
                    "version": "27.2",
                    "isAvailable": True,
                    "supportedDeviceTypes": [
                        {
                            "identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-18-Pro",
                            "name": "iPhone 18 Pro",
                            "productFamily": "iPhone",
                        },
                        {
                            "identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-18-Pro-Max",
                            "name": "iPhone 18 Pro Max",
                            "productFamily": "iPhone",
                        },
                        {
                            "identifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Pro-13-inch",
                            "name": "iPad Pro 13-inch",
                            "productFamily": "iPad",
                        },
                    ],
                },
            ]
        }))
        dev_type, runtime_id, rescanned = G.select_simulator_target("27.0", h.runtime(), tmpdir)
        self.assertEqual(dev_type, "com.apple.CoreSimulator.SimDeviceType.iPhone-18-Pro")
        self.assertEqual(runtime_id, "com.apple.CoreSimulator.SimRuntime.iOS-27-2")
        self.assertFalse(rescanned)

        # 2. Only specialized runtime supporting iPhone-Duo -> pairs with iPhone-Duo, never incompatible iPhone-18-Pro
        h.set_fake("runtimes.json", json.dumps({
            "runtimes": [
                {
                    "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-27-2-iPhone19-4",
                    "platform": "iOS",
                    "version": "27.2",
                    "isAvailable": True,
                    "supportedDeviceTypes": [
                        {
                            "identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-Duo",
                            "name": "iPhone Duo",
                            "productFamily": "iPhone",
                        },
                    ],
                },
            ]
        }))
        dev_type, runtime_id, rescanned = G.select_simulator_target("27.0", h.runtime(), tmpdir)
        self.assertEqual(dev_type, "com.apple.CoreSimulator.SimDeviceType.iPhone-Duo")
        self.assertEqual(runtime_id, "com.apple.CoreSimulator.SimRuntime.iOS-27-2-iPhone19-4")
        self.assertFalse(rescanned)

        # 3. Runtime supporting only iPads is skipped in favor of a runtime supporting iPhones
        h.set_fake("runtimes.json", json.dumps({
            "runtimes": [
                {
                    "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-27-3",
                    "platform": "iOS",
                    "version": "27.3",
                    "isAvailable": True,
                    "supportedDeviceTypes": [
                        {
                            "identifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Pro-13-inch",
                            "name": "iPad Pro 13-inch",
                            "productFamily": "iPad",
                        },
                    ],
                },
                {
                    "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-27-2",
                    "platform": "iOS",
                    "version": "27.2",
                    "isAvailable": True,
                    "supportedDeviceTypes": [
                        {
                            "identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-18-Pro",
                            "name": "iPhone 18 Pro",
                            "productFamily": "iPhone",
                        },
                    ],
                },
            ]
        }))
        dev_type, runtime_id, rescanned = G.select_simulator_target("27.0", h.runtime(), tmpdir)
        self.assertEqual(dev_type, "com.apple.CoreSimulator.SimDeviceType.iPhone-18-Pro")
        self.assertEqual(runtime_id, "com.apple.CoreSimulator.SimRuntime.iOS-27-2")
        self.assertFalse(rescanned)

        # 4. Runtime with zero compatible iPhones fails closed with simulator_unavailable
        h.set_fake("runtimes.json", json.dumps({
            "runtimes": [
                {
                    "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-27-3",
                    "platform": "iOS",
                    "version": "27.3",
                    "isAvailable": True,
                    "supportedDeviceTypes": [
                        {
                            "identifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Pro-13-inch",
                            "name": "iPad Pro 13-inch",
                            "productFamily": "iPad",
                        },
                    ],
                },
            ]
        }))
        with self.assertRaises(G.GuestBuildError) as ctx:
            G.select_simulator_target("27.0", h.runtime(), tmpdir)
        self.assertEqual(ctx.exception.code, "simulator_unavailable")


if __name__ == "__main__":
    unittest.main()

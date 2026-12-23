#!/usr/bin/env python3
"""Offline tests for CEF-only mini_sign_chromium_runtime.py (Python 3.9.6+, python3 -I).

Covers:
1. Python 3.9 AST/stdlib compatibility and standalone `python3 -I` invocation with zero repo
   checkout (verifying no caller-supplied identity/target/entitlements/app-zip/commit flags).
2. Exact compiled-in constant parity with conn-web sources, tight CEF-only bounds (256 MiB ZIP,
   512 MiB extracted), and pinned redistribution notices (LICENSE.txt, CREDITS.html, README.txt).
3. Full offline end-to-end 4-target inside-out signing (3 dylibs + shallow framework),
   pre-1980 tarball timestamp normalization, fresh re-extraction verification, zero entitlements
   on all 4 targets, and original-vs-stripped thin arm64 MH_DYLIB equivalence.
4. Realistic failure injection proving fail-closed behavior with zero output written.
"""

from __future__ import annotations

import ast
import io
import json
import os
from pathlib import Path
import platform
import plistlib
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile

SCRIPTS_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS_DIR))

import chromium_runtime as cr  # noqa: E402
import mini_sign_chromium_runtime as ms  # noqa: E402
import test_chromium_runtime as tcr  # noqa: E402

TEST_TEAM_ID = "TEAMID1234"
SAMPLE_IDENTITY_SHA1 = "A1B2C3D4E5F60718293A4B5C6D7E8F9012345678"


def _write_stub_tools(
    work: Path,
    state_file: Path,
    pkg_root_name: str,
    fault_config: dict | None = None,
) -> tuple[Path, Path, Path]:
    bin_dir = work / "stub-tools"
    bin_dir.mkdir(exist_ok=True)
    cfg_file = work / "fault-config.json"
    cfg_file.write_text(json.dumps(fault_config or {}), encoding="utf-8")

    # 1. Stub security
    sec_path = bin_dir / "security"
    sec_path.write_text(
        f"""#!{sys.executable}
import json, sys
from pathlib import Path
cfg = json.loads(Path({str(cfg_file)!r}).read_text())
mode = cfg.get("security_mode", "ok")
if mode == "fail":
    sys.stderr.write("security: keychain error\\n")
    raise SystemExit(1)
if mode == "empty":
    print("     0 valid identities found")
    raise SystemExit(0)
if mode == "revoked":
    print('  1) {SAMPLE_IDENTITY_SHA1} "Developer ID Application: Example Corp ({TEST_TEAM_ID})" (CSSMERR_TP_CERT_REVOKED)')
    raise SystemExit(0)
if mode == "ambiguous":
    print('  1) {SAMPLE_IDENTITY_SHA1} "Developer ID Application: Example Corp ({TEST_TEAM_ID})"')
    print('  2) B1B2C3D4E5F60718293A4B5C6D7E8F9012345678 "Developer ID Application: Example Corp ({TEST_TEAM_ID})"')
    raise SystemExit(0)
print('  1) {SAMPLE_IDENTITY_SHA1} "Developer ID Application: Example Corp ({TEST_TEAM_ID})"')
print("     1 valid identities found")
""",
        encoding="utf-8",
    )
    os.chmod(sec_path, 0o755)

    # 2. Stub ditto (rejects pre-1980 mtimes on disk before zipping!)
    ditto_path = bin_dir / "ditto"
    ditto_path.write_text(
        f"""#!{sys.executable}
import json, os, stat, sys, zipfile
from pathlib import Path

cfg = json.loads(Path({str(cfg_file)!r}).read_text())
args = sys.argv[1:]
if "-c" in args:
    src = Path(args[-2])
    dst = Path(args[-1])
    base = src.parent
    min_epoch = 315532800  # 1980-01-01T00:00:00Z

    def add_entry(zf, path):
        st = os.lstat(path)
        if st.st_mtime < min_epoch:
            raise SystemExit(f"stub ditto: pre-1980 mtime {{st.st_mtime}} on {{path}}")
        rel = path.relative_to(base).as_posix()
        if stat.S_ISDIR(st.st_mode):
            zi = zipfile.ZipInfo(rel + "/", date_time=(2026, 1, 1, 0, 0, 0))
            zi.create_system = 3
            zi.compress_type = zipfile.ZIP_STORED
            zi.external_attr = (st.st_mode & 0xFFFF) << 16
            zf.writestr(zi, b"")
        elif stat.S_ISREG(st.st_mode):
            zi = zipfile.ZipInfo(rel, date_time=(2026, 1, 1, 0, 0, 0))
            zi.create_system = 3
            zi.compress_type = zipfile.ZIP_DEFLATED
            zi.external_attr = (st.st_mode & 0xFFFF) << 16
            zf.writestr(zi, path.read_bytes())
        else:
            raise SystemExit(f"stub ditto: unsupported file type {{path}}")

    with zipfile.ZipFile(dst, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        add_entry(zf, src)
        for cur_root, dirs, files in os.walk(src, followlinks=False):
            dirs.sort()
            files.sort()
            cp = Path(cur_root)
            for d in dirs:
                add_entry(zf, cp / d)
            for f in files:
                add_entry(zf, cp / f)
    raise SystemExit(0)

if "-x" in args:
    src_zip = Path(args[-2])
    dst_dir = Path(args[-1])
    with zipfile.ZipFile(src_zip, "r") as zf:
        for info in zf.infolist():
            mode = (info.external_attr >> 16) & 0o777
            out = dst_dir / info.filename
            if info.filename.endswith("/"):
                out.mkdir(parents=True, exist_ok=True)
                os.chmod(out, mode or 0o755)
            else:
                out.parent.mkdir(parents=True, exist_ok=True)
                out.write_bytes(zf.read(info))
                os.chmod(out, mode or 0o644)
    if cfg.get("corrupt_reextract"):
        p = dst_dir / {pkg_root_name!r} / "notices/LICENSE.txt"
        p.write_bytes(b"swapped-during-extract")
    raise SystemExit(0)

raise SystemExit(2)
""",
        encoding="utf-8",
    )
    os.chmod(ditto_path, 0o755)

    # 3. Stub codesign (real Mach-O LC_CODE_SIGNATURE attach/strip + fault injection)
    codesign_path = bin_dir / "codesign"
    codesign_path.write_text(
        f"""#!{sys.executable}
import json, os, sys
from pathlib import Path
sys.path.insert(0, {str(SCRIPTS_DIR)!r})
import chromium_runtime as cr
import mini_sign_chromium_runtime as ms
import test_chromium_runtime as tcr

cfg = json.loads(Path({str(cfg_file)!r}).read_text())
state_p = Path({str(state_file)!r})
state = json.loads(state_p.read_text()) if state_p.exists() else {{"sign_calls": [], "records": {{}}}}
args = sys.argv[1:]
marker = {f"{pkg_root_name}/"!r}

def save():
    state_p.write_text(json.dumps(state, indent=2))

def macho_for_target(target: Path) -> Path:
    if target.is_file():
        return target
    if target.name.endswith(".framework"):
        return target / "Chromium Embedded Framework"
    raise SystemExit(f"stub codesign: unknown target {{target}}")

def key_for_target(target: Path) -> str:
    s = target.as_posix()
    return s[s.index(marker) + len(marker):] if marker in s else target.name

if "--remove-signature" in args:
    p = Path(args[-1])
    data = p.read_bytes()
    parsed = ms.parse_thin_arm64_macho(data)
    if parsed is None or parsed["code_signature"] is None:
        raise SystemExit(1)
    stripped, _ = cr._strip_embedded_signature(data)
    p.write_bytes(stripped)
    raise SystemExit(0)

if "--sign" in args:
    target = Path(args[-1])
    ident = args[args.index("--identifier") + 1]
    req_raw = args[args.index("--requirements") + 1]
    req = req_raw[len("=designated => "):] if req_raw.startswith("=designated => ") else req_raw
    if "--entitlements" in args:
        sys.stderr.write("stub codesign: CEF-only signer must never pass --entitlements\\n")
        raise SystemExit(2)
    if cfg.get("session_denied"):
        sys.stderr.write("errSecInteractionNotAllowed: User interaction is not allowed.\\n")
        raise SystemExit(1)

    state["sign_calls"].append({{"rel": key_for_target(target), "identifier": ident}})

    mpath = macho_for_target(target)
    signed_bytes = tcr.simulate_codesign_macho(mpath.read_bytes(), f"devid-{{ident}}".encode())
    if cfg.get("tamper_macho_id") == ident:
        ba = bytearray(signed_bytes)
        ba[512] ^= 0xFF
        signed_bytes = bytes(ba)
    mpath.write_bytes(signed_bytes)
    os.chmod(mpath, 0o755)

    if target.is_dir() and target.name.endswith(".framework"):
        cs_dir = target / "_CodeSignature"
        cs_dir.mkdir(parents=True, exist_ok=True)
        (cs_dir / "CodeResources").write_bytes(f"<plist>{{ident}}</plist>".encode())
        os.chmod(cs_dir / "CodeResources", 0o644)

    if cfg.get("mutate_notice_during_sign") and ident == "org.cef.framework":
        (target.parent / "notices/LICENSE.txt").write_bytes(b"tampered-notice")

    rec = {{
        "identifier": ident,
        "team": "{TEST_TEAM_ID}",
        "adhoc": False,
        "runtime": True,
        "timestamp": "15 Dec 2026 at 22:45:00",
        "authorities": [
            "Developer ID Application: Example Corp ({TEST_TEAM_ID})",
            "Developer ID Certification Authority",
            "Apple Root CA",
        ],
        "requirement": req,
        "entitlements_xml": "",
    }}
    fault_id = cfg.get("fault_target_id")
    if fault_id is None or fault_id == ident:
        if cfg.get("fault_adhoc"):
            rec["adhoc"] = True
        if cfg.get("fault_team"):
            rec["team"] = cfg["fault_team"]
        if cfg.get("fault_no_runtime"):
            rec["runtime"] = False
        if cfg.get("fault_no_timestamp"):
            rec["timestamp"] = "none"
        if cfg.get("fault_bad_chain"):
            rec["authorities"] = ["Self Signed Cert"]
        if cfg.get("fault_bad_req"):
            rec["requirement"] = 'identifier "wrong.id"'
        if cfg.get("fault_entitlements_xml") is not None:
            rec["entitlements_xml"] = cfg["fault_entitlements_xml"]

    state["records"][key_for_target(target)] = rec
    save()
    raise SystemExit(0)

if "--verify" in args:
    target = Path(args[-1])
    k = key_for_target(target)
    if k not in state["records"] or cfg.get("verify_fail_id") == state["records"][k]["identifier"]:
        sys.stderr.write("codesign verify failed\\n")
        raise SystemExit(1)
    raise SystemExit(0)

if "-dvvv" in args:
    target = Path(args[-1])
    rec = state["records"][key_for_target(target)]
    lines = [f"Identifier={{rec['identifier']}}"]
    if rec["adhoc"]:
        lines.append("Signature=adhoc")
    lines.append("CodeDirectory v=20500 size=512 flags=0x10000(runtime)" if rec["runtime"] else "CodeDirectory v=20500 size=512 flags=0x0(none)")
    for a in rec["authorities"]:
        lines.append(f"Authority={{a}}")
    lines.append(f"Timestamp={{rec['timestamp']}}")
    lines.append(f"TeamIdentifier={{rec['team']}}")
    sys.stderr.write("\\n".join(lines) + "\\n")
    raise SystemExit(0)

if "-r" in args:
    target = Path(args[-1])
    rec = state["records"][key_for_target(target)]
    print(f"designated => {{rec['requirement']}}")
    raise SystemExit(0)

if "--entitlements" in args:
    target = Path(args[-1])
    rec = state["records"][key_for_target(target)]
    sys.stdout.write(rec["entitlements_xml"])
    raise SystemExit(0)

raise SystemExit(2)
""",
        encoding="utf-8",
    )
    os.chmod(codesign_path, 0o755)
    return sec_path, codesign_path, ditto_path


def _build_offline_cef_policy_and_tar(
    work: Path,
    *,
    pre_1980_mtimes: bool = True,
    omit_notice: str | None = None,
    max_runtime_extracted_bytes: int = ms.MAX_RUNTIME_EXTRACTED_BYTES,
) -> tuple[ms._PinnedPolicy, Path]:
    cef_ver = "156.0.26+gmini0+chromium-156.0.8078.88"
    pkg_root = f"conn-cef-{cef_ver}-macosarm64"
    top_dir = f"cef_binary_{cef_ver}_macosarm64_minimal"
    fw_root = f"{top_dir}/Release/{ms.FRAMEWORK_NAME}"

    fw_main = tcr.make_thin_arm64_macho(ms.MH_DYLIB, b"mini-fw-main", with_signature=b"adhoc-main")
    fw_sb = tcr.make_thin_arm64_macho(ms.MH_DYLIB, b"mini-fw-sb", with_signature=b"adhoc-sb")
    fw_sw = tcr.make_thin_arm64_macho(ms.MH_DYLIB, b"mini-fw-sw", with_signature=b"adhoc-sw")
    fw_vk = tcr.make_thin_arm64_macho(ms.MH_DYLIB, b"mini-fw-vk", with_signature=b"adhoc-vk")

    fw_plist_bytes = plistlib.dumps(ms.FRAMEWORK_INFO_PLIST_EXPECTED, fmt=plistlib.FMT_XML, sort_keys=True)
    fw_files = {
        "Chromium Embedded Framework": (0o755, fw_main),
        "Libraries/libcef_sandbox.dylib": (0o755, fw_sb),
        "Libraries/libvk_swiftshader.dylib": (0o755, fw_sw),
        "Libraries/libvulkan.dylib": (0o755, fw_vk),
        "Libraries/vk_swiftshader_icd.json": (0o644, b'{"file_format_version":"1.0.0"}'),
        "Resources/Info.plist": (0o644, fw_plist_bytes),
        "Resources/chrome_100_percent.pak": (0o644, b"pak100"),
        "Resources/chrome_200_percent.pak": (0o644, b"pak200"),
        "Resources/gpu_shader_cache.bin": (0o644, b"shader"),
        "Resources/icudtl.dat": (0o644, b"icudtl"),
        "Resources/resources.pak": (0o644, b"res"),
        "Resources/v8_context_snapshot.arm64.bin": (0o644, b"v8snap"),
        "Resources/en.lproj/locale.pak": (0o644, b"en-locale"),
    }
    fw_dirs = ["Libraries", "Resources", "Resources/en.lproj"]
    notices = {
        "LICENSE.txt": b"// BSD 3-Clause CEF License\n",
        "CREDITS.html": b"<!doctype html><title>Chromium Credits</title>\n",
        "README.txt": b"CEF Minimal Binary Distribution README\n",
    }

    tar_path = work / f"{top_dir}.tar.bz2"
    mtime_val = 0 if pre_1980_mtimes else ms.CANONICAL_MTIME
    with tarfile.open(tar_path, "w:bz2") as tf:
        def add_dir(p: str) -> None:
            ti = tarfile.TarInfo(p)
            ti.type = tarfile.DIRTYPE
            ti.mode = 0o755
            ti.mtime = mtime_val
            tf.addfile(ti)

        def add_file(p: str, mode: int, data: bytes) -> None:
            ti = tarfile.TarInfo(p)
            ti.type = tarfile.REGTYPE
            ti.mode = mode
            ti.size = len(data)
            ti.mtime = mtime_val
            tf.addfile(ti, io.BytesIO(data))

        add_dir(top_dir)
        for nname, ndata in notices.items():
            if nname == omit_notice:
                continue
            add_file(f"{top_dir}/{nname}", 0o644, ndata)
        add_dir(f"{top_dir}/Release")
        add_dir(fw_root)
        for d in fw_dirs:
            add_dir(f"{fw_root}/{d}")
        for rel, (mode, data) in sorted(fw_files.items()):
            add_file(f"{fw_root}/{rel}", mode, data)

    tar_bytes, tar_sha1, tar_sha256 = ms.sha1_and_sha256_file(tar_path)
    policy = ms._PinnedPolicy(
        cef_version=cef_ver,
        package_root_name=pkg_root,
        cef_archive_top_dir=top_dir,
        cef_archive_bytes=tar_bytes,
        cef_archive_sha1=tar_sha1,
        cef_archive_sha256=tar_sha256,
        fw_entry_count=1 + len(fw_dirs) + len(fw_files),
        fw_dir_count=1 + len(fw_dirs),
        fw_file_count=len(fw_files),
        fw_symlink_count=0,
        fw_extracted_bytes=sum(len(d) for _, d in fw_files.values()),
        min_runtime_zip_bytes=22,
        max_runtime_zip_bytes=ms.MAX_RUNTIME_ZIP_BYTES,
        max_runtime_extracted_bytes=max_runtime_extracted_bytes,
        framework_dylibs=(
            ms.FrameworkDylibSpec("Libraries/libcef_sandbox.dylib", "org.cef.framework.libcef_sandbox", len(fw_sb), ms.sha256_bytes(fw_sb)),
            ms.FrameworkDylibSpec("Libraries/libvk_swiftshader.dylib", "org.cef.framework.libvk_swiftshader", len(fw_sw), ms.sha256_bytes(fw_sw)),
            ms.FrameworkDylibSpec("Libraries/libvulkan.dylib", "org.cef.framework.libvulkan", len(fw_vk), ms.sha256_bytes(fw_vk)),
            ms.FrameworkDylibSpec("Chromium Embedded Framework", "org.cef.framework", len(fw_main), ms.sha256_bytes(fw_main)),
        ),
        redistribution_notices=tuple(
            ms.RedistributionNoticeSpec(nname, f"notices/{nname}", len(ndata), ms.sha256_bytes(ndata))
            for nname, ndata in notices.items()
        ),
    )
    return policy, tar_path


class TestPython39AndIsolatedEmbeddability(unittest.TestCase):
    def test_python_39_ast_and_stdlib_only(self) -> None:
        for script_name in ("mini_sign_chromium_runtime.py", "chromium_runtime.py"):
            src = (SCRIPTS_DIR / script_name).read_text(encoding="utf-8")
            tree = ast.parse(src, filename=script_name, feature_version=(3, 9))
            if script_name == "mini_sign_chromium_runtime.py":
                imported = set()
                for node in ast.walk(tree):
                    if isinstance(node, ast.Import):
                        for alias in node.names:
                            imported.add(alias.name.split(".")[0])
                    elif isinstance(node, ast.ImportFrom) and node.module:
                        imported.add(node.module.split(".")[0])
                allowed_39_stdlib = {
                    "__future__", "argparse", "dataclasses", "hashlib", "io", "json", "os",
                    "pathlib", "platform", "plistlib", "re", "shutil", "signal", "stat",
                    "struct", "subprocess", "sys", "tarfile", "tempfile", "typing", "zipfile",
                }
                self.assertTrue(imported.issubset(allowed_39_stdlib), f"unexpected imports: {imported - allowed_39_stdlib}")
                for forbidden in ("tomllib", "datetime.UTC", "slots=True", "kw_only=True", "strict=True"):
                    self.assertNotIn(forbidden, src)

    def test_standalone_python_I_rejects_caller_overrides_and_commander_flags(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            isolated_dir = Path(td) / "empty-mini-dir"
            isolated_dir.mkdir()
            standalone = isolated_dir / "mini_sign_chromium_runtime.py"
            shutil.copyfile(SCRIPTS_DIR / "mini_sign_chromium_runtime.py", standalone)
            os.chmod(standalone, 0o755)

            env = dict(os.environ)
            env["PYTHONPATH"] = "/nonexistent/hostile/path"

            for bad_flag in (
                ["--identity", "Developer ID"],
                ["--entitlements", "/tmp/evil.plist"],
                ["--app-zip", "/tmp/app.zip"],
                ["--source-commit", "0" * 40],
                ["--release-version", "0.1.0"],
                ["--cef-version", "1.0.0"],
            ):
                proc = subprocess.run(
                    [
                        sys.executable,
                        "-I",
                        str(standalone),
                        "--team-id",
                        TEST_TEAM_ID,
                        "--cef-archive",
                        str(isolated_dir / "cef.tar.bz2"),
                        "--output-zip",
                        str(isolated_dir / "out.zip"),
                        *bad_flag,
                    ],
                    cwd=str(isolated_dir),
                    env=env,
                    check=False,
                    capture_output=True,
                    text=True,
                )
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("unrecognized arguments", proc.stderr)

            # Missing --team-id is strictly refused
            missing_team = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    str(standalone),
                    "--cef-archive",
                    str(isolated_dir / "cef.tar.bz2"),
                    "--output-zip",
                    str(isolated_dir / "out.zip"),
                ],
                cwd=str(isolated_dir),
                env=env,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(missing_team.returncode, 0)
            self.assertIn("--team-id", missing_team.stderr)

            proc = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    str(standalone),
                    "--team-id",
                    TEST_TEAM_ID,
                    "--cef-archive",
                    str(isolated_dir / "cef.tar.bz2"),
                    "--output-zip",
                    str(isolated_dir / "out.zip"),
                ],
                cwd=str(isolated_dir),
                env=env,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 1)
            if sys.platform == "darwin" and platform.machine() == "arm64":
                self.assertIn(ms.ERR_IDENTITY_UNAVAILABLE, proc.stderr)
            else:
                self.assertIn(ms.ERR_HOST_REFUSED, proc.stderr)


class TestCompiledInConstantsMatchRepo(unittest.TestCase):
    def test_immutable_constants_match_conn_web_sources_and_cef_only_bounds(self) -> None:
        pin = cr.derive_cef_pin()
        self.assertEqual(ms.validate_team_id(TEST_TEAM_ID), TEST_TEAM_ID)
        self.assertFalse(ms.COMMANDER_APP_SIGNING_ENABLED)
        self.assertEqual(ms.CEF_CRATE_VERSION, pin.cef_crate_version)
        self.assertEqual(ms.CEF_VERSION, pin.cef_version)
        self.assertEqual(ms.PACKAGE_ROOT_NAME, pin.package_root_name)
        self.assertEqual(ms.CEF_ARCHIVE_FILE, pin.archive_file)
        self.assertEqual(ms.CEF_ARCHIVE_TOP_DIR, pin.top_dir)
        self.assertEqual(ms.CEF_ARCHIVE_BYTES, pin.archive_bytes)
        self.assertEqual(ms.CEF_ARCHIVE_SHA1, pin.archive_sha1)
        self.assertEqual(ms.CEF_ARCHIVE_SHA256, pin.archive_sha256)
        self.assertEqual(ms.CEF_FRAMEWORK_ENTRY_COUNT, pin.inventory.expected_entry_count)
        self.assertEqual(ms.CEF_FRAMEWORK_EXTRACTED_BYTES, pin.inventory.expected_extracted_bytes)
        self.assertEqual(ms.FRAMEWORK_INFO_PLIST_EXPECTED, pin.inventory.framework_info_plist)
        self.assertEqual(
            [(d.rel_path, d.signing_identifier, d.expected_bytes, d.expected_sha256) for d in ms.FRAMEWORK_DYLIB_SPECS],
            [(d.rel_path, d.signing_identifier, d.expected_bytes, d.expected_sha256) for d in pin.inventory.native_binaries],
        )
        self.assertEqual(
            [(n.tar_rel_path, n.bundle_rel_path, n.expected_bytes, n.expected_sha256) for n in ms.REDISTRIBUTION_NOTICE_SPECS],
            [(n.tar_rel_path, n.bundle_rel_path, n.expected_bytes, n.expected_sha256) for n in pin.inventory.redistribution_notices],
        )

        # Exactly 4 inside-out signing targets: 3 nested dylibs + framework, zero helpers.
        targets = ms.build_sign_targets(ms._PinnedPolicy())
        self.assertEqual(
            [t.signing_identifier for t in targets],
            [
                "org.cef.framework.libcef_sandbox",
                "org.cef.framework.libvk_swiftshader",
                "org.cef.framework.libvulkan",
                "org.cef.framework",
            ],
        )
        self.assertEqual(ms.MAX_RUNTIME_ZIP_BYTES, 256 * 1024 * 1024)
        self.assertEqual(ms.MAX_RUNTIME_EXTRACTED_BYTES, 512 * 1024 * 1024)


class TestMiniSigningPipelineOffline(unittest.TestCase):
    def _run_with_faults(
        self,
        work: Path,
        faults: dict | None = None,
        *,
        pre_1980_mtimes: bool = True,
        omit_notice: str | None = None,
        max_runtime_extracted_bytes: int = ms.MAX_RUNTIME_EXTRACTED_BYTES,
        tamper_tar_bytes: bool = False,
    ) -> tuple[dict, Path, Path, Path]:
        policy, tar_path = _build_offline_cef_policy_and_tar(
            work,
            pre_1980_mtimes=pre_1980_mtimes,
            omit_notice=omit_notice,
            max_runtime_extracted_bytes=max_runtime_extracted_bytes,
        )
        if tamper_tar_bytes:
            raw = bytearray(tar_path.read_bytes())
            raw[-1] ^= 0x01
            tar_path.write_bytes(bytes(raw))
        state_file = work / "codesign-state.json"
        sec, cs, ditto = _write_stub_tools(work, state_file, policy.package_root_name, faults)
        rt = ms._SigningRuntime(
            security_path=str(sec),
            codesign_path=str(cs),
            ditto_path=str(ditto),
            enforce_darwin_arm64=False,
            enforce_non_root=False,
            policy=policy,
        )
        out_zip = work / "out" / "cef-signed.zip"
        receipt_p = work / "out" / "receipt.json"
        receipt = ms.run_signing_pipeline(
            cef_archive_path=tar_path,
            output_zip_path=out_zip,
            team_id=TEST_TEAM_ID,
            receipt_json_path=receipt_p,
            _runtime=rt,
        )
        return receipt, out_zip, receipt_p, state_file

    def test_full_4_target_inside_out_signing_fresh_reextract_pre1980_and_notices(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            receipt, out_zip, receipt_p, state_file = self._run_with_faults(work, pre_1980_mtimes=True)
            self.assertTrue(out_zip.is_file())
            self.assertTrue(receipt_p.is_file())
            self.assertEqual(receipt["team_id"], TEST_TEAM_ID)
            self.assertTrue(receipt["hardened_runtime"])
            self.assertTrue(receipt["library_validation_intact"])
            self.assertEqual(receipt["entitlements"], [])
            self.assertFalse(receipt["commander_app_signing_enabled"])
            self.assertEqual(len(receipt["signed_targets"]), 4)
            self.assertEqual(len(receipt["redistribution_notices"]), 3)
            self.assertNotIn("Example Corp", receipt_p.read_text(encoding="utf-8"))

            state = json.loads(state_file.read_text(encoding="utf-8"))
            self.assertEqual(
                [c["identifier"] for c in state["sign_calls"]],
                [
                    "org.cef.framework.libcef_sandbox",
                    "org.cef.framework.libvk_swiftshader",
                    "org.cef.framework.libvulkan",
                    "org.cef.framework",
                ],
            )

            root = receipt["package_root_name"]
            with zipfile.ZipFile(out_zip, "r") as zf:
                names = set(zf.namelist())
                self.assertIn(f"{root}/Chromium Embedded Framework.framework/_CodeSignature/CodeResources", names)
                for n in receipt["redistribution_notices"]:
                    zpath = f"{root}/{n['package_path']}"
                    self.assertIn(zpath, names)
                    self.assertEqual(ms.sha256_bytes(zf.read(zpath)), n["sha256"])

    def test_realistic_failures_refuse_and_write_no_output(self) -> None:
        cases = [
            ("missing-identity", {"security_mode": "empty"}, ms.ERR_IDENTITY_UNAVAILABLE),
            ("revoked-identity", {"security_mode": "revoked"}, ms.ERR_IDENTITY_UNAVAILABLE),
            ("ambiguous-identity", {"security_mode": "ambiguous"}, ms.ERR_IDENTITY_UNAVAILABLE),
            ("keychain-locked", {"session_denied": True}, ms.ERR_SESSION_UNAVAILABLE),
            ("adhoc-signature", {"fault_adhoc": True, "fault_target_id": "org.cef.framework"}, ms.ERR_VERIFY_FAILED),
            ("wrong-team", {"fault_team": "WRONG12345", "fault_target_id": "org.cef.framework.libvulkan"}, ms.ERR_VERIFY_FAILED),
            ("no-hardened-runtime", {"fault_no_runtime": True, "fault_target_id": "org.cef.framework.libvk_swiftshader"}, ms.ERR_VERIFY_FAILED),
            ("no-timestamp", {"fault_no_timestamp": True, "fault_target_id": "org.cef.framework.libcef_sandbox"}, ms.ERR_VERIFY_FAILED),
            ("bad-cert-chain", {"fault_bad_chain": True, "fault_target_id": "org.cef.framework"}, ms.ERR_VERIFY_FAILED),
            ("bad-requirement", {"fault_bad_req": True, "fault_target_id": "org.cef.framework"}, ms.ERR_VERIFY_FAILED),
            (
                "unexpected-entitlement-on-framework",
                {
                    "fault_target_id": "org.cef.framework",
                    "fault_entitlements_xml": plistlib.dumps(
                        {"com.apple.security.cs.allow-jit": True}, fmt=plistlib.FMT_XML
                    ).decode("utf-8"),
                },
                ms.ERR_POLICY_VIOLATION,
            ),
            (
                "disable-library-validation-on-dylib",
                {
                    "fault_target_id": "org.cef.framework.libvk_swiftshader",
                    "fault_entitlements_xml": plistlib.dumps(
                        {"com.apple.security.cs.disable-library-validation": True}, fmt=plistlib.FMT_XML
                    ).decode("utf-8"),
                },
                ms.ERR_POLICY_VIOLATION,
            ),
            ("tampered-framework-macho", {"tamper_macho_id": "org.cef.framework"}, ms.ERR_VERIFY_FAILED),
            ("tampered-dylib-macho", {"tamper_macho_id": "org.cef.framework.libvk_swiftshader"}, ms.ERR_VERIFY_FAILED),
            ("mutated-notice-during-sign", {"mutate_notice_during_sign": True}, ms.ERR_VERIFY_FAILED),
            ("corrupt-fresh-reextract", {"corrupt_reextract": True}, ms.ERR_VERIFY_FAILED),
            ("codesign-verify-fail", {"verify_fail_id": "org.cef.framework.libcef_sandbox"}, ms.ERR_VERIFY_FAILED),
        ]
        for label, faults, want_code in cases:
            with self.subTest(case=label):
                with tempfile.TemporaryDirectory() as td:
                    work = Path(td)
                    with self.assertRaises(ms.SigningError) as ctx:
                        self._run_with_faults(work, faults)
                    self.assertEqual(ctx.exception.code, want_code, f"{label}: got {ctx.exception}")
                    self.assertFalse((work / "out" / "cef-signed.zip").exists(), f"{label}: output leaked")

    def test_upstream_substitution_missing_notice_and_cap_enforcement(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            with self.assertRaises(ms.SigningError) as ctx:
                self._run_with_faults(Path(td), tamper_tar_bytes=True)
            self.assertEqual(ctx.exception.code, ms.ERR_INPUT_MISMATCH)

        with tempfile.TemporaryDirectory() as td:
            with self.assertRaises(ms.SigningError) as ctx:
                self._run_with_faults(Path(td), omit_notice="CREDITS.html")
            self.assertEqual(ctx.exception.code, ms.ERR_POLICY_VIOLATION)

        with tempfile.TemporaryDirectory() as td:
            with self.assertRaises(ms.SigningError) as ctx:
                self._run_with_faults(Path(td), max_runtime_extracted_bytes=1024)
            self.assertEqual(ctx.exception.code, ms.ERR_POLICY_VIOLATION)


if __name__ == "__main__":
    unittest.main(verbosity=2)

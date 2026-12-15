#!/usr/bin/env python3
"""Offline unit, archive-safety, symlink, and substitution tests for CEF-only chromium_runtime.py.

Runs completely offline in ~1 second on Linux and macOS without downloading upstream CEF,
running downloaded executables, or invoking codesign/security.
"""

from __future__ import annotations

import dataclasses
import io
import json
import os
from pathlib import Path
import plistlib
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile

SCRIPTS_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS_DIR))

import chromium_runtime as cr  # noqa: E402


# ---------------------------------------------------------------------------
# Realistic thin arm64 Mach-O & simulated codesign builders (for offline tests)
# ---------------------------------------------------------------------------

def make_thin_arm64_macho(
    filetype: int,
    seed: bytes,
    *,
    with_signature: bytes | None = None,
) -> bytes:
    """Build a structurally valid thin arm64 Mach-O with __TEXT + __LINKEDIT (+ optional LC_CODE_SIGNATURE)."""
    page = cr.ARM64_PAGE_SIZE
    text_seg = bytearray(page)
    payload_off = 512
    text_seg[payload_off : payload_off + len(seed)] = seed

    linkedit_body = bytearray(b"SYM" + seed + b"\x00" * 32)
    if with_signature is not None:
        total_sb_len = 12 + 8 + len(with_signature)
        superblob = (
            struct.pack(">III", cr.CSMAGIC_EMBEDDED_SIGNATURE, total_sb_len, 1)
            + struct.pack(">II", 0, 20)
            + with_signature
        )
        while (len(linkedit_body) % 16) != 0:
            linkedit_body.append(0)
        sig_off = page + len(linkedit_body)
        sig_size = len(superblob)
        linkedit_body.extend(superblob)
        ncmds = 3
        sizeofcmds = 72 + 72 + 16
        lc_sig = struct.pack("<IIII", cr.LC_CODE_SIGNATURE, 16, sig_off, sig_size)
    else:
        ncmds = 2
        sizeofcmds = 72 + 72
        lc_sig = b""

    linkedit_filesize = len(linkedit_body)
    linkedit_vmsize = ((linkedit_filesize + page - 1) // page) * page

    header = struct.pack(
        "<IIIIIIII",
        cr.MH_MAGIC_64_LE,
        cr.CPU_TYPE_ARM64,
        cr.CPU_SUBTYPE_ARM64_ALL,
        filetype,
        ncmds,
        sizeofcmds,
        0,
        0,
    )
    lc_text = struct.pack(
        "<II16sQQQQIIII",
        cr.LC_SEGMENT_64,
        72,
        b"__TEXT\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        0x100000000,
        page,
        0,
        page,
        5,
        5,
        0,
        0,
    )
    lc_linkedit = struct.pack(
        "<II16sQQQQIIII",
        cr.LC_SEGMENT_64,
        72,
        b"__LINKEDIT\x00\x00\x00\x00\x00\x00",
        0x100000000 + page,
        linkedit_vmsize,
        page,
        linkedit_filesize,
        1,
        1,
        0,
        0,
    )
    cmds = header + lc_text + lc_linkedit + lc_sig
    text_seg[: len(cmds)] = cmds
    return bytes(text_seg) + bytes(linkedit_body)


def simulate_codesign_macho(unsigned_bytes: bytes, sig_payload: bytes) -> bytes:
    """Attach or replace LC_CODE_SIGNATURE on a thin arm64 Mach-O without altering code."""
    stripped, _ = cr._strip_embedded_signature(unsigned_bytes)
    parsed = cr.parse_thin_arm64_macho(stripped)
    assert parsed is not None and parsed["linkedit"] is not None
    page = cr.ARM64_PAGE_SIZE
    linkedit = parsed["linkedit"]
    out = bytearray(stripped)
    while (len(out) % 16) != 0:
        out.append(0)
    sig_off = len(out)
    total_sb_len = 12 + 8 + len(sig_payload)
    superblob = (
        struct.pack(">III", cr.CSMAGIC_EMBEDDED_SIGNATURE, total_sb_len, 1)
        + struct.pack(">II", 0, 20)
        + sig_payload
    )
    out.extend(superblob)
    new_filesize = len(out) - linkedit["fileoff"]
    new_vmsize = ((new_filesize + page - 1) // page) * page
    header_end = parsed["header_end"]
    struct.pack_into("<I", out, 16, parsed["ncmds"] + 1)
    struct.pack_into("<I", out, 20, parsed["sizeofcmds"] + 16)
    struct.pack_into("<Q", out, linkedit["cmd_offset"] + 32, new_vmsize)
    struct.pack_into("<Q", out, linkedit["cmd_offset"] + 48, new_filesize)
    struct.pack_into("<IIII", out, header_end, cr.LC_CODE_SIGNATURE, 16, sig_off, len(superblob))
    return bytes(out)


def write_zip_entries(dst_zip: Path, entries: list[tuple[str, int, bytes, int, int]]) -> None:
    with zipfile.ZipFile(dst_zip, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for name, unix_mode, data, method, create_sys in entries:
            zi = zipfile.ZipInfo(name, date_time=cr.FIXED_ZIP_TIMESTAMP)
            zi.create_system = create_sys
            zi.compress_type = method
            zi.external_attr = (unix_mode & 0xFFFF) << 16
            zf.writestr(zi, data)


def build_synthetic_fixture_env(
    work: Path,
    *,
    layout: str = "shallow",
    pre_1980_mtimes: bool = True,
    extra_tar_entries: list[tuple[str, str, int, bytes | str]] | None = None,
) -> dict:
    cef_version = "156.0.26+gsynth0+chromium-156.0.8078.88"
    top_dir = f"cef_binary_{cef_version}_macosarm64_minimal"
    archive_file = f"{top_dir}.tar.bz2"
    fw_name = "Chromium Embedded Framework.framework"

    fw_main = make_thin_arm64_macho(cr.MH_DYLIB, b"cef-framework-main-arm64", with_signature=b"adhoc-main")
    fw_sandbox = make_thin_arm64_macho(cr.MH_DYLIB, b"cef-libcef-sandbox-arm64", with_signature=b"adhoc-sb")
    fw_swift = make_thin_arm64_macho(cr.MH_DYLIB, b"cef-libvk-swiftshader-arm64", with_signature=b"adhoc-sw")
    fw_vulkan = make_thin_arm64_macho(cr.MH_DYLIB, b"cef-libvulkan-arm64", with_signature=b"adhoc-vk")

    fw_plist_dict = {
        "CFBundleExecutable": "Chromium Embedded Framework",
        "CFBundleIdentifier": "org.cef.framework",
        "CFBundlePackageType": "FMWK",
        "CFBundleShortVersionString": "156.0.26.0",
        "CFBundleVersion": "26.0",
    }
    fw_plist_bytes = plistlib.dumps(fw_plist_dict, fmt=plistlib.FMT_XML, sort_keys=True)

    prefix_in_fw = "Versions/A/" if layout == "versioned" else ""
    fw_files_map: dict[str, tuple[int, bytes]] = {
        f"{prefix_in_fw}Chromium Embedded Framework": (0o755, fw_main),
        f"{prefix_in_fw}Libraries/libcef_sandbox.dylib": (0o755, fw_sandbox),
        f"{prefix_in_fw}Libraries/libvk_swiftshader.dylib": (0o755, fw_swift),
        f"{prefix_in_fw}Libraries/libvulkan.dylib": (0o755, fw_vulkan),
        f"{prefix_in_fw}Libraries/vk_swiftshader_icd.json": (
            0o644,
            b'{"file_format_version":"1.0.0","ICD":{"library_path":"./libvk_swiftshader.dylib"}}',
        ),
        f"{prefix_in_fw}Resources/Info.plist": (0o644, fw_plist_bytes),
        f"{prefix_in_fw}Resources/chrome_100_percent.pak": (0o644, b"pak100"),
        f"{prefix_in_fw}Resources/chrome_200_percent.pak": (0o644, b"pak200"),
        f"{prefix_in_fw}Resources/gpu_shader_cache.bin": (0o644, b"shader"),
        f"{prefix_in_fw}Resources/icudtl.dat": (0o644, b"icudtl"),
        f"{prefix_in_fw}Resources/resources.pak": (0o644, b"res"),
        f"{prefix_in_fw}Resources/v8_context_snapshot.arm64.bin": (0o644, b"v8snap"),
        f"{prefix_in_fw}Resources/en.lproj/locale.pak": (0o644, b"en-locale"),
    }
    fw_dirs_list = [
        f"{prefix_in_fw}Libraries",
        f"{prefix_in_fw}Resources",
        f"{prefix_in_fw}Resources/en.lproj",
    ]
    if layout == "versioned":
        fw_dirs_list = ["Versions", "Versions/A"] + fw_dirs_list
    fw_symlinks_map = dict(cr.CANONICAL_VERSIONED_FRAMEWORK_SYMLINKS) if layout == "versioned" else {}

    license_bytes = b"// Synthetic CEF BSD 3-Clause license\n"
    credits_bytes = b"<!doctype html><title>Synthetic Credits</title>\n"
    readme_bytes = b"Synthetic CEF Minimal Binary Distribution README\n"

    tar_path = work / archive_file
    mtime_val = 0 if pre_1980_mtimes else cr.CANONICAL_MTIME
    with tarfile.open(tar_path, "w:bz2") as tf:
        def add_dir(path_str: str) -> None:
            ti = tarfile.TarInfo(path_str)
            ti.type = tarfile.DIRTYPE
            ti.mode = 0o755
            ti.mtime = mtime_val
            tf.addfile(ti)

        def add_file(path_str: str, mode: int, data: bytes) -> None:
            ti = tarfile.TarInfo(path_str)
            ti.type = tarfile.REGTYPE
            ti.mode = mode
            ti.size = len(data)
            ti.mtime = mtime_val
            tf.addfile(ti, io.BytesIO(data))

        def add_sym(path_str: str, target: str) -> None:
            ti = tarfile.TarInfo(path_str)
            ti.type = tarfile.SYMTYPE
            ti.mode = 0o777
            ti.linkname = target
            ti.mtime = mtime_val
            tf.addfile(ti)

        add_dir(top_dir)
        add_file(f"{top_dir}/LICENSE.txt", 0o644, license_bytes)
        add_file(f"{top_dir}/CREDITS.html", 0o644, credits_bytes)
        add_file(f"{top_dir}/README.txt", 0o644, readme_bytes)
        add_dir(f"{top_dir}/Release")
        fw_tar_root = f"{top_dir}/Release/{fw_name}"
        add_dir(fw_tar_root)
        for d in fw_dirs_list:
            add_dir(f"{fw_tar_root}/{d}")
        for rel, (mode, data) in sorted(fw_files_map.items()):
            add_file(f"{fw_tar_root}/{rel}", mode, data)
        for rel, target in sorted(fw_symlinks_map.items()):
            add_sym(f"{fw_tar_root}/{rel}", target)
        for kind, path_str, mode, payload in extra_tar_entries or []:
            if kind == "file":
                assert isinstance(payload, bytes)
                add_file(path_str, mode, payload)
            elif kind == "sym":
                assert isinstance(payload, str)
                add_sym(path_str, payload)
            elif kind == "hardlink":
                assert isinstance(payload, str)
                ti = tarfile.TarInfo(path_str)
                ti.type = tarfile.LNKTYPE
                ti.mode = mode
                ti.linkname = payload
                tf.addfile(ti)

    tar_bytes, tar_sha1, tar_sha256 = cr.sha1_and_sha256_file(tar_path)

    gpui_root = work / "gpui"
    (gpui_root / "crates" / "conn-web" / "src").mkdir(parents=True, exist_ok=True)
    (gpui_root / "Cargo.toml").write_text(
        '[workspace.dependencies]\n'
        'cef = { version = "=156.4.0", default-features = false }\n'
        'cef-dll-sys = { version = "=156.4.0", features = ["dox"] }\n',
        encoding="utf-8",
    )
    (gpui_root / "crates" / "conn-web" / "src" / "lib.rs").write_text(
        f'pub const CEF_VERSION: &str = "{cef_version}";\n',
        encoding="utf-8",
    )
    (gpui_root / "crates" / "conn-web" / "src" / "archive.rs").write_text(
        f'''
pub(crate) const CEF_VERSION: &str = "{cef_version}";
pub(crate) const CEF_CDN: &str = "https://cef-builds.spotifycdn.com";
pub(crate) const FRAMEWORK_NAME: &str = "{fw_name}";
pub(crate) const ARCHIVES: &[Archive] = &[
    Archive {{
        platform: "macosarm64",
        file: "{archive_file}",
        bytes: {tar_bytes},
        sha1: "{tar_sha1}",
        sha256: "{tar_sha256}",
    }},
];
''',
        encoding="utf-8",
    )

    inventory = cr.UpstreamFrameworkInventory(
        cef_version=cef_version,
        platform="macosarm64",
        archive_sha256=tar_sha256,
        layout=layout,
        expected_entry_count=1 + len(fw_dirs_list) + len(fw_files_map) + len(fw_symlinks_map),
        expected_dir_count=1 + len(fw_dirs_list),
        expected_file_count=len(fw_files_map),
        expected_symlink_count=len(fw_symlinks_map),
        expected_extracted_bytes=sum(len(d) for _, d in fw_files_map.values()),
        observed_framework_zip_deflate_bytes=0,
        min_runtime_zip_bytes=22,
        framework_info_plist=fw_plist_dict,
        native_binaries=(
            cr.FrameworkNativeBinarySpec(
                rel_path=f"{prefix_in_fw}Libraries/libcef_sandbox.dylib",
                signing_identifier="org.cef.framework.libcef_sandbox",
                macho_filetype=cr.MH_DYLIB,
                expected_bytes=len(fw_sandbox),
                expected_sha256=cr.sha256_bytes(fw_sandbox),
            ),
            cr.FrameworkNativeBinarySpec(
                rel_path=f"{prefix_in_fw}Libraries/libvk_swiftshader.dylib",
                signing_identifier="org.cef.framework.libvk_swiftshader",
                macho_filetype=cr.MH_DYLIB,
                expected_bytes=len(fw_swift),
                expected_sha256=cr.sha256_bytes(fw_swift),
            ),
            cr.FrameworkNativeBinarySpec(
                rel_path=f"{prefix_in_fw}Libraries/libvulkan.dylib",
                signing_identifier="org.cef.framework.libvulkan",
                macho_filetype=cr.MH_DYLIB,
                expected_bytes=len(fw_vulkan),
                expected_sha256=cr.sha256_bytes(fw_vulkan),
            ),
            cr.FrameworkNativeBinarySpec(
                rel_path=f"{prefix_in_fw}Chromium Embedded Framework",
                signing_identifier="org.cef.framework",
                macho_filetype=cr.MH_DYLIB,
                expected_bytes=len(fw_main),
                expected_sha256=cr.sha256_bytes(fw_main),
            ),
        ),
        required_resource_files=(
            f"{prefix_in_fw}Libraries/vk_swiftshader_icd.json",
            f"{prefix_in_fw}Resources/Info.plist",
            f"{prefix_in_fw}Resources/chrome_100_percent.pak",
            f"{prefix_in_fw}Resources/chrome_200_percent.pak",
            f"{prefix_in_fw}Resources/gpu_shader_cache.bin",
            f"{prefix_in_fw}Resources/icudtl.dat",
            f"{prefix_in_fw}Resources/resources.pak",
            f"{prefix_in_fw}Resources/v8_context_snapshot.arm64.bin",
        ),
        allowed_symlinks=fw_symlinks_map,
        redistribution_notices=(
            cr.RedistributionNoticeSpec("LICENSE.txt", "notices/LICENSE.txt", len(license_bytes), cr.sha256_bytes(license_bytes)),
            cr.RedistributionNoticeSpec("CREDITS.html", "notices/CREDITS.html", len(credits_bytes), cr.sha256_bytes(credits_bytes)),
            cr.RedistributionNoticeSpec("README.txt", "notices/README.txt", len(readme_bytes), cr.sha256_bytes(readme_bytes)),
        ),
    )

    inventory_json_path = work / "inventory.json"
    inventory_json_path.write_text(
        json.dumps(
            {
                "cef_version": inventory.cef_version,
                "archive_sha256": inventory.archive_sha256,
                "layout": inventory.layout,
                "expected_entry_count": inventory.expected_entry_count,
                "expected_dir_count": inventory.expected_dir_count,
                "expected_file_count": inventory.expected_file_count,
                "expected_symlink_count": inventory.expected_symlink_count,
                "expected_extracted_bytes": inventory.expected_extracted_bytes,
                "observed_framework_zip_deflate_bytes": inventory.observed_framework_zip_deflate_bytes,
                "min_runtime_zip_bytes": inventory.min_runtime_zip_bytes,
                "framework_info_plist": inventory.framework_info_plist,
                "native_binaries": [dataclasses.asdict(b) for b in inventory.native_binaries],
                "required_resource_files": list(inventory.required_resource_files),
                "allowed_symlinks": inventory.allowed_symlinks,
                "redistribution_notices": [dataclasses.asdict(n) for n in inventory.redistribution_notices],
            },
            indent=2,
        ),
        encoding="utf-8",
    )

    pin = cr.derive_cef_pin(gpui_root, inventory_override=inventory)
    return {
        "gpui_root": gpui_root,
        "tar_path": tar_path,
        "inventory": inventory,
        "inventory_json_path": inventory_json_path,
        "pin": pin,
    }


class TestProductionCefPinAndContract(unittest.TestCase):
    def test_derives_exact_pinned_cef_identity_from_real_repo(self) -> None:
        pin = cr.derive_cef_pin()
        self.assertEqual(pin.cef_crate_version, "=156.4.0")
        self.assertEqual(pin.cef_version, "156.0.26+g8ea0c73+chromium-156.0.8078.88")
        self.assertEqual(pin.platform, "macosarm64")
        self.assertEqual(pin.package_root_name, "conn-cef-156.0.26+g8ea0c73+chromium-156.0.8078.88-macosarm64")
        self.assertEqual(pin.archive_bytes, 134_979_837)
        self.assertEqual(pin.archive_sha1, "ca4fafe7a9c52d9f28200bb8713971a9662b891c")
        self.assertEqual(pin.archive_sha256, "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6")
        inv = pin.inventory
        self.assertEqual(inv.layout, "shallow")
        self.assertEqual(inv.expected_entry_count, 455)
        self.assertEqual(inv.expected_extracted_bytes, 341_857_302)
        self.assertEqual(len(inv.native_binaries), 4)
        self.assertEqual(len(inv.redistribution_notices), 3)

    def test_production_contract_is_pure_cef_without_commander_helpers_or_app_coupling(self) -> None:
        proc = subprocess.run(
            [sys.executable, str(SCRIPTS_DIR / "chromium_runtime.py"), "contract"],
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        contract = json.loads(proc.stdout)

        self.assertTrue(contract["decoupled_from_commander_app"])
        self.assertEqual(contract["cache_key"], "156.0.26+g8ea0c73+chromium-156.0.8078.88-macosarm64")
        policy = contract["signing_policy"]
        self.assertEqual(policy["trusted_team_id"], "9SVJ4SYB9B")
        self.assertTrue(policy["library_validation_intact"])
        self.assertEqual(policy["entitlements"], [])
        self.assertFalse(policy["commander_app_signing_enabled"])

        wire = contract["wire_inputs"]
        self.assertFalse(wire["depends_on_conn_app"])
        self.assertFalse(wire["depends_on_commander_commit"])
        self.assertEqual([i["name"] for i in wire["inputs"]], ["cef_upstream"])

        out_inv = contract["output_inventory"]
        self.assertFalse(out_inv["contains_product_helpers"])
        self.assertFalse(out_inv["contains_conn_app_binary"])
        self.assertFalse(out_inv["contains_per_conn_version_metadata"])
        self.assertEqual(out_inv["native_macho_count"], 4)
        self.assertEqual(out_inv["expected_unsigned_entry_count"], 460)
        self.assertEqual(out_inv["expected_signed_entry_count"], 462)
        self.assertEqual(out_inv["expected_unsigned_extracted_bytes"], 341_857_302 + 1_662 + 5_299_626 + 7_512)
        self.assertEqual(len(out_inv["redistribution_notices"]), 3)
        order = out_inv["inside_out_signing_order"]
        self.assertEqual(
            [s["signing_identifier"] for s in order],
            [
                "org.cef.framework.libcef_sandbox",
                "org.cef.framework.libvk_swiftshader",
                "org.cef.framework.libvulkan",
                "org.cef.framework",
            ],
        )
        for step in order:
            self.assertEqual(step["entitlements"], [])
            self.assertIn('certificate leaf[subject.OU] = "9SVJ4SYB9B"', step["designated_requirement"])

        bounds = contract["bounds"]
        self.assertEqual(bounds["max_runtime_zip_bytes"], 256 * 1024 * 1024)
        self.assertEqual(bounds["max_runtime_extracted_bytes"], 512 * 1024 * 1024)

    def test_refuses_pin_drift_and_unaudited_pin(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = build_synthetic_fixture_env(work)
            gpui = env["gpui_root"]

            with self.assertRaisesRegex(cr.RuntimeContractError, "no audited native framework inventory"):
                cr.derive_cef_pin(gpui)

            lib_rs = gpui / "crates" / "conn-web" / "src" / "lib.rs"
            orig_lib = lib_rs.read_text(encoding="utf-8")
            lib_rs.write_text('pub const CEF_VERSION: &str = "156.0.99+gdrift+chromium-156.0.0.0";\n', encoding="utf-8")
            with self.assertRaisesRegex(cr.RuntimeContractError, "CEF_VERSION drift"):
                cr.derive_cef_pin(gpui, inventory_override=env["inventory"])
            lib_rs.write_text(orig_lib, encoding="utf-8")

            cargo_toml = gpui / "Cargo.toml"
            cargo_toml.write_text('cef = { version = "=156.4.0" }\ncef-dll-sys = { version = "=156.4.1" }\n', encoding="utf-8")
            with self.assertRaisesRegex(cr.RuntimeContractError, "cef .* != cef-dll-sys"):
                cr.derive_cef_pin(gpui, inventory_override=env["inventory"])


class TestCefOnlyStagingAndVerification(unittest.TestCase):
    def test_prepare_stage_verify_and_signed_stripped_macho_roundtrip(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = build_synthetic_fixture_env(work, pre_1980_mtimes=True)
            trap_bin = work / "trap-bin"
            trap_bin.mkdir()
            for tool in ("codesign", "security"):
                p = trap_bin / tool
                p.write_text(f"#!/bin/sh\necho 'FORBIDDEN CALL TO {tool}' >&2\nexit 99\n", encoding="utf-8")
                os.chmod(p, 0o755)
            sub_env = dict(os.environ)
            sub_env["PATH"] = f"{trap_bin}:{sub_env.get('PATH', '')}"

            # 1. prepare-input
            proc = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "chromium_runtime.py"),
                    "--gpui-root",
                    str(env["gpui_root"]),
                    "--inventory-override-json",
                    str(env["inventory_json_path"]),
                    "prepare-input",
                    "--cef-archive",
                    str(env["tar_path"]),
                ],
                env=sub_env,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)

            # 2. stage twice -> byte-for-byte deterministic ZIP with post-1980 mtimes
            zip1 = work / "out1" / "cef-unsigned.zip"
            zip2 = work / "out2" / "cef-unsigned.zip"
            dir1 = work / "out1" / "dir"
            for z, d in ((zip1, dir1), (zip2, None)):
                cmd = [
                    sys.executable,
                    str(SCRIPTS_DIR / "chromium_runtime.py"),
                    "--gpui-root",
                    str(env["gpui_root"]),
                    "--inventory-override-json",
                    str(env["inventory_json_path"]),
                    "stage",
                    "--cef-archive",
                    str(env["tar_path"]),
                    "--zip",
                    str(z),
                    "--python-zip",
                ]
                if d is not None:
                    cmd += ["--out", str(d)]
                res = subprocess.run(cmd, env=sub_env, check=False, capture_output=True, text=True)
                self.assertEqual(res.returncode, 0, res.stderr)

            self.assertEqual(zip1.read_bytes(), zip2.read_bytes())
            staged_root = dir1 / env["pin"].package_root_name
            self.assertTrue((staged_root / "Chromium Embedded Framework.framework").is_dir())
            self.assertTrue((staged_root / "notices/LICENSE.txt").is_file())
            self.assertTrue((staged_root / "notices/CREDITS.html").is_file())
            self.assertTrue((staged_root / "notices/README.txt").is_file())

            # 3. verify unsigned ZIP and directory
            for target in (zip1, staged_root):
                res = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPTS_DIR / "chromium_runtime.py"),
                        "--gpui-root",
                        str(env["gpui_root"]),
                        "--inventory-override-json",
                        str(env["inventory_json_path"]),
                        "verify",
                        str(target),
                        "--cef-archive",
                        str(env["tar_path"]),
                    ],
                    env=sub_env,
                    check=False,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, res.stderr)

            # 4. Simulate Mini signing of ONLY the 3 dylibs + framework + CodeResources and verify --signed
            cef_src = cr.inspect_cef_upstream_archive(env["tar_path"], env["pin"])
            baseline_fw = {k: v[1] for k, v in cef_src["framework_files"].items()}
            fw_dir = staged_root / "Chromium Embedded Framework.framework"
            for spec in env["pin"].inventory.native_binaries:
                p = fw_dir / spec.rel_path
                p.write_bytes(simulate_codesign_macho(p.read_bytes(), f"devid-{spec.signing_identifier}".encode()))
                os.chmod(p, 0o755)
            (fw_dir / "_CodeSignature").mkdir(mode=0o755)
            (fw_dir / "_CodeSignature/CodeResources").write_bytes(b"<plist>fw-cr</plist>")
            os.chmod(fw_dir / "_CodeSignature/CodeResources", 0o644)

            signed_zip = work / "signed-cef.zip"
            cr._write_deterministic_python_zip(staged_root, signed_zip)
            rep = cr.verify_runtime_package(
                signed_zip,
                pin=env["pin"],
                expect_signed=True,
                baseline_framework_files=baseline_fw,
                expected_zip_sha256=cr.sha256_bytes(signed_zip.read_bytes()),
            )
            self.assertTrue(rep["verified"] and rep["signed"])

            # Tampering 1 byte in signed dylib __TEXT MUST fail stripped-Mach-O equivalence.
            sw = fw_dir / "Libraries/libvk_swiftshader.dylib"
            orig_sw = sw.read_bytes()
            bad = bytearray(orig_sw)
            bad[512] ^= 0xAA
            sw.write_bytes(bytes(bad))
            with self.assertRaisesRegex(cr.RuntimeContractError, "original-vs-stripped Mach-O equivalence"):
                cr.verify_runtime_package(staged_root, pin=env["pin"], expect_signed=True, baseline_framework_files=baseline_fw)
            sw.write_bytes(orig_sw)

            # Tampering redistribution notice MUST fail verification.
            lic = staged_root / "notices/LICENSE.txt"
            lic.write_bytes(b"mutated-license")
            with self.assertRaisesRegex(cr.RuntimeContractError, "redistribution notice .* mismatch"):
                cr.verify_runtime_package(staged_root, pin=env["pin"], expect_signed=True, baseline_framework_files=baseline_fw)


class TestArchiveSafetySymlinksAndSubstitutions(unittest.TestCase):
    def test_rejects_substitutions_rogue_files_and_wrong_arch(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = build_synthetic_fixture_env(work)
            cef_src = cr.inspect_cef_upstream_archive(env["tar_path"], env["pin"])
            out_dir = work / "staged"
            cr.stage_unsigned_runtime(pin=env["pin"], cef_source=cef_src, out_dir=out_dir, use_python_zip=True)
            pkg = out_dir / env["pin"].package_root_name
            fw = pkg / "Chromium Embedded Framework.framework"

            # Substituted framework dylib
            sw = fw / "Libraries/libvk_swiftshader.dylib"
            orig_sw = sw.read_bytes()
            sw.write_bytes(make_thin_arm64_macho(cr.MH_DYLIB, b"wrong-sw"))
            os.chmod(sw, 0o755)
            with self.assertRaisesRegex(cr.RuntimeContractError, "framework native .* mismatch"):
                cr.verify_runtime_package(pkg, pin=env["pin"])

            # x86_64 Mach-O
            sw.write_bytes(struct.pack("<IIIIIIII", cr.MH_MAGIC_64_LE, 0x01000007, 3, cr.MH_DYLIB, 0, 0, 0, 0))
            os.chmod(sw, 0o755)
            with self.assertRaisesRegex(cr.RuntimeContractError, "expected thin arm64 MH_DYLIB"):
                cr.verify_runtime_package(pkg, pin=env["pin"])
            sw.write_bytes(orig_sw)
            os.chmod(sw, 0o755)

            # Rogue helper injected at top level (forbidden: no helpers in CEF runtime!)
            rogue_helper = pkg / "Conn Helper.app/Contents/MacOS"
            rogue_helper.mkdir(parents=True, mode=0o755)
            with self.assertRaisesRegex(cr.RuntimeContractError, "unexpected entry outside framework/notices"):
                cr.verify_runtime_package(pkg, pin=env["pin"])
            shutil.rmtree(pkg / "Conn Helper.app")

            # Rogue dylib in framework Libraries/
            rogue = fw / "Libraries/libevil.dylib"
            rogue.write_bytes(b"evil")
            os.chmod(rogue, 0o644)
            with self.assertRaisesRegex(cr.RuntimeContractError, "unauthorized shared library"):
                cr.verify_runtime_package(pkg, pin=env["pin"])
            rogue.unlink()

            # Pre-existing _CodeSignature in unsigned framework
            (fw / "_CodeSignature").mkdir(mode=0o755)
            (fw / "_CodeSignature/CodeResources").write_bytes(b"stale")
            os.chmod(fw / "_CodeSignature/CodeResources", 0o644)
            with self.assertRaisesRegex(cr.RuntimeContractError, "unexpected _CodeSignature"):
                cr.verify_runtime_package(pkg, pin=env["pin"], expect_signed=False)

    def test_zip_safety_and_symlink_confinement(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = build_synthetic_fixture_env(work)
            pin = env["pin"]
            root = pin.package_root_name

            z = work / "trav.zip"
            write_zip_entries(z, [(f"{root}/../escape.txt", 0o100644, b"x", zipfile.ZIP_DEFLATED, 3)])
            with self.assertRaisesRegex(cr.RuntimeContractError, "unsafe or disallowed path segment"):
                cr.verify_runtime_package(z, pin=pin)

            z = work / "case.zip"
            write_zip_entries(
                z,
                [
                    (f"{root}/", 0o040755, b"", zipfile.ZIP_STORED, 3),
                    (f"{root}/notices/LICENSE.txt", 0o100644, b"a", zipfile.ZIP_DEFLATED, 3),
                    (f"{root}/notices/license.txt", 0o100644, b"b", zipfile.ZIP_DEFLATED, 3),
                ],
            )
            with self.assertRaisesRegex(cr.RuntimeContractError, "duplicate or case-colliding"):
                cr.verify_runtime_package(z, pin=pin)

            z = work / "spoof.zip"
            write_zip_entries(z, [(f"{root}/notices/LICENSE.txt", 0o100644, b"x", zipfile.ZIP_DEFLATED, 3)])
            raw = bytearray(z.read_bytes())
            idx = raw.index(b"LICENSE.txt")
            raw[idx : idx + 4] = b"EVIL"
            z.write_bytes(bytes(raw))
            with self.assertRaisesRegex(cr.RuntimeContractError, "local header filename .* disagrees"):
                cr.verify_runtime_package(z, pin=pin)

            # Production floor rejects tiny ZIPs
            prod_pin = cr.derive_cef_pin()
            z = work / "tiny.zip"
            write_zip_entries(z, [(f"{prod_pin.package_root_name}/", 0o040755, b"", zipfile.ZIP_STORED, 3)])
            with self.assertRaisesRegex(cr.RuntimeContractError, "below pinned floor"):
                cr.verify_runtime_package(z, pin=prod_pin)

        # Canonical versioned-framework symlinks validated and escapes rejected
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = build_synthetic_fixture_env(work, layout="versioned")
            cef_src = cr.inspect_cef_upstream_archive(env["tar_path"], env["pin"])
            out_zip = work / "versioned.zip"
            cr.stage_unsigned_runtime(pin=env["pin"], cef_source=cef_src, zip_out=out_zip, use_python_zip=True)
            rep = cr.verify_runtime_package(out_zip, pin=env["pin"])
            self.assertTrue(rep["verified"])

            with self.assertRaisesRegex(cr.RuntimeContractError, "escapes framework root"):
                cr._resolve_relative_confined("Versions/Current", "../../outside")
            with self.assertRaisesRegex(cr.RuntimeContractError, "unsafe/absolute target"):
                cr._resolve_relative_confined("Libraries", "/System/Library/Frameworks")


if __name__ == "__main__":
    unittest.main(verbosity=2)

#!/usr/bin/env python3
"""Offline unit, archive-safety, symlink, and substitution tests for chromium_runtime.py.

Runs completely offline in ~1-2 seconds on Linux and macOS without downloading upstream CEF,
running downloaded executables, or invoking codesign/security.
"""

from __future__ import annotations

import bz2
import dataclasses
import hashlib
import io
import json
import os
from pathlib import Path
import plistlib
import shutil
import stat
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


SAMPLE_VERSION = "0.4.2-rc.1"
SAMPLE_COMMIT = "2a942188827d36092d3b2fb06679aab2a46d44fc"
ALT_COMMIT = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b"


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
    # Minimal deterministic code payload inside __TEXT after load commands.
    payload_off = 512
    text_seg[payload_off : payload_off + len(seed)] = seed

    linkedit_body = bytearray(b"SYM" + seed + b"\x00" * 32)
    if with_signature is not None:
        # Build big-endian SuperBlob (CSMAGIC_EMBEDDED_SIGNATURE, length, 1 blob).
        blob_payload = with_signature
        total_sb_len = 12 + 8 + len(blob_payload)
        superblob = (
            struct.pack(">III", cr.CSMAGIC_EMBEDDED_SIGNATURE, total_sb_len, 1)
            + struct.pack(">II", 0, 20)
            + blob_payload
        )
        # Align signature start to 16 bytes.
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
    """Write explicit ZIP entries: `(filename, external_mode, data, compress_type, create_system)`."""
    with zipfile.ZipFile(dst_zip, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for name, unix_mode, data, method, create_sys in entries:
            zi = zipfile.ZipInfo(name, date_time=cr.FIXED_ZIP_TIMESTAMP)
            zi.create_system = create_sys
            zi.compress_type = method
            zi.external_attr = (unix_mode & 0xFFFF) << 16
            zf.writestr(zi, data)


def build_unsigned_app_zip(
    dst_zip: Path,
    *,
    conn_app_bytes: bytes,
    version: str = SAMPLE_VERSION,
    commit: str = SAMPLE_COMMIT,
    bundle_id: str = cr.COMMANDER_APP_BUNDLE_ID,
    extra_entries: list[tuple[str, int, bytes]] | None = None,
) -> None:
    root = cr.COMMANDER_APP_BUNDLE_NAME
    info_plist = plistlib.dumps(
        {
            "CFBundleExecutable": "conn-app",
            "CFBundleIdentifier": bundle_id,
            "CFBundleName": "Conn GPUI",
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": version,
            "LSMinimumSystemVersion": "27.0",
            "OrbitSourceCommit": commit,
        },
        fmt=plistlib.FMT_XML,
        sort_keys=True,
    )
    entries = [
        (f"{root}/", 0o040755, b"", zipfile.ZIP_STORED, 3),
        (f"{root}/Contents/", 0o040755, b"", zipfile.ZIP_STORED, 3),
        (f"{root}/Contents/Info.plist", 0o100644, info_plist, zipfile.ZIP_DEFLATED, 3),
        (f"{root}/Contents/MacOS/", 0o040755, b"", zipfile.ZIP_STORED, 3),
        (f"{root}/Contents/MacOS/conn-app", 0o100755, conn_app_bytes, zipfile.ZIP_DEFLATED, 3),
        (f"{root}/Contents/Resources/", 0o040755, b"", zipfile.ZIP_STORED, 3),
        (f"{root}/Contents/Resources/Conn.icns", 0o100644, b"icns\x00\x00\x00\x08", zipfile.ZIP_DEFLATED, 3),
    ]
    for rel, mode, data in extra_entries or []:
        entries.append((f"{root}/{rel}", mode, data, zipfile.ZIP_DEFLATED, 3))
    write_zip_entries(dst_zip, entries)


def build_synthetic_fixture_env(
    work: Path,
    *,
    layout: str = "shallow",
    extra_tar_entries: list[tuple[str, str, int, bytes | str]] | None = None,
) -> dict[str, Any]:
    """Create a complete offline synthetic gpui repo + upstream CEF tar.bz2 + unsigned Conn GPUI.app ZIP."""
    cef_version = "156.0.26+gsynth0+chromium-156.0.8078.88"
    top_dir = f"cef_binary_{cef_version}_macosarm64_minimal"
    archive_file = f"{top_dir}.tar.bz2"
    fw_name = "Chromium Embedded Framework.framework"

    # Build 4 distinct valid thin arm64 MH_DYLIB binaries (with linker ad-hoc LC_CODE_SIGNATURE,
    # matching the real upstream CEF 156.0.26 arm64 framework!).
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

    tar_path = work / archive_file
    with tarfile.open(tar_path, "w:bz2") as tf:
        def add_dir(path_str: str) -> None:
            ti = tarfile.TarInfo(path_str)
            ti.type = tarfile.DIRTYPE
            ti.mode = 0o755
            tf.addfile(ti)

        def add_file(path_str: str, mode: int, data: bytes) -> None:
            ti = tarfile.TarInfo(path_str)
            ti.type = tarfile.REGTYPE
            ti.mode = mode
            ti.size = len(data)
            tf.addfile(ti, io.BytesIO(data))

        def add_sym(path_str: str, target: str) -> None:
            ti = tarfile.TarInfo(path_str)
            ti.type = tarfile.SYMTYPE
            ti.mode = 0o777
            ti.linkname = target
            tf.addfile(ti)

        add_dir(top_dir)
        add_file(f"{top_dir}/README.txt", 0o644, b"synthetic cef readme")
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

    # Create synthetic gpui workspace root with matching Cargo.toml, lib.rs, archive.rs.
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
pub(crate) const RUNTIME_BUNDLE_NAME: &str = "Conn Web.bundle";
pub(crate) const HELPER_NAME: &str = "Conn Helper";
pub(crate) const HELPER_KINDS: [(&str, &str); 5] = [
    ("", ""),
    (" (GPU)", ".gpu"),
    (" (Renderer)", ".renderer"),
    (" (Plugin)", ".plugin"),
    (" (Alerts)", ".alerts"),
];
pub(crate) const ARCHIVES: &[Archive] = &[
    Archive {{
        platform: "macosarm64",
        file: "{archive_file}",
        bytes: {tar_bytes},
        sha1: "{tar_sha1}",
        sha256: "{tar_sha256}",
    }},
];
// MallocNanoZone LSFileQuarantineEnabled LSMinimumSystemVersion LSUIElement NSSupportsAutomaticGraphicsSwitching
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
            },
            indent=2,
        ),
        encoding="utf-8",
    )

    conn_app_bytes = make_thin_arm64_macho(cr.MH_EXECUTE, b"trusted-release-conn-app-arm64")
    conn_app_path = work / "conn-app"
    conn_app_path.write_bytes(conn_app_bytes)
    os.chmod(conn_app_path, 0o755)

    app_zip_path = work / f"conn-gpui-{SAMPLE_VERSION}-macos-arm64-unsigned.zip"
    build_unsigned_app_zip(app_zip_path, conn_app_bytes=conn_app_bytes)

    pin = cr.derive_cef_pin(gpui_root, inventory_override=inventory)
    return {
        "gpui_root": gpui_root,
        "tar_path": tar_path,
        "inventory": inventory,
        "inventory_json_path": inventory_json_path,
        "conn_app_path": conn_app_path,
        "conn_app_bytes": conn_app_bytes,
        "app_zip_path": app_zip_path,
        "pin": pin,
    }


# ---------------------------------------------------------------------------
# 1. Production CEF Pin & Contract Tests (against real conn-web sources)
# ---------------------------------------------------------------------------

class TestProductionCefPinAndContract(unittest.TestCase):
    def test_derives_exact_pinned_cef_identity_from_real_repo(self) -> None:
        pin = cr.derive_cef_pin()
        self.assertEqual(pin.cef_crate_version, "=156.4.0")
        self.assertEqual(pin.cef_version, "156.0.26+g8ea0c73+chromium-156.0.8078.88")
        self.assertEqual(pin.platform, "macosarm64")
        self.assertEqual(
            pin.archive_file,
            "cef_binary_156.0.26+g8ea0c73+chromium-156.0.8078.88_macosarm64_minimal.tar.bz2",
        )
        self.assertIn("%2B", pin.archive_url)
        self.assertNotIn("+", pin.archive_url)
        self.assertEqual(pin.archive_bytes, 134_979_837)
        self.assertEqual(pin.archive_sha1, "ca4fafe7a9c52d9f28200bb8713971a9662b891c")
        self.assertEqual(
            pin.archive_sha256,
            "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6",
        )
        self.assertEqual(pin.runtime_bundle_name, "Conn Web.bundle")
        self.assertEqual(pin.runtime_bundle_id, "com.nckrtl.conn.web")
        self.assertEqual(pin.framework_name, "Chromium Embedded Framework.framework")
        self.assertEqual(
            [h.app_name for h in pin.helpers],
            [
                "Conn Helper.app",
                "Conn Helper (GPU).app",
                "Conn Helper (Renderer).app",
                "Conn Helper (Plugin).app",
                "Conn Helper (Alerts).app",
            ],
        )
        self.assertEqual(
            [h.bundle_id for h in pin.helpers],
            [
                "com.nckrtl.conn.web.helper",
                "com.nckrtl.conn.web.helper.gpu",
                "com.nckrtl.conn.web.helper.renderer",
                "com.nckrtl.conn.web.helper.plugin",
                "com.nckrtl.conn.web.helper.alerts",
            ],
        )
        inv = pin.inventory
        self.assertEqual(inv.layout, "shallow")
        self.assertEqual(inv.expected_entry_count, 455)
        self.assertEqual(inv.expected_dir_count, 223)
        self.assertEqual(inv.expected_file_count, 232)
        self.assertEqual(inv.expected_symlink_count, 0)
        self.assertEqual(inv.expected_extracted_bytes, 341_857_302)
        self.assertEqual(inv.observed_framework_zip_deflate_bytes, 147_802_081)
        self.assertEqual(len(inv.native_binaries), 4)

    def test_production_contract_cli_and_policy_invariants(self) -> None:
        proc = subprocess.run(
            [
                sys.executable,
                str(SCRIPTS_DIR / "chromium_runtime.py"),
                "contract",
                "--version",
                SAMPLE_VERSION,
                "--commit",
                SAMPLE_COMMIT,
            ],
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        contract = json.loads(proc.stdout)

        policy = contract["signing_policy"]
        self.assertEqual(policy["trusted_team_id"], "9SVJ4SYB9B")
        self.assertEqual(policy["signing_host"], "mini")
        self.assertTrue(policy["library_validation_intact"])
        self.assertFalse(policy["commander_app_signing_enabled"])
        self.assertFalse(policy["runtime_ad_hoc_helper_mutation_allowed"])

        wire = contract["wire_inputs"]
        self.assertTrue(wire["avoids_5x_helper_binary_duplication"])
        self.assertEqual([i["name"] for i in wire["inputs"]], ["app_source", "cef_upstream"])

        out_inv = contract["output_inventory"]
        self.assertEqual(out_inv["code_bundle_count"], 6)
        self.assertEqual(out_inv["native_macho_count"], 9)
        self.assertEqual(out_inv["expected_unsigned_entry_count"], 484)
        self.assertEqual(out_inv["expected_signed_entry_count"], 496)
        order = out_inv["inside_out_signing_order"]
        self.assertEqual(len(order), 9)
        # 3 Libraries/*.dylib first, then framework bundle, then 5 helpers.
        self.assertEqual([s["kind"] for s in order[:4]], ["macho_dylib", "macho_dylib", "macho_dylib", "framework_bundle"])
        self.assertEqual([s["kind"] for s in order[4:]], ["helper_app_bundle"] * 5)
        for step in order:
            self.assertIn('certificate leaf[subject.OU] = "9SVJ4SYB9B"', step["designated_requirement"])
            self.assertIn(cr.DEVELOPER_ID_CA_OID, step["designated_requirement"])
            self.assertIn(cr.DEVELOPER_ID_APPLICATION_OID, step["designated_requirement"])

        bounds = contract["bounds"]
        self.assertEqual(bounds["cef_upstream_tar_bz2_exact_bytes"], 134_979_837)
        self.assertEqual(bounds["cef_framework_exact_extracted_bytes"], 341_857_302)
        self.assertEqual(bounds["max_runtime_zip_bytes"], 512 * 1024 * 1024)
        self.assertEqual(bounds["max_runtime_extracted_bytes"], 1024 * 1024 * 1024)

    def test_refuses_pin_drift_and_unaudited_pin(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = build_synthetic_fixture_env(work)
            gpui = env["gpui_root"]

            # 1. Unaudited pin without override fails closed.
            with self.assertRaisesRegex(cr.RuntimeContractError, "no audited native framework inventory"):
                cr.derive_cef_pin(gpui)

            # 2. CEF_VERSION drift between lib.rs and archive.rs fails closed.
            lib_rs = gpui / "crates" / "conn-web" / "src" / "lib.rs"
            orig_lib = lib_rs.read_text(encoding="utf-8")
            lib_rs.write_text('pub const CEF_VERSION: &str = "156.0.99+gdrift+chromium-156.0.0.0";\n', encoding="utf-8")
            with self.assertRaisesRegex(cr.RuntimeContractError, "CEF_VERSION drift"):
                cr.derive_cef_pin(gpui, inventory_override=env["inventory"])
            lib_rs.write_text(orig_lib, encoding="utf-8")

            # 3. Cargo.toml cef vs cef-dll-sys mismatch fails closed.
            cargo_toml = gpui / "Cargo.toml"
            cargo_toml.write_text(
                'cef = { version = "=156.4.0" }\ncef-dll-sys = { version = "=156.4.1" }\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(cr.RuntimeContractError, "cef .* != cef-dll-sys"):
                cr.derive_cef_pin(gpui, inventory_override=env["inventory"])


# ---------------------------------------------------------------------------
# 2. Split Inputs, Deterministic Staging, & Signed/Consumer Roundtrips
# ---------------------------------------------------------------------------

class TestSplitInputsAndDeterministicStaging(unittest.TestCase):
    def test_prepare_stage_verify_and_consumer_roundtrip_without_codesign(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = build_synthetic_fixture_env(work)

            # Put trap codesign & security scripts on PATH to prove neither is ever invoked.
            trap_bin = work / "trap-bin"
            trap_bin.mkdir()
            for tool in ("codesign", "security"):
                p = trap_bin / tool
                p.write_text(f"#!/bin/sh\necho 'FORBIDDEN CALL TO {tool}' >&2\nexit 99\n", encoding="utf-8")
                os.chmod(p, 0o755)
            sub_env = dict(os.environ)
            sub_env["PATH"] = f"{trap_bin}:{sub_env.get('PATH', '')}"

            # 1. prepare-inputs (split inputs: 1x Conn GPUI.app ZIP + 1x upstream CEF tar.bz2)
            split_manifest = work / "split-manifest.json"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "chromium_runtime.py"),
                    "--gpui-root",
                    str(env["gpui_root"]),
                    "--inventory-override-json",
                    str(env["inventory_json_path"]),
                    "prepare-inputs",
                    "--app-zip",
                    str(env["app_zip_path"]),
                    "--cef-archive",
                    str(env["tar_path"]),
                    "--manifest",
                    str(split_manifest),
                ],
                env=sub_env,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            sm = json.loads(split_manifest.read_text(encoding="utf-8"))
            self.assertTrue(sm["wire_inputs"]["avoids_5x_helper_binary_duplication"])
            self.assertEqual(sm["release_binding"]["conn_app_sha256"], cr.sha256_bytes(env["conn_app_bytes"]))

            # 2. stage twice and assert byte-for-byte deterministic ZIP output
            zip1 = work / "out1" / "conn-chromium-unsigned.zip"
            zip2 = work / "out2" / "conn-chromium-unsigned.zip"
            dir1 = work / "out1" / "dir"
            manifest1 = work / "out1" / "manifest.json"
            for z, d, m in ((zip1, dir1, manifest1), (zip2, None, None)):
                cmd = [
                    sys.executable,
                    str(SCRIPTS_DIR / "chromium_runtime.py"),
                    "--gpui-root",
                    str(env["gpui_root"]),
                    "--inventory-override-json",
                    str(env["inventory_json_path"]),
                    "stage",
                    "--app-zip",
                    str(env["app_zip_path"]),
                    "--cef-archive",
                    str(env["tar_path"]),
                    "--zip",
                    str(z),
                    "--python-zip",
                ]
                if d is not None:
                    cmd += ["--out", str(d)]
                if m is not None:
                    cmd += ["--manifest", str(m)]
                res = subprocess.run(cmd, env=sub_env, check=False, capture_output=True, text=True)
                self.assertEqual(res.returncode, 0, res.stderr)

            self.assertEqual(zip1.read_bytes(), zip2.read_bytes(), "staging ZIP must be byte-for-byte deterministic")
            self.assertTrue((dir1 / "Conn Web.bundle").is_dir())
            self.assertFalse((dir1 / "Conn Web.bundle/Contents/Frameworks/Chromium Embedded Framework.framework").is_symlink())

            # 3. verify-bundle on both ZIP and extracted directory
            for target in (zip1, dir1 / "Conn Web.bundle"):
                res = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPTS_DIR / "chromium_runtime.py"),
                        "--gpui-root",
                        str(env["gpui_root"]),
                        "--inventory-override-json",
                        str(env["inventory_json_path"]),
                        "verify-bundle",
                        str(target),
                        "--app-zip",
                        str(env["app_zip_path"]),
                        "--cef-archive",
                        str(env["tar_path"]),
                    ],
                    env=sub_env,
                    check=False,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                rep = json.loads(res.stdout)
                self.assertTrue(rep["verified"])
                self.assertFalse(rep["signed"])
                self.assertEqual(len(rep["helpers"]), 5)
                self.assertEqual(len(rep["framework_natives"]), 4)

            # 4. verify-consumer pairing against Conn GPUI.app + manifest
            res = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "chromium_runtime.py"),
                    "--gpui-root",
                    str(env["gpui_root"]),
                    "--inventory-override-json",
                    str(env["inventory_json_path"]),
                    "verify-consumer",
                    str(zip1),
                    "--app-zip",
                    str(env["app_zip_path"]),
                    "--manifest",
                    str(manifest1),
                    "--cef-archive",
                    str(env["tar_path"]),
                ],
                env=sub_env,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(res.returncode, 0, res.stderr)

    def test_stage_from_standalone_conn_app_binary(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = build_synthetic_fixture_env(work)
            app_src = cr.inspect_app_source_binary(
                env["conn_app_path"], release_version=SAMPLE_VERSION, source_commit=SAMPLE_COMMIT
            )
            cef_src = cr.inspect_cef_upstream_archive(env["tar_path"], env["pin"])
            out_zip = work / "standalone.zip"
            contract = cr.stage_unsigned_runtime(
                pin=env["pin"],
                app_source=app_src,
                cef_source=cef_src,
                zip_out=out_zip,
                use_python_zip=True,
            )
            self.assertEqual(contract["release_binding"]["conn_app_sha256"], app_src["conn_app_sha256"])
            self.assertTrue(out_zip.is_file())

    def test_signed_bundle_roundtrip_and_stripped_macho_equivalence(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = build_synthetic_fixture_env(work)
            app_src = cr.inspect_app_source_zip(env["app_zip_path"])
            cef_src = cr.inspect_cef_upstream_archive(env["tar_path"], env["pin"])
            stage_dir = work / "staged"
            cr.stage_unsigned_runtime(
                pin=env["pin"],
                app_source=app_src,
                cef_source=cef_src,
                out_dir=stage_dir,
                use_python_zip=True,
            )
            bundle = stage_dir / "Conn Web.bundle"
            # Simulate Mini inside-out signing: replace/add LC_CODE_SIGNATURE on all 9 Mach-Os
            # and create _CodeSignature/CodeResources on all 6 code bundles.
            fw_dir = bundle / "Contents/Frameworks/Chromium Embedded Framework.framework"
            for spec in env["pin"].inventory.native_binaries:
                p = fw_dir / spec.rel_path
                p.write_bytes(simulate_codesign_macho(p.read_bytes(), f"devid-{spec.signing_identifier}".encode()))
                os.chmod(p, 0o755)
            (fw_dir / "_CodeSignature").mkdir(mode=0o755)
            (fw_dir / "_CodeSignature/CodeResources").write_bytes(b"<plist>fw-cr</plist>")
            os.chmod(fw_dir / "_CodeSignature/CodeResources", 0o644)

            for helper in env["pin"].helpers:
                exe = bundle / helper.executable_rel_path
                exe.write_bytes(simulate_codesign_macho(exe.read_bytes(), f"devid-{helper.bundle_id}".encode()))
                os.chmod(exe, 0o755)
                cs_dir = bundle / helper.bundle_rel_dir / "Contents/_CodeSignature"
                cs_dir.mkdir(mode=0o755)
                (cs_dir / "CodeResources").write_bytes(f"<plist>{helper.bundle_id}</plist>".encode())
                os.chmod(cs_dir / "CodeResources", 0o644)

            signed_zip = work / "signed-chromium.zip"
            cr._write_deterministic_python_zip(bundle, signed_zip)

            report = cr.verify_consumer_pairing(
                signed_zip,
                pin=env["pin"],
                app_source=app_src,
                expect_signed=True,
                cef_source=cef_src,
            )
            self.assertTrue(report["verified"])
            self.assertTrue(report["signed"])

            # Tampering 1 byte in __TEXT of a signed helper MUST fail stripped-Mach-O equivalence.
            renderer_exe = bundle / "Contents/Frameworks/Conn Helper (Renderer).app/Contents/MacOS/Conn Helper (Renderer)"
            orig_renderer = renderer_exe.read_bytes()
            tampered = bytearray(orig_renderer)
            tampered[512] ^= 0xFF
            renderer_exe.write_bytes(bytes(tampered))
            with self.assertRaisesRegex(cr.RuntimeContractError, "original-vs-stripped Mach-O equivalence"):
                cr.verify_consumer_pairing(
                    bundle, pin=env["pin"], app_source=app_src, expect_signed=True, cef_source=cef_src
                )
            renderer_exe.write_bytes(orig_renderer)

            # Tampering 1 byte in __TEXT of a signed framework dylib MUST fail stripped-Mach-O equivalence.
            sw_path = fw_dir / "Libraries/libvk_swiftshader.dylib"
            orig_sw = sw_path.read_bytes()
            tampered_sw = bytearray(orig_sw)
            tampered_sw[512] ^= 0x55
            sw_path.write_bytes(bytes(tampered_sw))
            with self.assertRaisesRegex(cr.RuntimeContractError, "original-vs-stripped Mach-O equivalence"):
                cr.verify_consumer_pairing(
                    bundle, pin=env["pin"], app_source=app_src, expect_signed=True, cef_source=cef_src
                )
            sw_path.write_bytes(orig_sw)

            # Mutating a non-Mach-O resource file during signing MUST fail tree-diff check.
            loc_path = fw_dir / "Resources/en.lproj/locale.pak"
            orig_loc = loc_path.read_bytes()
            loc_path.write_bytes(b"mutated-locale")
            with self.assertRaisesRegex(cr.RuntimeContractError, "mutated non-Mach-O file"):
                cr.verify_consumer_pairing(
                    bundle, pin=env["pin"], app_source=app_src, expect_signed=True, cef_source=cef_src
                )
            loc_path.write_bytes(orig_loc)

            # Missing CodeResources on framework MUST fail signed verification.
            (fw_dir / "_CodeSignature/CodeResources").unlink()
            with self.assertRaisesRegex(cr.RuntimeContractError, "missing _CodeSignature/CodeResources"):
                cr.verify_consumer_pairing(
                    bundle, pin=env["pin"], app_source=app_src, expect_signed=True, cef_source=cef_src
                )


# ---------------------------------------------------------------------------
# 3. Substitutions & Tampering Negative Tests
# ---------------------------------------------------------------------------

class TestSubstitutionsAndTampering(unittest.TestCase):
    def _stage_base(self, work: Path) -> tuple[dict[str, Any], Path, dict[str, Any], dict[str, Any]]:
        env = build_synthetic_fixture_env(work)
        app_src = cr.inspect_app_source_zip(env["app_zip_path"])
        cef_src = cr.inspect_cef_upstream_archive(env["tar_path"], env["pin"])
        stage_dir = work / "staged"
        cr.stage_unsigned_runtime(
            pin=env["pin"],
            app_source=app_src,
            cef_source=cef_src,
            out_dir=stage_dir,
            use_python_zip=True,
        )
        return env, stage_dir / "Conn Web.bundle", app_src, cef_src

    def test_rejects_substituted_single_helper_binary(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            env, bundle, app_src, _ = self._stage_base(Path(td))
            rogue = make_thin_arm64_macho(cr.MH_EXECUTE, b"rogue-renderer-binary")
            target = bundle / "Contents/Frameworks/Conn Helper (Renderer).app/Contents/MacOS/Conn Helper (Renderer)"
            target.write_bytes(rogue)
            os.chmod(target, 0o755)
            with self.assertRaisesRegex(cr.RuntimeContractError, "unsigned executable sha256"):
                cr.verify_runtime_bundle(
                    bundle, pin=env["pin"], expected_conn_app_sha256=app_src["conn_app_sha256"]
                )

    def test_rejects_missing_or_extra_helper_bundle(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            env, bundle, app_src, _ = self._stage_base(Path(td))
            shutil.rmtree(bundle / "Contents/Frameworks/Conn Helper (Alerts).app")
            with self.assertRaisesRegex(cr.RuntimeContractError, "missing helper bundle"):
                cr.verify_runtime_bundle(bundle, pin=env["pin"])

        with tempfile.TemporaryDirectory() as td:
            env, bundle, _, _ = self._stage_base(Path(td))
            rogue_dir = bundle / "Contents/Frameworks/Conn Helper (Rogue).app/Contents/MacOS"
            rogue_dir.mkdir(parents=True, mode=0o755)
            with self.assertRaisesRegex(cr.RuntimeContractError, "unexpected entry under Contents/Frameworks"):
                cr.verify_runtime_bundle(bundle, pin=env["pin"])

    def test_rejects_mutated_helper_plist(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            env, bundle, _, _ = self._stage_base(Path(td))
            plist_p = bundle / "Contents/Frameworks/Conn Helper (GPU).app/Contents/Info.plist"
            data = plistlib.loads(plist_p.read_bytes())
            del data["LSEnvironment"]
            plist_p.write_bytes(plistlib.dumps(data, fmt=plistlib.FMT_XML, sort_keys=True))
            with self.assertRaisesRegex(cr.RuntimeContractError, "disagrees with canonical helper policy"):
                cr.verify_runtime_bundle(bundle, pin=env["pin"])

    def test_rejects_substituted_upstream_cef_archive(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = build_synthetic_fixture_env(work)
            bad = work / "tampered.tar.bz2"
            raw = bytearray(env["tar_path"].read_bytes())
            raw[-1] ^= 0x01
            bad.write_bytes(bytes(raw))
            with self.assertRaisesRegex(cr.RuntimeContractError, "SHA-1 mismatch"):
                cr.inspect_cef_upstream_archive(bad, env["pin"])

            trunc = work / "trunc.tar.bz2"
            trunc.write_bytes(env["tar_path"].read_bytes()[:-5])
            with self.assertRaisesRegex(cr.RuntimeContractError, "size mismatch"):
                cr.inspect_cef_upstream_archive(trunc, env["pin"])

    def test_rejects_substituted_framework_macho_and_wrong_arch(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            env, bundle, _, _ = self._stage_base(Path(td))
            sw = bundle / "Contents/Frameworks/Chromium Embedded Framework.framework/Libraries/libvk_swiftshader.dylib"

            # Different arm64 dylib
            sw.write_bytes(make_thin_arm64_macho(cr.MH_DYLIB, b"substituted-swiftshader"))
            os.chmod(sw, 0o755)
            with self.assertRaisesRegex(cr.RuntimeContractError, "framework native .* mismatch"):
                cr.verify_runtime_bundle(bundle, pin=env["pin"])

            # x86_64 Mach-O (CPU_TYPE_X86_64 = 0x01000007)
            x86_stub = struct.pack("<IIIIIIII", cr.MH_MAGIC_64_LE, 0x01000007, 3, cr.MH_DYLIB, 0, 0, 0, 0)
            sw.write_bytes(x86_stub)
            os.chmod(sw, 0o755)
            with self.assertRaisesRegex(cr.RuntimeContractError, "expected thin arm64 MH_DYLIB"):
                cr.verify_runtime_bundle(bundle, pin=env["pin"])

            # Fat universal Mach-O
            fat_stub = struct.pack(">II", 0xCAFEBABE, 2) + b"\x00" * 64
            sw.write_bytes(fat_stub)
            os.chmod(sw, 0o755)
            with self.assertRaisesRegex(cr.RuntimeContractError, "expected thin arm64 MH_DYLIB"):
                cr.verify_runtime_bundle(bundle, pin=env["pin"])

    def test_rejects_rogue_dylib_or_macho_in_resources(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            env, bundle, _, _ = self._stage_base(Path(td))
            rogue_dylib = bundle / "Contents/Frameworks/Chromium Embedded Framework.framework/Libraries/libevil.dylib"
            rogue_dylib.write_bytes(b"not-even-macho")
            os.chmod(rogue_dylib, 0o644)
            with self.assertRaisesRegex(cr.RuntimeContractError, "unauthorized shared library"):
                cr.verify_runtime_bundle(bundle, pin=env["pin"])

        with tempfile.TemporaryDirectory() as td:
            env, bundle, _, _ = self._stage_base(Path(td))
            hidden_macho = bundle / "Contents/Frameworks/Chromium Embedded Framework.framework/Resources/sneaky.dat"
            hidden_macho.write_bytes(make_thin_arm64_macho(cr.MH_DYLIB, b"hidden"))
            os.chmod(hidden_macho, 0o644)
            with self.assertRaisesRegex(cr.RuntimeContractError, "unauthorized Mach-O"):
                cr.verify_runtime_bundle(bundle, pin=env["pin"])

    def test_rejects_preexisting_code_signature_in_unsigned_inputs(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = build_synthetic_fixture_env(work)
            signed_app_zip = work / "signed-app.zip"
            build_unsigned_app_zip(
                signed_app_zip,
                conn_app_bytes=env["conn_app_bytes"],
                extra_entries=[("Contents/_CodeSignature/CodeResources", 0o100644, b"<plist/>")],
            )
            with self.assertRaisesRegex(cr.RuntimeContractError, "_CodeSignature"):
                cr.inspect_app_source_zip(signed_app_zip)

        with tempfile.TemporaryDirectory() as td:
            env, bundle, _, _ = self._stage_base(Path(td))
            cs = bundle / "Contents/Frameworks/Conn Helper.app/Contents/_CodeSignature"
            cs.mkdir(mode=0o755)
            (cs / "CodeResources").write_bytes(b"stale")
            os.chmod(cs / "CodeResources", 0o644)
            with self.assertRaisesRegex(cr.RuntimeContractError, "unexpected directory set"):
                cr.verify_runtime_bundle(bundle, pin=env["pin"], expect_signed=False)

    def test_rejects_consumer_pairing_mismatches(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env, bundle, app_src, cef_src = self._stage_base(work)
            # Paired against a different release conn-app binary (different commit or bytes).
            other_bin = make_thin_arm64_macho(cr.MH_EXECUTE, b"different-release-conn-app")
            other_zip = work / "other-app.zip"
            build_unsigned_app_zip(other_zip, conn_app_bytes=other_bin, commit=ALT_COMMIT)
            other_src = cr.inspect_app_source_zip(other_zip)
            with self.assertRaisesRegex(cr.RuntimeContractError, "OrbitSourceCommit"):
                cr.verify_consumer_pairing(bundle, pin=env["pin"], app_source=other_src, expect_signed=False)

            # Same commit, different conn-app bytes.
            same_commit_other_zip = work / "same-commit-other.zip"
            build_unsigned_app_zip(same_commit_other_zip, conn_app_bytes=other_bin, commit=SAMPLE_COMMIT)
            same_commit_src = cr.inspect_app_source_zip(same_commit_other_zip)
            with self.assertRaisesRegex(cr.RuntimeContractError, "OrbitAppExecutableSha256"):
                cr.verify_consumer_pairing(
                    bundle, pin=env["pin"], app_source=same_commit_src, expect_signed=False, cef_source=cef_src
                )


# ---------------------------------------------------------------------------
# 4. Archive Safety & Symlink Confinement Tests
# ---------------------------------------------------------------------------

class TestArchiveSafetyAndSymlinks(unittest.TestCase):
    def test_rejects_zip_traversal_case_collision_appledouble_modes_and_header_spoof(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = build_synthetic_fixture_env(work)
            pin = env["pin"]

            # Path traversal
            z = work / "traversal.zip"
            write_zip_entries(z, [("Conn Web.bundle/../escape.txt", 0o100644, b"x", zipfile.ZIP_DEFLATED, 3)])
            with self.assertRaisesRegex(cr.RuntimeContractError, "unsafe or disallowed path segment"):
                cr.verify_runtime_bundle(z, pin=pin)

            # Case-colliding entry
            z = work / "case.zip"
            write_zip_entries(
                z,
                [
                    ("Conn Web.bundle/", 0o040755, b"", zipfile.ZIP_STORED, 3),
                    ("Conn Web.bundle/Contents/Info.plist", 0o100644, b"a", zipfile.ZIP_DEFLATED, 3),
                    ("Conn Web.bundle/Contents/info.plist", 0o100644, b"b", zipfile.ZIP_DEFLATED, 3),
                ],
            )
            with self.assertRaisesRegex(cr.RuntimeContractError, "duplicate or case-colliding"):
                cr.verify_runtime_bundle(z, pin=pin)

            # AppleDouble entry
            z = work / "appledouble.zip"
            write_zip_entries(
                z,
                [
                    ("Conn Web.bundle/", 0o040755, b"", zipfile.ZIP_STORED, 3),
                    ("Conn Web.bundle/Contents/._Info.plist", 0o100644, b"ad", zipfile.ZIP_DEFLATED, 3),
                ],
            )
            with self.assertRaisesRegex(cr.RuntimeContractError, "unsafe or disallowed path segment"):
                cr.verify_runtime_bundle(z, pin=pin)

            # Setuid mode
            z = work / "setuid.zip"
            write_zip_entries(
                z,
                [
                    ("Conn Web.bundle/", 0o040755, b"", zipfile.ZIP_STORED, 3),
                    ("Conn Web.bundle/Contents/Info.plist", 0o104755, b"x", zipfile.ZIP_DEFLATED, 3),
                ],
            )
            with self.assertRaisesRegex(cr.RuntimeContractError, "setuid/setgid/sticky"):
                cr.verify_runtime_bundle(z, pin=pin)

            # Non-Unix create_system
            z = work / "dos.zip"
            write_zip_entries(
                z,
                [("Conn Web.bundle/Contents/Info.plist", 0o100644, b"x", zipfile.ZIP_DEFLATED, 0)],
            )
            with self.assertRaisesRegex(cr.RuntimeContractError, "lacks Unix create_system"):
                cr.verify_runtime_bundle(z, pin=pin)

            # Group-writable and unreadable modes
            z = work / "gw.zip"
            write_zip_entries(
                z,
                [("Conn Web.bundle/Contents/Info.plist", 0o100664, b"x", zipfile.ZIP_DEFLATED, 3)],
            )
            with self.assertRaisesRegex(cr.RuntimeContractError, "group/world-writable"):
                cr.verify_runtime_bundle(z, pin=pin)

            z = work / "unreadable.zip"
            write_zip_entries(
                z,
                [("Conn Web.bundle/Contents/Info.plist", 0o100600, b"x", zipfile.ZIP_DEFLATED, 3)],
            )
            with self.assertRaisesRegex(cr.RuntimeContractError, "not world-readable"):
                cr.verify_runtime_bundle(z, pin=pin)

            # ZIP symlink inside Conn Helper.app
            z = work / "helper-sym.zip"
            write_zip_entries(
                z,
                [
                    ("Conn Web.bundle/", 0o040755, b"", zipfile.ZIP_STORED, 3),
                    ("Conn Web.bundle/Contents/Frameworks/Conn Helper.app/Contents/MacOS/alias", 0o120777, b"Conn Helper", zipfile.ZIP_STORED, 3),
                ],
            )
            with self.assertRaisesRegex(cr.RuntimeContractError, "symlink ZIP members are not permitted"):
                cr.verify_runtime_bundle(z, pin=pin)

            # Production minimum ZIP size floor rejects truncated/stub archives
            prod_pin = cr.derive_cef_pin()
            z = work / "too-small-prod.zip"
            write_zip_entries(
                z,
                [("Conn Web.bundle/", 0o040755, b"", zipfile.ZIP_STORED, 3)],
            )
            with self.assertRaisesRegex(cr.RuntimeContractError, "below pinned floor"):
                cr.verify_runtime_bundle(z, pin=prod_pin)

            # Local header vs central directory filename spoof
            z = work / "spoof.zip"
            write_zip_entries(
                z,
                [("Conn Web.bundle/Contents/Info.plist", 0o100644, b"x", zipfile.ZIP_DEFLATED, 3)],
            )
            raw = bytearray(z.read_bytes())
            # Mutate the first occurrence (local header) while leaving central directory intact.
            idx = raw.index(b"Info.plist")
            raw[idx : idx + 4] = b"Evil"
            z.write_bytes(bytes(raw))
            with self.assertRaisesRegex(cr.RuntimeContractError, "local header filename .* disagrees"):
                cr.verify_runtime_bundle(z, pin=pin)

    def test_rejects_symlinks_in_shallow_framework_and_dev_framework_symlink(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = build_synthetic_fixture_env(work)
            app_src = cr.inspect_app_source_zip(env["app_zip_path"])
            cef_src = cr.inspect_cef_upstream_archive(env["tar_path"], env["pin"])
            stage_dir = work / "staged"
            cr.stage_unsigned_runtime(
                pin=env["pin"], app_source=app_src, cef_source=cef_src, out_dir=stage_dir, use_python_zip=True
            )
            bundle = stage_dir / "Conn Web.bundle"

            # Inject symlink inside shallow framework -> rejected.
            sym = bundle / "Contents/Frameworks/Chromium Embedded Framework.framework/Resources/alias.pak"
            os.symlink("resources.pak", sym)
            with self.assertRaisesRegex(cr.RuntimeContractError, "symlink not permitted"):
                cr.verify_runtime_bundle(bundle, pin=env["pin"])
            sym.unlink()

            # Replace framework dir with symlink (dev-mode style) -> rejected!
            fw_dir = bundle / "Contents/Frameworks/Chromium Embedded Framework.framework"
            moved = work / "moved-fw"
            shutil.move(str(fw_dir), str(moved))
            os.symlink(str(moved), fw_dir)
            with self.assertRaisesRegex(cr.RuntimeContractError, "symlink not permitted"):
                cr.verify_runtime_bundle(bundle, pin=env["pin"])

    def test_versioned_framework_canonical_symlinks_accepted_and_escapes_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = build_synthetic_fixture_env(work, layout="versioned")
            app_src = cr.inspect_app_source_zip(env["app_zip_path"])
            cef_src = cr.inspect_cef_upstream_archive(env["tar_path"], env["pin"])
            out_zip = work / "versioned.zip"
            out_dir = work / "versioned-dir"
            cr.stage_unsigned_runtime(
                pin=env["pin"],
                app_source=app_src,
                cef_source=cef_src,
                out_dir=out_dir,
                zip_out=out_zip,
                use_python_zip=True,
            )
            rep_zip = cr.verify_runtime_bundle(out_zip, pin=env["pin"], expected_conn_app_sha256=app_src["conn_app_sha256"])
            rep_dir = cr.verify_runtime_bundle(
                out_dir / "Conn Web.bundle", pin=env["pin"], expected_conn_app_sha256=app_src["conn_app_sha256"]
            )
            self.assertTrue(rep_zip["verified"] and rep_dir["verified"])

            # Direct unit checks of symlink confinement validator against attacks:
            valid_dirs = {"Versions", "Versions/A", "Versions/A/Libraries", "Versions/A/Resources"}
            valid_files = {"Versions/A/Chromium Embedded Framework", "Versions/A/Resources/Info.plist"}

            # Escaping relative symlink
            bad_escape = dict(cr.CANONICAL_VERSIONED_FRAMEWORK_SYMLINKS)
            bad_escape["Libraries"] = "../../../../etc/passwd"
            with self.assertRaisesRegex(cr.RuntimeContractError, "target .* != expected"):
                cr.validate_framework_symlinks(
                    bad_escape,
                    valid_dirs,
                    valid_files,
                    layout="versioned",
                    allowed_symlinks=cr.CANONICAL_VERSIONED_FRAMEWORK_SYMLINKS,
                )

            # Absolute symlink target even if allowlist attempted to permit it -> rejected by _resolve_relative_confined
            with self.assertRaisesRegex(cr.RuntimeContractError, "unsafe/absolute target"):
                cr._resolve_relative_confined("Libraries", "/System/Library/Frameworks")

            # Traversal escaping root -> rejected by _resolve_relative_confined
            with self.assertRaisesRegex(cr.RuntimeContractError, "escapes framework root"):
                cr._resolve_relative_confined("Versions/Current", "../../outside")

            # Dangling canonical symlink (target missing) -> rejected
            with self.assertRaisesRegex(cr.RuntimeContractError, "dangling framework symlink"):
                cr.validate_framework_symlinks(
                    dict(cr.CANONICAL_VERSIONED_FRAMEWORK_SYMLINKS),
                    {"Versions", "Versions/A"},
                    set(),
                    layout="versioned",
                    allowed_symlinks=cr.CANONICAL_VERSIONED_FRAMEWORK_SYMLINKS,
                )

    def test_rejects_tar_hardlink_and_shallow_symlink_in_upstream_archive(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            cef_version = "156.0.26+gsynth0+chromium-156.0.8078.88"
            top_dir = f"cef_binary_{cef_version}_macosarm64_minimal"
            fw_root = f"{top_dir}/Release/Chromium Embedded Framework.framework"
            env = build_synthetic_fixture_env(
                work,
                extra_tar_entries=[
                    ("hardlink", f"{fw_root}/Resources/hl.pak", 0o644, f"{fw_root}/Resources/resources.pak")
                ],
            )
            with self.assertRaisesRegex(cr.RuntimeContractError, "hardlink forbidden"):
                cr.inspect_cef_upstream_archive(env["tar_path"], env["pin"])

        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            cef_version = "156.0.26+gsynth0+chromium-156.0.8078.88"
            top_dir = f"cef_binary_{cef_version}_macosarm64_minimal"
            fw_root = f"{top_dir}/Release/Chromium Embedded Framework.framework"
            env = build_synthetic_fixture_env(
                work,
                extra_tar_entries=[
                    ("sym", f"{fw_root}/Resources/link.pak", 0o777, "resources.pak")
                ],
            )
            with self.assertRaisesRegex(cr.RuntimeContractError, "unexpected symlink in shallow CEF framework"):
                cr.inspect_cef_upstream_archive(env["tar_path"], env["pin"])


if __name__ == "__main__":
    unittest.main(verbosity=2)

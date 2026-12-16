#!/usr/bin/env python3
"""Standalone unsigned Commander Chromium (CEF) runtime packaging & verification contract.

Packages and verifies the pinned upstream Chromium Embedded Framework (`macosarm64`) ONCE per
upstream CEF version + architecture, completely decoupled from `conn-app`, Commander releases,
Commander commits, and product helpers (which live separately in Commander).

Scope & security invariants:
- Single stable input: the exact pinned upstream CEF `macosarm64_minimal.tar.bz2`, derived and
  cross-checked directly from `conn/apps/gpui/Cargo.toml`, `crates/conn-web/src/lib.rs`, and
  `crates/conn-web/src/archive.rs`.
- Output root directory: `conn-cef-<CEF_VERSION>-macosarm64/` containing ONLY:
    - `Chromium Embedded Framework.framework/` (exact unmutated upstream layout, 455 entries,
      4 thin arm64 `MH_DYLIB` binaries, 0 symlinks for shallow CEF 156.0.26)
    - `notices/{LICENSE.txt,CREDITS.html,README.txt}` (exact upstream redistribution notices
      verified by byte length and SHA-256)
- Zero product helpers, zero `conn-app` binary, zero per-Conn-version or per-Conn-commit
  metadata, zero entitlements on any of the 4 signed targets, and macOS Library Validation
  kept enabled under Apple Developer ID Application team `9SVJ4SYB9B`.
- Commander release signing remains disabled (`commander_app_signing_enabled: false`) until
  packaged same-team macOS guest proof passes. No signing, no execution of downloaded binaries,
  and no public distribution happen here.

Compatible with Python 3.9+ standard library only.
"""

from __future__ import annotations

import argparse
import dataclasses
import hashlib
import io
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
from typing import Any
import zipfile

SCHEMA_VERSION = 2

# Static signing policy aligned with crates/proto/src/macos_signing.rs.
APPROVED_REPOSITORY = "hardimpactdev/orbit"
SIGNING_HOST = "mini"
TRUSTED_TEAM_ID = "9SVJ4SYB9B"
DEVELOPER_ID_CA_OID = "1.2.840.113635.100.6.2.6"
DEVELOPER_ID_APPLICATION_OID = "1.2.840.113635.100.6.1.13"
COMMANDER_APP_SIGNING_ENABLED = False
PRODUCTION_ROLLOUT_GATE = "pending_packaged_same_team_guest_proof"
CEF_PLATFORM_ARM64 = "macosarm64"

SHA1_RE = re.compile(r"^[0-9a-f]{40}$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")

# Thin arm64 Mach-O constants (mirrors crates/agent/src/macos/app_sign.rs).
MH_MAGIC_64_LE = 0xFEEDFACF
CPU_TYPE_ARM64 = 0x0100000C
CPU_SUBTYPE_ARM64_ALL = 0
MH_DYLIB = 6
LC_SEGMENT_64 = 0x19
LC_CODE_SIGNATURE = 0x1D
CSMAGIC_EMBEDDED_SIGNATURE = 0xFADE0CC0
ARM64_PAGE_SIZE = 16 * 1024

# Real empirically derived bounds for the standalone CEF framework + redistribution notices ALONE
# (framework 341,857,302 B + notices 5,308,800 B = 347,166,102 B unsigned / ~349 MiB signed;
# DEFLATE ZIP ~148.5 MiB unsigned / ~149-152 MiB signed).
MAX_CEF_UPSTREAM_TAR_BZ2_BYTES = 256 * 1024 * 1024     # exact pinned = 134,979,837 bytes
MAX_CEF_TAR_STREAM_BYTES = 512 * 1024 * 1024           # uncompressed tar stream cap
MAX_CEF_FRAMEWORK_EXTRACTED_BYTES = 512 * 1024 * 1024  # exact pinned = 341,857,302 bytes
MAX_RUNTIME_ZIP_BYTES = 256 * 1024 * 1024              # 256 MiB signed/unsigned CEF ZIP cap
MAX_RUNTIME_EXTRACTED_BYTES = 512 * 1024 * 1024        # 512 MiB extracted CEF runtime cap
MAX_RUNTIME_ARCHIVE_ENTRIES = 2048                     # exact pinned unsigned = 460, signed = 462
MAX_ZIP_CENTRAL_DIR_BYTES = 32 * 1024 * 1024
FIXED_ZIP_TIMESTAMP = (2026, 1, 1, 0, 0, 0)
CANONICAL_MTIME = 1_767_225_600                        # 2026-01-01T00:00:00Z (post-1980 ZIP-safe)

# Canonical Apple versioned-framework symlink map (ONLY permitted if a future pin explicitly
# declares layout == "versioned"; pinned CEF 156.0.26 is empirically "shallow" with 0 symlinks).
CANONICAL_VERSIONED_FRAMEWORK_SYMLINKS: dict[str, str] = {
    "Versions/Current": "A",
    "Chromium Embedded Framework": "Versions/Current/Chromium Embedded Framework",
    "Libraries": "Versions/Current/Libraries",
    "Resources": "Versions/Current/Resources",
}

DISALLOWED_NESTED_BUNDLE_SUFFIXES = (
    ".app",
    ".xpc",
    ".framework",
    ".appex",
    ".plugin",
    ".kext",
    ".qlgenerator",
    ".mdimporter",
)


class RuntimeContractError(ValueError):
    """Fail-closed validation or contract error."""


@dataclasses.dataclass(frozen=True)
class FrameworkNativeBinarySpec:
    rel_path: str
    signing_identifier: str
    macho_filetype: int
    expected_bytes: int
    expected_sha256: str


@dataclasses.dataclass(frozen=True)
class RedistributionNoticeSpec:
    tar_rel_path: str
    bundle_rel_path: str
    expected_bytes: int
    expected_sha256: str


@dataclasses.dataclass(frozen=True)
class UpstreamFrameworkInventory:
    cef_version: str
    platform: str
    archive_sha256: str
    layout: str  # "shallow" or "versioned"
    expected_entry_count: int
    expected_dir_count: int
    expected_file_count: int
    expected_symlink_count: int
    expected_extracted_bytes: int
    observed_framework_zip_deflate_bytes: int
    min_runtime_zip_bytes: int
    framework_info_plist: dict[str, str]
    native_binaries: tuple[FrameworkNativeBinarySpec, ...]
    required_resource_files: tuple[str, ...]
    allowed_symlinks: dict[str, str]
    redistribution_notices: tuple[RedistributionNoticeSpec, ...]


# Empirically verified inventory from pinned upstream archive
# `cef_binary_156.0.26+g8ea0c73+chromium-156.0.8078.88_macosarm64_minimal.tar.bz2`
# (134,979,837 bytes; sha1 ca4fafe7a9c52d9f28200bb8713971a9662b891c;
# sha256 6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6).
KNOWN_UPSTREAM_PINS: dict[tuple[str, str, str], UpstreamFrameworkInventory] = {
    (
        "156.0.26+g8ea0c73+chromium-156.0.8078.88",
        "macosarm64",
        "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6",
    ): UpstreamFrameworkInventory(
        cef_version="156.0.26+g8ea0c73+chromium-156.0.8078.88",
        platform="macosarm64",
        archive_sha256="6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6",
        layout="shallow",
        expected_entry_count=455,
        expected_dir_count=223,
        expected_file_count=232,
        expected_symlink_count=0,
        expected_extracted_bytes=341_857_302,
        observed_framework_zip_deflate_bytes=147_802_081,
        min_runtime_zip_bytes=140_000_000,
        framework_info_plist={
            "CFBundleIdentifier": "org.cef.framework",
            "CFBundleExecutable": "Chromium Embedded Framework",
            "CFBundlePackageType": "FMWK",
            "CFBundleShortVersionString": "156.0.26.0",
            "CFBundleVersion": "26.0",
        },
        native_binaries=(
            FrameworkNativeBinarySpec(
                rel_path="Libraries/libcef_sandbox.dylib",
                signing_identifier="org.cef.framework.libcef_sandbox",
                macho_filetype=MH_DYLIB,
                expected_bytes=69_200,
                expected_sha256="92d4a6c350ed091db3e158e496e5b3b0628200e7094c3759f669de5841df3c42",
            ),
            FrameworkNativeBinarySpec(
                rel_path="Libraries/libvk_swiftshader.dylib",
                signing_identifier="org.cef.framework.libvk_swiftshader",
                macho_filetype=MH_DYLIB,
                expected_bytes=16_376_112,
                expected_sha256="ea43abacc6a514398543887d8acca7831a78402120214255968181cb0cfd7b91",
            ),
            FrameworkNativeBinarySpec(
                rel_path="Libraries/libvulkan.dylib",
                signing_identifier="org.cef.framework.libvulkan",
                macho_filetype=MH_DYLIB,
                expected_bytes=499_488,
                expected_sha256="e1f8eeebbc2793d755834000971ce7896d0ece265090789df04aacd81856d2fc",
            ),
            FrameworkNativeBinarySpec(
                rel_path="Chromium Embedded Framework",
                signing_identifier="org.cef.framework",
                macho_filetype=MH_DYLIB,
                expected_bytes=238_066_432,
                expected_sha256="69018c24a13208f132103d583bd8b5b528975f4ca82539ef2afe8030c693ecaf",
            ),
        ),
        required_resource_files=(
            "Libraries/vk_swiftshader_icd.json",
            "Resources/Info.plist",
            "Resources/chrome_100_percent.pak",
            "Resources/chrome_200_percent.pak",
            "Resources/gpu_shader_cache.bin",
            "Resources/icudtl.dat",
            "Resources/resources.pak",
            "Resources/v8_context_snapshot.arm64.bin",
        ),
        allowed_symlinks={},
        redistribution_notices=(
            RedistributionNoticeSpec(
                tar_rel_path="LICENSE.txt",
                bundle_rel_path="notices/LICENSE.txt",
                expected_bytes=1_662,
                expected_sha256="058c3827ffb827ff3edda471ae7e1bb1d1aa5931985f0126043ccd33409e792f",
            ),
            RedistributionNoticeSpec(
                tar_rel_path="CREDITS.html",
                bundle_rel_path="notices/CREDITS.html",
                expected_bytes=5_299_626,
                expected_sha256="8de6e17eb43cce00aea049179433608219423bb2bf41d34c6e651015a88e6d6a",
            ),
            RedistributionNoticeSpec(
                tar_rel_path="README.txt",
                bundle_rel_path="notices/README.txt",
                expected_bytes=7_512,
                expected_sha256="033e6018f28ab88f1577a5bc42a01afc0dd270db8a3f1bbf590847ff9e058660",
            ),
        ),
    )
}


@dataclasses.dataclass(frozen=True)
class DerivedCefPin:
    cef_crate_version: str
    cef_version: str
    cef_cdn: str
    platform: str
    archive_file: str
    archive_url: str
    archive_bytes: int
    archive_sha1: str
    archive_sha256: str
    top_dir: str
    framework_name: str
    package_root_name: str
    inventory: UpstreamFrameworkInventory


def package_root_name_for(cef_version: str, platform: str) -> str:
    return f"conn-cef-{cef_version}-{platform}"


def designated_requirement_for(identifier: str) -> str:
    """Strict Apple Developer ID designated requirement matching crates/proto/src/macos_signing.rs."""
    return (
        f'anchor apple generic and identifier "{identifier}" '
        f"and certificate 1[field.{DEVELOPER_ID_CA_OID}] exists "
        f"and certificate leaf[field.{DEVELOPER_ID_APPLICATION_OID}] exists "
        f'and certificate leaf[subject.OU] = "{TRUSTED_TEAM_ID}"'
    )


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha1_and_sha256_file(path: Path) -> tuple[int, str, str]:
    h1 = hashlib.sha1()
    h256 = hashlib.sha256()
    total = 0
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(1024 * 1024)
            if not chunk:
                break
            total += len(chunk)
            h1.update(chunk)
            h256.update(chunk)
    return total, h1.hexdigest(), h256.hexdigest()


def default_gpui_root() -> Path:
    return Path(__file__).resolve().parent.parent


def _extract_rust_str_const(source: str, name: str, file_label: str) -> str:
    m = re.search(rf'const\s+{re.escape(name)}\s*:\s*&str\s*=\s*"([^"]+)"\s*;', source)
    if not m:
        raise RuntimeContractError(f"missing Rust string constant {name} in {file_label}")
    return m.group(1)


def _extract_archive_entry(archive_rs: str, platform: str) -> dict[str, Any]:
    m = re.search(
        r"const\s+ARCHIVES\s*:\s*&\[Archive\]\s*=\s*&\[(.*?)\]\s*;",
        archive_rs,
        re.DOTALL,
    )
    if not m:
        raise RuntimeContractError("missing ARCHIVES table in conn-web/src/archive.rs")
    entries = re.findall(r"Archive\s*\{(.*?)\}", m.group(1), re.DOTALL)
    for raw in entries:
        plat_m = re.search(r'platform\s*:\s*"([^"]+)"', raw)
        if not plat_m or plat_m.group(1) != platform:
            continue
        file_m = re.search(r'file\s*:\s*"([^"]+)"', raw)
        bytes_m = re.search(r"bytes\s*:\s*([0-9_]+)", raw)
        sha1_m = re.search(r'sha1\s*:\s*"([^"]+)"', raw)
        sha256_m = re.search(r'sha256\s*:\s*"([^"]+)"', raw)
        if not (file_m and bytes_m and sha1_m and sha256_m):
            raise RuntimeContractError(f"incomplete Archive entry for {platform} in archive.rs")
        byte_len = int(bytes_m.group(1).replace("_", ""))
        sha1 = sha1_m.group(1).lower()
        sha256 = sha256_m.group(1).lower()
        if byte_len <= 0:
            raise RuntimeContractError(f"invalid archive byte size for {platform}: {byte_len}")
        if not SHA1_RE.fullmatch(sha1):
            raise RuntimeContractError(f"invalid archive sha1 for {platform}: {sha1!r}")
        if not SHA256_RE.fullmatch(sha256):
            raise RuntimeContractError(f"invalid archive sha256 for {platform}: {sha256!r}")
        return {
            "platform": platform,
            "file": file_m.group(1),
            "bytes": byte_len,
            "sha1": sha1,
            "sha256": sha256,
        }
    raise RuntimeContractError(f"missing {platform} entry in ARCHIVES table in archive.rs")


def _extract_cargo_cef_version(cargo_toml: str) -> str:
    cef_m = re.search(r'(?m)^cef\s*=\s*\{[^}]*version\s*=\s*"([^"]+)"', cargo_toml)
    sys_m = re.search(r'(?m)^cef-dll-sys\s*=\s*\{[^}]*version\s*=\s*"([^"]+)"', cargo_toml)
    if not cef_m or not sys_m:
        raise RuntimeContractError("missing pinned cef / cef-dll-sys versions in Cargo.toml")
    if cef_m.group(1) != sys_m.group(1):
        raise RuntimeContractError(
            f"Cargo.toml cef ({cef_m.group(1)}) != cef-dll-sys ({sys_m.group(1)})"
        )
    if not cef_m.group(1).startswith("="):
        raise RuntimeContractError(
            f"Cargo.toml cef version must be exact-pinned with '=' (got {cef_m.group(1)!r})"
        )
    return cef_m.group(1)


def _inventory_from_dict(data: dict[str, Any], cef_version: str, archive_sha256: str) -> UpstreamFrameworkInventory:
    layout = data.get("layout")
    if layout not in ("shallow", "versioned"):
        raise RuntimeContractError(f"unsupported framework layout {layout!r}")
    allowed_symlinks = dict(data.get("allowed_symlinks") or {})
    if layout == "shallow" and allowed_symlinks:
        raise RuntimeContractError("shallow framework layout cannot declare allowed_symlinks")
    if layout == "versioned":
        for link_rel, target in allowed_symlinks.items():
            if CANONICAL_VERSIONED_FRAMEWORK_SYMLINKS.get(link_rel) != target:
                raise RuntimeContractError(
                    f"non-canonical versioned framework symlink {link_rel!r} -> {target!r}"
                )
    natives = []
    for item in data.get("native_binaries") or []:
        filetype = int(item["macho_filetype"])
        if filetype != MH_DYLIB:
            raise RuntimeContractError(f"framework native binary must be MH_DYLIB, got {filetype}")
        sha = str(item["expected_sha256"]).lower()
        if not SHA256_RE.fullmatch(sha):
            raise RuntimeContractError(f"invalid native binary sha256: {sha!r}")
        natives.append(
            FrameworkNativeBinarySpec(
                rel_path=str(item["rel_path"]),
                signing_identifier=str(item["signing_identifier"]),
                macho_filetype=filetype,
                expected_bytes=int(item["expected_bytes"]),
                expected_sha256=sha,
            )
        )
    if not natives:
        raise RuntimeContractError("framework inventory must declare at least one native binary")

    notices = []
    for item in data.get("redistribution_notices") or []:
        nsha = str(item["expected_sha256"]).lower()
        if not SHA256_RE.fullmatch(nsha):
            raise RuntimeContractError(f"invalid redistribution notice sha256: {nsha!r}")
        notices.append(
            RedistributionNoticeSpec(
                tar_rel_path=str(item["tar_rel_path"]),
                bundle_rel_path=str(item["bundle_rel_path"]),
                expected_bytes=int(item["expected_bytes"]),
                expected_sha256=nsha,
            )
        )
    if not notices:
        raise RuntimeContractError("framework inventory must declare upstream redistribution notices")

    return UpstreamFrameworkInventory(
        cef_version=cef_version,
        platform=CEF_PLATFORM_ARM64,
        archive_sha256=archive_sha256,
        layout=layout,
        expected_entry_count=int(data["expected_entry_count"]),
        expected_dir_count=int(data["expected_dir_count"]),
        expected_file_count=int(data["expected_file_count"]),
        expected_symlink_count=int(data.get("expected_symlink_count", len(allowed_symlinks))),
        expected_extracted_bytes=int(data["expected_extracted_bytes"]),
        observed_framework_zip_deflate_bytes=int(data.get("observed_framework_zip_deflate_bytes", 0)),
        min_runtime_zip_bytes=int(data.get("min_runtime_zip_bytes", 22)),
        framework_info_plist=dict(data["framework_info_plist"]),
        native_binaries=tuple(natives),
        required_resource_files=tuple(data.get("required_resource_files") or ()),
        allowed_symlinks=allowed_symlinks,
        redistribution_notices=tuple(notices),
    )


def derive_cef_pin(
    gpui_root: Path | None = None,
    *,
    inventory_override: UpstreamFrameworkInventory | None = None,
) -> DerivedCefPin:
    """Derive and cross-check exact pinned CEF identity directly from conn-web sources."""
    root = (gpui_root or default_gpui_root()).resolve()
    cargo_path = root / "Cargo.toml"
    lib_path = root / "crates" / "conn-web" / "src" / "lib.rs"
    archive_path = root / "crates" / "conn-web" / "src" / "archive.rs"
    for req in (cargo_path, lib_path, archive_path):
        if not req.is_file():
            raise RuntimeContractError(f"missing required conn-web source file: {req}")

    cargo_text = cargo_path.read_text(encoding="utf-8")
    lib_text = lib_path.read_text(encoding="utf-8")
    archive_text = archive_path.read_text(encoding="utf-8")

    cef_crate_version = _extract_cargo_cef_version(cargo_text)
    lib_cef_version = _extract_rust_str_const(lib_text, "CEF_VERSION", "conn-web/src/lib.rs")
    archive_cef_version = _extract_rust_str_const(archive_text, "CEF_VERSION", "conn-web/src/archive.rs")
    if lib_cef_version != archive_cef_version:
        raise RuntimeContractError(
            f"CEF_VERSION drift: lib.rs ({lib_cef_version}) != archive.rs ({archive_cef_version})"
        )

    cef_cdn = _extract_rust_str_const(archive_text, "CEF_CDN", "conn-web/src/archive.rs")
    framework_name = _extract_rust_str_const(archive_text, "FRAMEWORK_NAME", "conn-web/src/archive.rs")
    archive_entry = _extract_archive_entry(archive_text, CEF_PLATFORM_ARM64)

    archive_file = archive_entry["file"]
    if not archive_file.endswith(".tar.bz2"):
        raise RuntimeContractError(f"unexpected CEF archive extension: {archive_file!r}")
    if archive_cef_version not in archive_file:
        raise RuntimeContractError(
            f"CEF archive filename {archive_file!r} does not contain CEF_VERSION {archive_cef_version!r}"
        )
    top_dir = archive_file[: -len(".tar.bz2")]
    archive_url = f"{cef_cdn}/{archive_file.replace('+', '%2B')}"

    pin_key = (archive_cef_version, CEF_PLATFORM_ARM64, archive_entry["sha256"])
    if inventory_override is not None:
        inventory = inventory_override
    elif pin_key in KNOWN_UPSTREAM_PINS:
        inventory = KNOWN_UPSTREAM_PINS[pin_key]
    else:
        raise RuntimeContractError(
            f"no audited native framework inventory for pinned CEF {pin_key!r}; "
            "audit upstream archive and update KNOWN_UPSTREAM_PINS before packaging"
        )

    return DerivedCefPin(
        cef_crate_version=cef_crate_version,
        cef_version=archive_cef_version,
        cef_cdn=cef_cdn,
        platform=CEF_PLATFORM_ARM64,
        archive_file=archive_file,
        archive_url=archive_url,
        archive_bytes=archive_entry["bytes"],
        archive_sha1=archive_entry["sha1"],
        archive_sha256=archive_entry["sha256"],
        top_dir=top_dir,
        framework_name=framework_name,
        package_root_name=package_root_name_for(archive_cef_version, CEF_PLATFORM_ARM64),
        inventory=inventory,
    )


# ---------------------------------------------------------------------------
# Mach-O inspection and original-vs-stripped equivalence (mirrors app_sign.rs)
# ---------------------------------------------------------------------------

def is_macho_header(data: bytes) -> bool:
    if len(data) < 4:
        return False
    magic_be = struct.unpack(">I", data[:4])[0]
    if magic_be in (0xFEEDFACE, 0xCEFAEDFE, 0xFEEDFACF, 0xCFFAEDFE, 0xCAFEBABF, 0xBFBAFECA):
        return True
    if magic_be in (0xCAFEBABE, 0xBEBAFECA) and len(data) >= 8:
        nfat = struct.unpack(">I" if magic_be == 0xCAFEBABE else "<I", data[4:8])[0]
        return 1 <= nfat <= 32
    return False


def parse_thin_arm64_macho(data: bytes) -> dict[str, Any] | None:
    if len(data) < 32:
        return None
    magic, cputype, cpusubtype, filetype, ncmds, sizeofcmds, flags, reserved = struct.unpack(
        "<IIIIIIII", data[:32]
    )
    if magic != MH_MAGIC_64_LE or cputype != CPU_TYPE_ARM64 or cpusubtype != CPU_SUBTYPE_ARM64_ALL:
        return None
    header_end = 32 + sizeofcmds
    if header_end > len(data):
        return None
    off = 32
    linkedit = None
    code_sig = None
    segment_end = 0
    vm_end = 0
    for idx in range(ncmds):
        if off + 8 > header_end:
            return None
        cmd, cmdsize = struct.unpack("<II", data[off : off + 8])
        if cmdsize < 8 or (cmdsize % 8) != 0 or off + cmdsize > header_end:
            return None
        if cmd == LC_SEGMENT_64:
            if cmdsize < 72:
                return None
            segname = data[off + 8 : off + 24]
            vmaddr, vmsize, fileoff, filesize, maxprot, initprot, nsects, segflags = struct.unpack(
                "<QQQQIIII", data[off + 24 : off + 72]
            )
            if cmdsize != 72 + nsects * 80:
                return None
            end_off = fileoff + filesize
            if fileoff != segment_end or (fileoff % ARM64_PAGE_SIZE) != 0 or end_off > len(data):
                return None
            if vmaddr < vm_end or (vmaddr % ARM64_PAGE_SIZE) != 0 or vmsize < filesize:
                return None
            vm_end = vmaddr + vmsize
            segment_end = end_off
            if segname == b"__LINKEDIT\x00\x00\x00\x00\x00\x00":
                if linkedit is not None or cmdsize != 72 or initprot != 1 or (maxprot & 1) == 0:
                    return None
                linkedit = {
                    "cmd_offset": off,
                    "vmaddr": vmaddr,
                    "vmsize": vmsize,
                    "fileoff": fileoff,
                    "filesize": filesize,
                }
        elif cmd == LC_CODE_SIGNATURE:
            if cmdsize != 16 or idx != ncmds - 1 or off + cmdsize != header_end:
                return None
            sig_off, sig_size = struct.unpack("<II", data[off + 8 : off + 16])
            code_sig = {
                "cmd_offset": off,
                "dataoff": sig_off,
                "datasize": sig_size,
            }
        off += cmdsize
    if off != header_end:
        return None
    return {
        "filetype": filetype,
        "ncmds": ncmds,
        "sizeofcmds": sizeofcmds,
        "flags": flags,
        "reserved": reserved,
        "header_end": header_end,
        "linkedit": linkedit,
        "code_signature": code_sig,
    }


def _strip_embedded_signature(data: bytes) -> tuple[bytes, dict[str, int] | None]:
    parsed = parse_thin_arm64_macho(data)
    if parsed is None:
        raise RuntimeContractError("binary is not a valid thin arm64 Mach-O")
    sig = parsed["code_signature"]
    if sig is None:
        return data, None
    linkedit = parsed["linkedit"]
    if linkedit is None:
        raise RuntimeContractError("signed thin arm64 Mach-O missing __LINKEDIT segment")
    if linkedit["fileoff"] + linkedit["filesize"] != len(data):
        raise RuntimeContractError("signed thin arm64 Mach-O __LINKEDIT does not reach EOF")
    sig_off = sig["dataoff"]
    sig_size = sig["datasize"]
    if sig_size < 12 or sig_off + sig_size != len(data) or sig_off < linkedit["fileoff"] or (sig_off % 16) != 0:
        raise RuntimeContractError("invalid LC_CODE_SIGNATURE bounds in thin arm64 Mach-O")

    magic_sb, used_sb, blob_count = struct.unpack(">III", data[sig_off : sig_off + 12])
    if magic_sb != CSMAGIC_EMBEDDED_SIGNATURE or blob_count == 0 or used_sb < 12 + blob_count * 8 or used_sb > sig_size:
        raise RuntimeContractError("malformed SuperBlob in LC_CODE_SIGNATURE")

    stripped_len = sig_off
    pad_limit = max(linkedit["fileoff"], sig_off - 15)
    while stripped_len > pad_limit and data[stripped_len - 1] == 0:
        stripped_len -= 1
    if ((stripped_len + 15) & ~15) != sig_off:
        stripped_len = sig_off

    out = bytearray(data[:stripped_len])
    header_end = parsed["header_end"]
    struct.pack_into("<I", out, 16, parsed["ncmds"] - 1)
    struct.pack_into("<I", out, 20, parsed["sizeofcmds"] - 16)
    out[sig["cmd_offset"] : header_end] = b"\x00" * 16
    new_linkedit_filesize = stripped_len - linkedit["fileoff"]
    rounded_vmsize = ((new_linkedit_filesize + ARM64_PAGE_SIZE - 1) // ARM64_PAGE_SIZE) * ARM64_PAGE_SIZE
    struct.pack_into("<Q", out, linkedit["cmd_offset"] + 32, rounded_vmsize)
    struct.pack_into("<Q", out, linkedit["cmd_offset"] + 48, new_linkedit_filesize)
    return bytes(out), {
        "vm_size_offset": linkedit["cmd_offset"] + 32,
        "slot_start": sig_off,
        "padding_start": sig_off + used_sb,
        "stripped_len": stripped_len,
    }


def _strip_at_exact_len(data: bytes, target_stripped_len: int) -> tuple[bytes, dict[str, int]]:
    parsed = parse_thin_arm64_macho(data)
    if parsed is None or parsed["code_signature"] is None or parsed["linkedit"] is None:
        raise RuntimeContractError("signed Mach-O missing __LINKEDIT or LC_CODE_SIGNATURE")
    sig = parsed["code_signature"]
    linkedit = parsed["linkedit"]
    sig_off = sig["dataoff"]
    sig_size = sig["datasize"]
    aligned = (target_stripped_len + 15) & ~15
    if (
        sig_off != aligned
        or sig_size < 12
        or sig_off + sig_size != len(data)
        or any(b != 0 for b in data[target_stripped_len:sig_off])
    ):
        raise RuntimeContractError("signed Mach-O LC_CODE_SIGNATURE alignment/padding mismatch")
    magic_sb, used_sb, blob_count = struct.unpack(">III", data[sig_off : sig_off + 12])
    if magic_sb != CSMAGIC_EMBEDDED_SIGNATURE or blob_count == 0 or used_sb < 12 + blob_count * 8 or used_sb > sig_size:
        raise RuntimeContractError("malformed SuperBlob in signed Mach-O")
    out = bytearray(data[:target_stripped_len])
    header_end = parsed["header_end"]
    struct.pack_into("<I", out, 16, parsed["ncmds"] - 1)
    struct.pack_into("<I", out, 20, parsed["sizeofcmds"] - 16)
    out[sig["cmd_offset"] : header_end] = b"\x00" * 16
    new_filesize = target_stripped_len - linkedit["fileoff"]
    rounded_vmsize = ((new_filesize + ARM64_PAGE_SIZE - 1) // ARM64_PAGE_SIZE) * ARM64_PAGE_SIZE
    struct.pack_into("<Q", out, linkedit["cmd_offset"] + 32, rounded_vmsize)
    struct.pack_into("<Q", out, linkedit["cmd_offset"] + 48, new_filesize)
    return bytes(out), {
        "vm_size_offset": linkedit["cmd_offset"] + 32,
        "slot_start": sig_off,
        "padding_start": sig_off + used_sb,
    }


def same_arm64_macho_after_signing(
    unsigned_bytes: bytes,
    signed_bytes: bytes,
    *,
    expected_filetype: int = MH_DYLIB,
) -> bool:
    """Verify `signed_bytes` equals `unsigned_bytes` modulo a valid trailing LC_CODE_SIGNATURE."""
    u_parsed = parse_thin_arm64_macho(unsigned_bytes)
    s_parsed = parse_thin_arm64_macho(signed_bytes)
    if (
        u_parsed is None
        or s_parsed is None
        or u_parsed["filetype"] != expected_filetype
        or s_parsed["filetype"] != expected_filetype
        or s_parsed["code_signature"] is None
    ):
        return False

    try:
        u_stripped, u_layout = _strip_embedded_signature(unsigned_bytes)
        s_stripped, s_layout = _strip_at_exact_len(signed_bytes, len(u_stripped))
    except RuntimeContractError:
        return False

    if len(u_stripped) != len(s_stripped):
        return False
    if u_layout is not None:
        if (
            u_layout["slot_start"] != s_layout["slot_start"]
            or u_layout["vm_size_offset"] != s_layout["vm_size_offset"]
        ):
            return False
        if any(b != 0 for b in unsigned_bytes[u_layout["padding_start"] :]):
            return False
        for i in range(s_layout["padding_start"], len(signed_bytes)):
            b = signed_bytes[i]
            if b != 0 and (i >= len(unsigned_bytes) or unsigned_bytes[i] != b):
                return False
    else:
        if any(b != 0 for b in signed_bytes[s_layout["padding_start"] :]):
            return False

    vm_off = s_layout["vm_size_offset"]
    return u_stripped[:vm_off] == s_stripped[:vm_off] and u_stripped[vm_off + 8 :] == s_stripped[vm_off + 8 :]


# ---------------------------------------------------------------------------
# Path, mode, symlink, and archive safety validation
# ---------------------------------------------------------------------------

def validate_relative_path(raw: str, *, allow_empty: bool = False) -> str:
    if "\x00" in raw or "\\" in raw:
        raise RuntimeContractError(f"unsafe path character in {raw!r}")
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in raw):
        raise RuntimeContractError(f"control character in path {raw!r}")
    if raw.startswith("/"):
        raise RuntimeContractError(f"absolute path not allowed: {raw!r}")
    norm = raw.rstrip("/")
    if not norm:
        if allow_empty:
            return ""
        raise RuntimeContractError(f"empty archive path: {raw!r}")
    for seg in norm.split("/"):
        if seg in ("", ".", "..", "__MACOSX", ".DS_Store") or seg.startswith("._"):
            raise RuntimeContractError(f"unsafe or disallowed path segment {seg!r} in {raw!r}")
    return norm


def validate_unix_mode(label: str, mode: int, *, is_dir: bool, is_symlink: bool = False) -> int:
    perm = mode & 0o7777
    if (perm & 0o7000) != 0:
        raise RuntimeContractError(f"{label}: setuid/setgid/sticky mode 0o{perm:o} is not allowed")
    if is_symlink:
        return perm
    if (perm & 0o022) != 0:
        raise RuntimeContractError(f"{label}: group/world-writable mode 0o{perm:o} is not allowed")
    if is_dir:
        if (perm & 0o777) != 0o755:
            raise RuntimeContractError(f"{label}: directory mode 0o{perm:o}, expected 0o755")
    else:
        if (perm & 0o444) != 0o444:
            raise RuntimeContractError(f"{label}: file mode 0o{perm:o} is not world-readable")
    return perm


def _resolve_relative_confined(link_rel: str, target: str) -> str:
    if not target or target.startswith("/") or "\x00" in target or "\\" in target:
        raise RuntimeContractError(f"symlink {link_rel!r} has unsafe/absolute target {target!r}")
    resolved: list[str] = list(link_rel.split("/")[:-1])
    for seg in target.split("/"):
        if seg in ("", "."):
            continue
        if seg == "..":
            if not resolved:
                raise RuntimeContractError(f"symlink {link_rel!r} -> {target!r} escapes framework root")
            resolved.pop()
        else:
            resolved.append(seg)
    if not resolved:
        raise RuntimeContractError(f"symlink {link_rel!r} -> {target!r} points at framework root")
    return "/".join(resolved)


def validate_framework_symlinks(
    symlinks: dict[str, str],
    dirs: set[str],
    files: set[str],
    *,
    layout: str,
    allowed_symlinks: dict[str, str],
) -> None:
    """Enforce strict symlink confinement inside Chromium Embedded Framework.framework."""
    if layout == "shallow":
        if symlinks:
            first = sorted(symlinks)[0]
            raise RuntimeContractError(
                f"unexpected symlink in shallow CEF framework: {first!r} -> {symlinks[first]!r}"
            )
        return
    if layout != "versioned":
        raise RuntimeContractError(f"unsupported framework layout {layout!r}")

    expected_keys = set(allowed_symlinks.keys())
    actual_keys = set(symlinks.keys())
    if actual_keys != expected_keys:
        raise RuntimeContractError(
            f"versioned framework symlink set mismatch: extra={sorted(actual_keys - expected_keys)}, "
            f"missing={sorted(expected_keys - actual_keys)}"
        )

    for link_rel, target in sorted(symlinks.items()):
        want = allowed_symlinks[link_rel]
        if target != want:
            raise RuntimeContractError(
                f"framework symlink {link_rel!r} target {target!r} != expected {want!r}"
            )
        _resolve_relative_confined(link_rel, target)

    def resolve_full(path: str, depth: int = 0) -> str:
        if depth > 8:
            raise RuntimeContractError(f"framework symlink cycle involving {path!r}")
        parts = path.split("/")
        cur: list[str] = []
        for idx, seg in enumerate(parts):
            cur.append(seg)
            joined = "/".join(cur)
            if joined in symlinks:
                target_resolved = _resolve_relative_confined(joined, symlinks[joined])
                rest = parts[idx + 1 :]
                next_path = f"{target_resolved}/{'/'.join(rest)}" if rest else target_resolved
                return resolve_full(next_path, depth + 1)
        return "/".join(cur)

    for link_rel in sorted(symlinks):
        final_target = resolve_full(link_rel)
        if final_target not in dirs and final_target not in files:
            raise RuntimeContractError(
                f"dangling framework symlink {link_rel!r} resolves to missing {final_target!r}"
            )


def _check_zip_local_header_consistency(raw_zip: bytes, info: zipfile.ZipInfo) -> None:
    off = info.header_offset
    if off < 0 or off + 30 > len(raw_zip):
        raise RuntimeContractError(f"{info.filename!r}: invalid ZIP local header offset")
    if raw_zip[off : off + 4] != b"PK\x03\x04":
        raise RuntimeContractError(f"{info.filename!r}: missing ZIP local header magic")
    flags, method, _, _, _, _, _, name_len, _ = struct.unpack("<HHHHIIIHH", raw_zip[off + 6 : off + 30])
    if off + 30 + name_len > len(raw_zip):
        raise RuntimeContractError(f"{info.filename!r}: truncated ZIP local header filename")
    local_name = raw_zip[off + 30 : off + 30 + name_len].decode("utf-8", errors="strict")
    if local_name != info.filename:
        raise RuntimeContractError(
            f"{info.filename!r}: ZIP local header filename {local_name!r} disagrees with central directory"
        )
    if method != info.compress_type or (flags & 0x1) != (info.flag_bits & 0x1):
        raise RuntimeContractError(f"{info.filename!r}: ZIP local/central flags or compression mismatch")


def _read_zip_safe(
    zip_path: Path,
    *,
    root_name: str,
    max_zip_bytes: int,
    max_extracted_bytes: int,
    max_entries: int,
    allow_symlinks_under: str | None = None,
) -> dict[str, Any]:
    if not zip_path.is_file() or zip_path.is_symlink():
        raise RuntimeContractError(f"ZIP path must be a regular non-symlink file: {zip_path}")
    raw = zip_path.read_bytes()
    if len(raw) < 22 or len(raw) > max_zip_bytes:
        raise RuntimeContractError(f"ZIP size {len(raw)} outside allowed 22..={max_zip_bytes} bytes")
    if raw[:4] != b"PK\x03\x04":
        raise RuntimeContractError("archive missing ZIP local file header magic PK\\x03\\x04")

    zip_sha256 = sha256_bytes(raw)
    dirs: dict[str, int] = {}
    files: dict[str, tuple[int, bytes]] = {}
    symlinks: dict[str, str] = {}
    seen_lower: set[str] = set()
    total_uncompressed = 0

    try:
        zf = zipfile.ZipFile(io.BytesIO(raw), "r")
    except zipfile.BadZipFile as exc:
        raise RuntimeContractError(f"invalid ZIP archive: {exc}") from exc

    with zf:
        infos = zf.infolist()
        if not infos or len(infos) > max_entries:
            raise RuntimeContractError(f"ZIP entry count {len(infos)} outside 1..={max_entries}")
        if len(raw) - zf.start_dir > MAX_ZIP_CENTRAL_DIR_BYTES:
            raise RuntimeContractError("ZIP central directory exceeds size cap")

        root_prefix = f"{root_name}/"
        for info in infos:
            name = info.filename
            if (info.flag_bits & 0x1) != 0:
                raise RuntimeContractError(f"{name!r}: encrypted ZIP entries are forbidden")
            if info.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
                raise RuntimeContractError(f"{name!r}: unsupported ZIP compression method {info.compress_type}")
            if info.create_system != 3:
                raise RuntimeContractError(f"{name!r}: ZIP member lacks Unix create_system (got {info.create_system})")
            _check_zip_local_header_consistency(raw, info)

            unix_mode = info.external_attr >> 16
            ftype = unix_mode & 0o170000
            is_dir = ftype == stat.S_IFDIR
            is_reg = ftype == stat.S_IFREG
            is_sym = ftype == stat.S_IFLNK
            if not (is_dir or is_reg or is_sym):
                raise RuntimeContractError(f"{name!r}: disallowed Unix file type 0o{ftype:o}")
            if is_dir and info.file_size != 0:
                raise RuntimeContractError(f"{name!r}: directory entry carries non-zero data")
            if not is_dir and name.endswith("/"):
                raise RuntimeContractError(f"{name!r}: non-directory entry ends with '/'")

            norm = validate_relative_path(name)
            if norm != root_name and not norm.startswith(root_prefix):
                raise RuntimeContractError(f"{norm!r}: entry sits outside {root_name}/")
            low = norm.lower()
            if low in seen_lower:
                raise RuntimeContractError(f"{norm!r}: duplicate or case-colliding ZIP entry")
            seen_lower.add(low)

            perm = validate_unix_mode(norm, unix_mode, is_dir=is_dir, is_symlink=is_sym)
            if norm == root_name:
                if not is_dir:
                    raise RuntimeContractError(f"{root_name!r}: root entry must be a directory")
                continue

            rel = norm[len(root_prefix) :]
            parts = rel.split("/")
            for i in range(1, len(parts)):
                parent = "/".join(parts[:i])
                if parent in files or parent in symlinks:
                    raise RuntimeContractError(f"{rel!r}: collides with non-directory ancestor {parent!r}")
                dirs.setdefault(parent, 0o755)

            if is_dir:
                if rel in files or rel in symlinks:
                    raise RuntimeContractError(f"{rel!r}: directory collides with file/symlink")
                dirs[rel] = perm
            elif is_sym:
                if allow_symlinks_under is None or not rel.startswith(allow_symlinks_under):
                    raise RuntimeContractError(f"{rel!r}: symlink ZIP members are not permitted here")
                if rel in dirs or rel in files:
                    raise RuntimeContractError(f"{rel!r}: symlink collides with existing entry")
                target_bytes = zf.read(info)
                total_uncompressed += len(target_bytes)
                if total_uncompressed > max_extracted_bytes:
                    raise RuntimeContractError(f"ZIP extracted bytes exceed cap {max_extracted_bytes}")
                symlinks[rel] = target_bytes.decode("utf-8", errors="strict")
            else:
                if rel in dirs or rel in symlinks:
                    raise RuntimeContractError(f"{rel!r}: file collides with existing dir/symlink")
                remaining = max_extracted_bytes - total_uncompressed
                if info.file_size > remaining:
                    raise RuntimeContractError(f"ZIP extracted bytes exceed cap {max_extracted_bytes}")
                buf = bytearray()
                with zf.open(info, "r") as member_fh:
                    while True:
                        chunk = member_fh.read(min(256 * 1024, remaining - len(buf) + 1))
                        if not chunk:
                            break
                        buf.extend(chunk)
                        if len(buf) > remaining:
                            raise RuntimeContractError(f"ZIP extracted bytes exceed cap {max_extracted_bytes}")
                data = bytes(buf)
                if len(data) != info.file_size:
                    raise RuntimeContractError(f"{rel!r}: decompressed size mismatch")
                total_uncompressed += len(data)
                files[rel] = (perm, data)

    return {
        "zip_bytes": len(raw),
        "zip_sha256": zip_sha256,
        "entry_count": len(infos),
        "extracted_bytes": total_uncompressed,
        "dirs": dirs,
        "files": files,
        "symlinks": symlinks,
    }


def _read_tree_safe(
    root_dir: Path,
    *,
    root_name: str,
    max_extracted_bytes: int,
    max_entries: int,
    allow_symlinks_under: str | None = None,
) -> dict[str, Any]:
    if root_dir.name != root_name:
        raise RuntimeContractError(f"package root dir {root_dir.name!r} != expected {root_name!r}")
    st_root = os.lstat(root_dir)
    if not stat.S_ISDIR(st_root.st_mode):
        raise RuntimeContractError(f"package root path is not a real directory: {root_dir}")
    validate_unix_mode(root_name, st_root.st_mode, is_dir=True)

    dirs: dict[str, int] = {}
    files: dict[str, tuple[int, bytes]] = {}
    symlinks: dict[str, str] = {}
    seen_lower: set[str] = {root_name.lower()}
    entry_count = 1
    total_bytes = 0

    for cur_root, dirnames, filenames in os.walk(root_dir, topdown=True, followlinks=False):
        dirnames.sort()
        filenames.sort()
        cur_p = Path(cur_root)
        real_dirnames: list[str] = []
        for name in dirnames:
            child = cur_p / name
            rel = child.relative_to(root_dir).as_posix()
            validate_relative_path(f"{root_name}/{rel}")
            low = f"{root_name}/{rel}".lower()
            if low in seen_lower:
                raise RuntimeContractError(f"{rel!r}: case-colliding path")
            seen_lower.add(low)
            entry_count += 1
            if entry_count > max_entries:
                raise RuntimeContractError(f"package entry count exceeds {max_entries}")
            st = os.lstat(child)
            if stat.S_ISLNK(st.st_mode):
                if allow_symlinks_under is None or not rel.startswith(allow_symlinks_under):
                    raise RuntimeContractError(f"{rel!r}: symlink not permitted")
                symlinks[rel] = os.readlink(child)
            elif stat.S_ISDIR(st.st_mode):
                dirs[rel] = validate_unix_mode(rel, st.st_mode, is_dir=True)
                real_dirnames.append(name)
            else:
                raise RuntimeContractError(f"{rel!r}: unsupported directory entry type")
        dirnames[:] = real_dirnames

        for name in filenames:
            child = cur_p / name
            rel = child.relative_to(root_dir).as_posix()
            validate_relative_path(f"{root_name}/{rel}")
            low = f"{root_name}/{rel}".lower()
            if low in seen_lower:
                raise RuntimeContractError(f"{rel!r}: case-colliding path")
            seen_lower.add(low)
            entry_count += 1
            if entry_count > max_entries:
                raise RuntimeContractError(f"package entry count exceeds {max_entries}")
            st = os.lstat(child)
            if stat.S_ISLNK(st.st_mode):
                if allow_symlinks_under is None or not rel.startswith(allow_symlinks_under):
                    raise RuntimeContractError(f"{rel!r}: symlink not permitted")
                symlinks[rel] = os.readlink(child)
            elif stat.S_ISREG(st.st_mode):
                if st.st_nlink != 1:
                    raise RuntimeContractError(f"{rel!r}: hardlinked file (nlink={st.st_nlink}) not allowed")
                perm = validate_unix_mode(rel, st.st_mode, is_dir=False)
                data = child.read_bytes()
                total_bytes += len(data)
                if total_bytes > max_extracted_bytes:
                    raise RuntimeContractError(f"package extracted bytes exceed cap {max_extracted_bytes}")
                files[rel] = (perm, data)
            else:
                raise RuntimeContractError(f"{rel!r}: non-regular file type not allowed")

    return {
        "zip_bytes": None,
        "zip_sha256": None,
        "entry_count": entry_count,
        "extracted_bytes": total_bytes,
        "dirs": dirs,
        "files": files,
        "symlinks": symlinks,
    }


# ---------------------------------------------------------------------------
# Single Stable Input: Verified Pinned Upstream CEF `.tar.bz2`
# ---------------------------------------------------------------------------

def inspect_cef_upstream_archive(archive_path: Path, pin: DerivedCefPin) -> dict[str, Any]:
    """Verify pinned upstream CEF `.tar.bz2` digest, archive safety, framework, and notices."""
    if not archive_path.is_file() or archive_path.is_symlink():
        raise RuntimeContractError(f"CEF archive must be a regular non-symlink file: {archive_path}")
    actual_bytes, actual_sha1, actual_sha256 = sha1_and_sha256_file(archive_path)
    if actual_bytes > MAX_CEF_UPSTREAM_TAR_BZ2_BYTES or actual_bytes != pin.archive_bytes:
        raise RuntimeContractError(
            f"CEF archive size mismatch: got {actual_bytes}, expected pinned {pin.archive_bytes}"
        )
    if actual_sha1 != pin.archive_sha1:
        raise RuntimeContractError(
            f"CEF archive SHA-1 mismatch: got {actual_sha1}, expected pinned {pin.archive_sha1}"
        )
    if actual_sha256 != pin.archive_sha256:
        raise RuntimeContractError(
            f"CEF archive SHA-256 mismatch: got {actual_sha256}, expected pinned {pin.archive_sha256}"
        )

    inv = pin.inventory
    fw_prefix = f"{pin.top_dir}/Release/{pin.framework_name}"
    notice_tar_map = {
        f"{pin.top_dir}/{spec.tar_rel_path}": spec for spec in inv.redistribution_notices
    }
    dirs: set[str] = set()
    files: dict[str, tuple[int, bytes]] = {}
    notice_files: dict[str, bytes] = {}
    symlinks: dict[str, str] = {}
    seen_fw_lower: set[str] = set()
    total_tar_bytes = 0
    fw_extracted_bytes = 0
    fw_root_seen = False

    try:
        tf = tarfile.open(archive_path, mode="r:bz2")
    except (tarfile.TarError, OSError) as exc:
        raise RuntimeContractError(f"failed to open pinned CEF tar.bz2: {exc}") from exc

    with tf:
        for member in tf:
            raw_name = member.name
            cleaned = raw_name[2:] if raw_name.startswith("./") else raw_name
            norm = validate_relative_path(cleaned, allow_empty=True)
            if not norm:
                continue
            if norm.split("/", 1)[0] != pin.top_dir:
                raise RuntimeContractError(
                    f"CEF tar entry {norm!r} sits outside pinned top dir {pin.top_dir!r}"
                )
            total_tar_bytes += max(0, member.size)
            if total_tar_bytes > MAX_CEF_TAR_STREAM_BYTES:
                raise RuntimeContractError(
                    f"CEF tar uncompressed stream exceeded cap {MAX_CEF_TAR_STREAM_BYTES}"
                )

            if norm in notice_tar_map:
                nspec = notice_tar_map[norm]
                if not member.isreg() or member.issym() or member.islnk():
                    raise RuntimeContractError(
                        f"CEF redistribution notice {nspec.tar_rel_path!r} is not a regular file"
                    )
                if (member.mode & 0o7000) != 0 or (member.mode & 0o111) != 0:
                    raise RuntimeContractError(
                        f"CEF redistribution notice {nspec.tar_rel_path!r} has disallowed mode"
                    )
                if member.size != nspec.expected_bytes:
                    raise RuntimeContractError(
                        f"CEF redistribution notice {nspec.tar_rel_path!r} size mismatch: "
                        f"{member.size} != {nspec.expected_bytes}"
                    )
                ef = tf.extractfile(member)
                if ef is None:
                    raise RuntimeContractError(f"unreadable notice {nspec.tar_rel_path!r}")
                ndata = ef.read(nspec.expected_bytes + 1)
                if len(ndata) != nspec.expected_bytes or is_macho_header(ndata):
                    raise RuntimeContractError(f"invalid payload for notice {nspec.tar_rel_path!r}")
                ndigest = sha256_bytes(ndata)
                if ndigest != nspec.expected_sha256:
                    raise RuntimeContractError(
                        f"CEF redistribution notice {nspec.tar_rel_path!r} SHA-256 mismatch: "
                        f"{ndigest} != {nspec.expected_sha256}"
                    )
                notice_files[nspec.bundle_rel_path] = ndata
                continue

            if norm != fw_prefix and not norm.startswith(f"{fw_prefix}/"):
                continue

            rel = norm[len(fw_prefix) :].lstrip("/")
            if not rel:
                if not member.isdir():
                    raise RuntimeContractError("CEF framework root entry is not a directory")
                fw_root_seen = True
                continue

            low = rel.lower()
            if low in seen_fw_lower:
                raise RuntimeContractError(f"duplicate or case-colliding CEF framework entry: {rel!r}")
            seen_fw_lower.add(low)

            if "_CodeSignature" in rel.split("/"):
                raise RuntimeContractError(f"unexpected _CodeSignature in unsigned CEF framework: {rel!r}")

            if member.isdir():
                if rel in files or rel in symlinks:
                    raise RuntimeContractError(f"CEF framework dir collides with file/symlink: {rel!r}")
                dirs.add(rel)
            elif member.isreg():
                if rel in dirs or rel in symlinks:
                    raise RuntimeContractError(f"CEF framework file collides with dir/symlink: {rel!r}")
                if (member.mode & 0o7000) != 0:
                    raise RuntimeContractError(f"CEF framework file has setuid/setgid/sticky mode: {rel!r}")
                ef = tf.extractfile(member)
                if ef is None:
                    raise RuntimeContractError(f"unreadable regular member in CEF archive: {rel!r}")
                remaining_fw = MAX_CEF_FRAMEWORK_EXTRACTED_BYTES - fw_extracted_bytes
                if member.size > remaining_fw:
                    raise RuntimeContractError(
                        f"CEF framework extracted bytes exceed cap {MAX_CEF_FRAMEWORK_EXTRACTED_BYTES}"
                    )
                data = ef.read(remaining_fw + 1)
                if len(data) > remaining_fw or len(data) != member.size:
                    raise RuntimeContractError(f"CEF framework file size mismatch for {rel!r}")
                fw_extracted_bytes += len(data)
                norm_mode = 0o755 if (member.mode & 0o111) != 0 else 0o644
                files[rel] = (norm_mode, data)
            elif member.issym():
                if rel in dirs or rel in files:
                    raise RuntimeContractError(f"CEF framework symlink collides with existing entry: {rel!r}")
                symlinks[rel] = member.linkname
            elif member.islnk():
                raise RuntimeContractError(f"hardlink forbidden in CEF framework: {rel!r}")
            else:
                raise RuntimeContractError(f"unsupported tar entry type in CEF framework: {rel!r}")

    if not fw_root_seen and not files:
        raise RuntimeContractError("CEF archive did not contain Release/Chromium Embedded Framework.framework")

    for rel in list(files) + list(symlinks) + list(dirs):
        parts = rel.split("/")
        for i in range(1, len(parts)):
            parent = "/".join(parts[:i])
            if parent in files or parent in symlinks:
                raise RuntimeContractError(f"CEF framework ancestor collision at {parent!r}")
            dirs.add(parent)

    expected_notice_paths = {spec.bundle_rel_path for spec in inv.redistribution_notices}
    if set(notice_files.keys()) != expected_notice_paths:
        raise RuntimeContractError(
            "CEF archive missing required upstream redistribution notices: "
            f"{sorted(expected_notice_paths - set(notice_files.keys()))}"
        )

    _validate_framework_contents(dirs=dirs, files=files, symlinks=symlinks, pin=pin, expect_signed=False)

    return {
        "archive_path": str(archive_path),
        "archive_bytes": actual_bytes,
        "archive_sha1": actual_sha1,
        "archive_sha256": actual_sha256,
        "framework_dirs": dirs,
        "framework_files": files,
        "framework_symlinks": symlinks,
        "notice_files": notice_files,
        "framework_entry_count": 1 + len(dirs) + len(files) + len(symlinks),
        "framework_extracted_bytes": fw_extracted_bytes,
        "notices_extracted_bytes": sum(len(v) for v in notice_files.values()),
    }


def _validate_framework_contents(
    *,
    dirs: set[str],
    files: dict[str, tuple[int, bytes]],
    symlinks: dict[str, str],
    pin: DerivedCefPin,
    expect_signed: bool,
    baseline_framework_files: dict[str, bytes] | None = None,
) -> dict[str, dict[str, Any]]:
    inv = pin.inventory
    validate_framework_symlinks(
        symlinks,
        dirs,
        set(files.keys()),
        layout=inv.layout,
        allowed_symlinks=inv.allowed_symlinks,
    )

    native_map = {spec.rel_path: spec for spec in inv.native_binaries}
    seen_natives: dict[str, dict[str, Any]] = {}
    allowed_sig_paths = {"_CodeSignature/CodeResources"} if expect_signed else set()
    if expect_signed and inv.layout == "versioned":
        allowed_sig_paths.add("Versions/A/_CodeSignature/CodeResources")

    extracted_bytes = 0
    non_sig_file_count = 0
    non_sig_dir_count = 1  # framework root itself

    for d in dirs:
        if expect_signed and d in ("_CodeSignature", "Versions/A/_CodeSignature"):
            continue
        if "_CodeSignature" in d.split("/"):
            raise RuntimeContractError(f"unexpected _CodeSignature directory in framework: {d!r}")
        for seg in d.split("/"):
            if seg.lower().endswith(DISALLOWED_NESTED_BUNDLE_SUFFIXES):
                raise RuntimeContractError(f"disallowed nested bundle inside CEF framework: {d!r}")
        non_sig_dir_count += 1

    for rel, (perm, data) in sorted(files.items()):
        if rel in allowed_sig_paths:
            if (perm & 0o111) != 0 or not data:
                raise RuntimeContractError(f"framework {rel}: invalid CodeResources")
            continue
        if "_CodeSignature" in rel.split("/"):
            raise RuntimeContractError(f"unexpected _CodeSignature file in framework: {rel!r}")

        non_sig_file_count += 1
        extracted_bytes += len(data)
        lower = rel.lower()

        if rel in native_map:
            spec = native_map[rel]
            if (perm & 0o777) != 0o755:
                raise RuntimeContractError(f"framework native {rel}: mode 0o{perm:o}, expected 0o755")
            macho = parse_thin_arm64_macho(data)
            if macho is None or macho["filetype"] != spec.macho_filetype:
                raise RuntimeContractError(f"framework native {rel}: expected thin arm64 MH_DYLIB Mach-O")
            digest = sha256_bytes(data)
            if not expect_signed:
                if len(data) != spec.expected_bytes or digest != spec.expected_sha256:
                    raise RuntimeContractError(
                        f"framework native {rel} mismatch: got ({len(data)}, {digest}), "
                        f"expected ({spec.expected_bytes}, {spec.expected_sha256})"
                    )
            else:
                if baseline_framework_files is not None:
                    base = baseline_framework_files.get(rel)
                    if base is None:
                        raise RuntimeContractError(f"missing unsigned baseline for framework native {rel}")
                    if not same_arm64_macho_after_signing(base, data, expected_filetype=spec.macho_filetype):
                        raise RuntimeContractError(
                            f"signed framework native {rel} failed original-vs-stripped Mach-O equivalence"
                        )
                elif macho["code_signature"] is None:
                    raise RuntimeContractError(f"signed framework native {rel} lacks LC_CODE_SIGNATURE")
            seen_natives[rel] = {
                "bytes": len(data),
                "sha256": digest,
                "signing_identifier": spec.signing_identifier,
            }
        else:
            if (perm & 0o111) != 0:
                raise RuntimeContractError(
                    f"framework non-native file {rel} has unexpected execute mode 0o{perm:o}"
                )
            if lower.endswith((".dylib", ".so")):
                raise RuntimeContractError(f"unauthorized shared library in CEF framework: {rel!r}")
            if is_macho_header(data):
                raise RuntimeContractError(f"unauthorized Mach-O binary in CEF framework: {rel!r}")
            if expect_signed and baseline_framework_files is not None:
                if baseline_framework_files.get(rel) != data:
                    raise RuntimeContractError(f"signed framework mutated non-Mach-O file: {rel!r}")

    missing_natives = sorted(set(native_map) - set(seen_natives))
    if missing_natives:
        raise RuntimeContractError(f"CEF framework missing pinned native binaries: {missing_natives}")

    for req_res in inv.required_resource_files:
        if req_res not in files:
            raise RuntimeContractError(f"CEF framework missing required resource file: {req_res!r}")

    info_plist_rel = "Resources/Info.plist" if inv.layout == "shallow" else "Versions/A/Resources/Info.plist"
    if info_plist_rel not in files:
        raise RuntimeContractError(f"CEF framework missing {info_plist_rel}")
    try:
        fw_plist = plistlib.loads(files[info_plist_rel][1])
    except Exception as exc:
        raise RuntimeContractError(f"invalid CEF framework Info.plist: {exc}") from exc
    for k, want in inv.framework_info_plist.items():
        if fw_plist.get(k) != want:
            raise RuntimeContractError(
                f"CEF framework Info.plist {k}={fw_plist.get(k)!r}, expected {want!r}"
            )

    if expect_signed:
        req_cs = "_CodeSignature/CodeResources" if inv.layout == "shallow" else "Versions/A/_CodeSignature/CodeResources"
        if req_cs not in files:
            raise RuntimeContractError(f"signed CEF framework missing {req_cs}")
    else:
        total_entries = non_sig_dir_count + non_sig_file_count + len(symlinks)
        if (
            non_sig_dir_count != inv.expected_dir_count
            or non_sig_file_count != inv.expected_file_count
            or len(symlinks) != inv.expected_symlink_count
            or total_entries != inv.expected_entry_count
        ):
            raise RuntimeContractError(
                f"CEF framework entry count mismatch: got (entries={total_entries}, dirs={non_sig_dir_count}, "
                f"files={non_sig_file_count}, symlinks={len(symlinks)}), expected "
                f"(entries={inv.expected_entry_count}, dirs={inv.expected_dir_count}, "
                f"files={inv.expected_file_count}, symlinks={inv.expected_symlink_count})"
            )
        if extracted_bytes != inv.expected_extracted_bytes:
            raise RuntimeContractError(
                f"CEF framework extracted bytes {extracted_bytes} != expected {inv.expected_extracted_bytes}"
            )

    return seen_natives


# ---------------------------------------------------------------------------
# Contract / manifest builder (pure CEF version + architecture)
# ---------------------------------------------------------------------------

def build_contract(
    pin: DerivedCefPin,
    *,
    staged_output_meta: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Build the CEF-only wire-input, output-inventory, and verification contract."""
    inv = pin.inventory
    fw_base = pin.framework_name

    signing_order: list[dict[str, Any]] = []
    native_inventory: list[dict[str, Any]] = []

    for spec in inv.native_binaries:
        pkg_rel = f"{fw_base}/{spec.rel_path}"
        is_fw_main = spec.rel_path in (
            "Chromium Embedded Framework",
            "Versions/A/Chromium Embedded Framework",
        )
        native_inventory.append(
            {
                "role": "framework_main_dylib" if is_fw_main else "framework_nested_dylib",
                "package_relative_path": pkg_rel,
                "macho_arch": "arm64",
                "macho_filetype": "MH_DYLIB",
                "unix_mode": "0755",
                "expected_unsigned_bytes": spec.expected_bytes,
                "expected_unsigned_sha256": spec.expected_sha256,
                "signing_identifier": spec.signing_identifier,
                "designated_requirement": designated_requirement_for(spec.signing_identifier),
                "hardened_runtime": True,
                "library_validation_intact": True,
                "entitlements": [],
            }
        )
        signing_order.append(
            {
                "step": len(signing_order) + 1,
                "kind": "framework_bundle" if is_fw_main else "macho_dylib",
                "target_path": fw_base if is_fw_main else pkg_rel,
                "macho_path": pkg_rel,
                "signing_identifier": spec.signing_identifier,
                "designated_requirement": designated_requirement_for(spec.signing_identifier),
                "entitlements": [],
                "seals_code_resources": (
                    f"{fw_base}/_CodeSignature/CodeResources"
                    if is_fw_main and inv.layout == "shallow"
                    else (f"{fw_base}/Versions/A/_CodeSignature/CodeResources" if is_fw_main else None)
                ),
            }
        )

    notices_bytes = sum(n.expected_bytes for n in inv.redistribution_notices)
    # Entries: root dir (1) + framework (455) + notices/ dir (1) + notice files (3) = 460 unsigned, 462 signed.
    expected_unsigned_entries = 1 + inv.expected_entry_count + 1 + len(inv.redistribution_notices)
    expected_signed_entries = expected_unsigned_entries + 2

    return {
        "schema_version": SCHEMA_VERSION,
        "target": "commander-cef-runtime-darwin-arm64",
        "cache_key": f"{pin.cef_version}-{pin.platform}",
        "decoupled_from_commander_app": True,
        "signing_policy": {
            "approved_repository": APPROVED_REPOSITORY,
            "signing_host": SIGNING_HOST,
            "trusted_team_id": TRUSTED_TEAM_ID,
            "certificate_class": "Developer ID Application",
            "developer_id_ca_oid": DEVELOPER_ID_CA_OID,
            "developer_id_application_oid": DEVELOPER_ID_APPLICATION_OID,
            "hardened_runtime": True,
            "secure_timestamp": True,
            "library_validation_intact": True,
            "entitlements": [],
            "commander_app_signing_enabled": COMMANDER_APP_SIGNING_ENABLED,
            "production_rollout_gate": PRODUCTION_ROLLOUT_GATE,
            "delivery_mode": "separate_cef_runtime_once_per_cef_version_and_arch",
        },
        "cef_pin": {
            "source_files": [
                "conn/apps/gpui/Cargo.toml",
                "conn/apps/gpui/crates/conn-web/src/lib.rs",
                "conn/apps/gpui/crates/conn-web/src/archive.rs",
            ],
            "cef_crate_version": pin.cef_crate_version,
            "cef_version": pin.cef_version,
            "platform": pin.platform,
            "cdn_url": pin.archive_url,
            "archive_filename": pin.archive_file,
            "archive_bytes": pin.archive_bytes,
            "archive_sha1": pin.archive_sha1,
            "archive_sha256": pin.archive_sha256,
            "archive_top_dir": pin.top_dir,
            "framework_name": pin.framework_name,
            "framework_layout": inv.layout,
            "framework_info_plist": inv.framework_info_plist,
            "framework_entry_count": inv.expected_entry_count,
            "framework_dir_count": inv.expected_dir_count,
            "framework_file_count": inv.expected_file_count,
            "framework_symlink_count": inv.expected_symlink_count,
            "framework_extracted_bytes": inv.expected_extracted_bytes,
            "framework_zip_deflate_bytes_observed": inv.observed_framework_zip_deflate_bytes,
            "allowed_framework_symlinks": inv.allowed_symlinks,
        },
        "wire_inputs": {
            "strategy": "single_pinned_upstream_cef_archive_only",
            "depends_on_conn_app": False,
            "depends_on_commander_commit": False,
            "inputs": [
                {
                    "name": "cef_upstream",
                    "description": (
                        "Exact pinned upstream CEF macosarm64 minimal tar.bz2 verified by byte "
                        "length, SHA-1, SHA-256, internal framework inventory, and redistribution notices."
                    ),
                    "format": "tar.bz2",
                    "filename": pin.archive_file,
                    "extract_framework_subpath": f"{pin.top_dir}/Release/{pin.framework_name}",
                    "extract_notice_subpaths": [f"{pin.top_dir}/{n.tar_rel_path}" for n in inv.redistribution_notices],
                    "exact_bytes": pin.archive_bytes,
                    "exact_sha1": pin.archive_sha1,
                    "exact_sha256": pin.archive_sha256,
                }
            ],
        },
        "output_inventory": {
            "package_root_name": pin.package_root_name,
            "framework_relative_path": fw_base,
            "contains_product_helpers": False,
            "contains_conn_app_binary": False,
            "contains_per_conn_version_metadata": False,
            "expected_unsigned_entry_count": expected_unsigned_entries,
            "expected_signed_entry_count": expected_signed_entries,
            "expected_unsigned_extracted_bytes": inv.expected_extracted_bytes + notices_bytes,
            "native_macho_count": len(native_inventory),
            "native_binaries": native_inventory,
            "redistribution_notices": [
                {
                    "upstream_path": n.tar_rel_path,
                    "package_relative_path": n.bundle_rel_path,
                    "expected_bytes": n.expected_bytes,
                    "expected_sha256": n.expected_sha256,
                }
                for n in inv.redistribution_notices
            ],
            "inside_out_signing_order": signing_order,
            "staged_output": staged_output_meta,
        },
        "bounds": {
            "cef_upstream_tar_bz2_exact_bytes": pin.archive_bytes,
            "max_cef_upstream_tar_bz2_bytes": MAX_CEF_UPSTREAM_TAR_BZ2_BYTES,
            "max_cef_tar_stream_bytes": MAX_CEF_TAR_STREAM_BYTES,
            "cef_framework_exact_extracted_bytes": inv.expected_extracted_bytes,
            "redistribution_notices_exact_bytes": notices_bytes,
            "unsigned_package_exact_extracted_bytes": inv.expected_extracted_bytes + notices_bytes,
            "cef_framework_zip_deflate_bytes_observed": inv.observed_framework_zip_deflate_bytes,
            "min_runtime_zip_bytes": inv.min_runtime_zip_bytes,
            "max_runtime_zip_bytes": MAX_RUNTIME_ZIP_BYTES,
            "max_runtime_extracted_bytes": MAX_RUNTIME_EXTRACTED_BYTES,
            "max_runtime_archive_entries": MAX_RUNTIME_ARCHIVE_ENTRIES,
            "max_zip_central_dir_bytes": MAX_ZIP_CENTRAL_DIR_BYTES,
        },
        "mini_verification_contract": {
            "pre_sign": [
                "Verify cef_upstream tar.bz2 exact byte length, SHA-1, SHA-256, safe tar paths, "
                "zero hardlinks/special files, zero symlinks for shallow CEF 156.0.26, exact 4 pinned "
                "thin arm64 MH_DYLIB digests, and exact 3 redistribution notice digests.",
                "Stage conn-cef-<CEF_VERSION>-macosarm64/ in a fresh 0700 workspace with untouched "
                "Chromium Embedded Framework.framework/ and notices/{LICENSE.txt,CREDITS.html,README.txt}.",
                "Confirm zero pre-existing _CodeSignature entries and normalized 0755/0644 modes.",
            ],
            "sign": [
                "Sign strictly inside-out with Developer ID Application identity for team 9SVJ4SYB9B, "
                "--options runtime, --timestamp, strict designated requirement, and ZERO entitlements:",
                "  1. Chromium Embedded Framework.framework/Libraries/libcef_sandbox.dylib",
                "  2. Chromium Embedded Framework.framework/Libraries/libvk_swiftshader.dylib",
                "  3. Chromium Embedded Framework.framework/Libraries/libvulkan.dylib",
                "  4. Chromium Embedded Framework.framework",
                "Normalize post-1980 mtimes before packaging via ditto -c -k --keepParent --norsrc --noextattr --noacl.",
            ],
            "post_sign": [
                "Inspect sealed signed ZIP structure, bounds, Unix modes, and exact tree diff against "
                "unsigned baseline: ONLY Chromium Embedded Framework.framework/_CodeSignature/CodeResources "
                "may be added; zero other files added, removed, or mutated.",
                "Freshly re-extract sealed signed ZIP via ditto -x -k and verify extracted tree matches ZIP.",
                "Run codesign --verify --strict [--deep] --verbose=4, -dvvv, -d -r -, and "
                "-d --entitlements - --xml (asserting ZERO entitlements) on all 4 targets.",
                "Verify original-vs-stripped thin arm64 MH_DYLIB equivalence via codesign --remove-signature "
                "on all 4 framework Mach-Os.",
            ],
        },
        "runtime_consumer_contract": {
            "install_root_default": "~/Library/Application Support/conn-gpui/cef/<CEF_VERSION>/",
            "env_override": "CONN_GPUI_CEF_DIR",
            "cache_key": f"{pin.cef_version}-{pin.platform}",
            "expected_package_root": pin.package_root_name,
            "expected_framework_path": f"{pin.package_root_name}/{pin.framework_name}",
            "checks_before_activation": [
                "Verify downloaded signed CEF runtime ZIP byte bounds (min..=max) and exact pinned SHA-256 digest.",
                "Safely extract into a private .partial directory rejecting traversal, absolute paths, "
                "case collisions, AppleDouble, unexpected symlinks, hardlinks, and mode violations.",
                "Verify Chromium Embedded Framework.framework/Resources/Info.plist matches pinned "
                "org.cef.framework + 156.0.26.0, all 4 arm64 MH_DYLIB binaries exist with 0755 mode, "
                "and notices/{LICENSE.txt,CREDITS.html,README.txt} match pinned SHA-256 digests.",
                "Verify macOS Developer ID signatures (SecStaticCode / codesign) on all 3 Libraries/*.dylib "
                "and Chromium Embedded Framework.framework against strict team 9SVJ4SYB9B designated requirements "
                "with hardened runtime, secure timestamp, zero entitlements, and Library Validation intact.",
                "Atomically swap verified .partial into <CEF_DIR>/<CEF_VERSION>/; Commander's own stable "
                "helpers load the verified framework from this shared CEF version cache without re-downloading "
                "across Commander releases.",
            ],
        },
    }


# ---------------------------------------------------------------------------
# Deterministic Staging of Unsigned Standalone CEF Package
# ---------------------------------------------------------------------------

def _write_deterministic_python_zip(src_root: Path, dst_zip: Path) -> None:
    base = src_root.parent

    def add_entry(zf: zipfile.ZipFile, path: Path) -> None:
        st = os.lstat(path)
        rel = path.relative_to(base).as_posix()
        if stat.S_ISDIR(st.st_mode):
            zi = zipfile.ZipInfo(rel + "/", date_time=FIXED_ZIP_TIMESTAMP)
            zi.create_system = 3
            zi.compress_type = zipfile.ZIP_STORED
            zi.external_attr = (0o040755) << 16
            zf.writestr(zi, b"")
        elif stat.S_ISLNK(st.st_mode):
            zi = zipfile.ZipInfo(rel, date_time=FIXED_ZIP_TIMESTAMP)
            zi.create_system = 3
            zi.compress_type = zipfile.ZIP_STORED
            zi.external_attr = (0o120777) << 16
            zf.writestr(zi, os.readlink(path).encode("utf-8"))
        elif stat.S_ISREG(st.st_mode):
            mode = 0o100755 if (st.st_mode & 0o111) != 0 else 0o100644
            zi = zipfile.ZipInfo(rel, date_time=FIXED_ZIP_TIMESTAMP)
            zi.create_system = 3
            zi.compress_type = zipfile.ZIP_DEFLATED
            zi.external_attr = mode << 16
            zf.writestr(zi, path.read_bytes())
        else:
            raise RuntimeContractError(f"unsupported file type while zipping: {path}")

    with zipfile.ZipFile(dst_zip, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
        add_entry(zf, src_root)
        for cur_root, dirnames, filenames in os.walk(src_root, topdown=True, followlinks=False):
            dirnames.sort()
            filenames.sort()
            cur_p = Path(cur_root)
            real_dirs: list[str] = []
            for d in dirnames:
                p = cur_p / d
                add_entry(zf, p)
                if not p.is_symlink():
                    real_dirs.append(d)
            dirnames[:] = real_dirs
            for f in filenames:
                add_entry(zf, cur_p / f)


def _package_zip(src_root: Path, dst_zip: Path, *, use_python_zip: bool) -> str:
    ditto = shutil.which("ditto") if (sys.platform == "darwin" and not use_python_zip) else None
    if ditto:
        res = subprocess.run(
            [ditto, "-c", "-k", "--keepParent", "--norsrc", "--noextattr", "--noacl", str(src_root), str(dst_zip)],
            check=False,
            capture_output=True,
            text=True,
        )
        if res.returncode != 0:
            raise RuntimeContractError(f"ditto failed ({res.returncode}): {res.stderr.strip()}")
        return "ditto"
    _write_deterministic_python_zip(src_root, dst_zip)
    return "python-zipfile"


def stage_unsigned_runtime(
    *,
    pin: DerivedCefPin,
    cef_source: dict[str, Any],
    out_dir: Path | None = None,
    zip_out: Path | None = None,
    manifest_out: Path | None = None,
    use_python_zip: bool = False,
) -> dict[str, Any]:
    """Deterministically stage unsigned `conn-cef-<version>-macosarm64/` from verified CEF alone."""
    if out_dir is not None and (out_dir.is_file() or out_dir.is_symlink()):
        raise RuntimeContractError(f"--out must be a directory path: {out_dir}")
    if zip_out is not None:
        if zip_out.suffix != ".zip":
            raise RuntimeContractError(f"--zip must end with .zip: {zip_out}")
        if zip_out.is_dir() or zip_out.is_symlink():
            raise RuntimeContractError(f"--zip must be a regular file path: {zip_out}")

    stage_work = Path(tempfile.mkdtemp(prefix="conn-cef-stage-"))
    os.chmod(stage_work, 0o700)
    tmp_zip: Path | None = None
    tmp_out_root: Path | None = None
    tmp_manifest: Path | None = None
    try:
        pkg_root = stage_work / pin.package_root_name
        fw_dir = pkg_root / pin.framework_name
        fw_dir.mkdir(parents=True, exist_ok=False)

        for rel_dir in sorted(cef_source["framework_dirs"]):
            (fw_dir / rel_dir).mkdir(parents=True, exist_ok=True)
        for rel_file, (mode, data) in sorted(cef_source["framework_files"].items()):
            target = fw_dir / rel_file
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(data)
            os.chmod(target, mode)
        for rel_sym, link_target in sorted(cef_source["framework_symlinks"].items()):
            target = fw_dir / rel_sym
            target.parent.mkdir(parents=True, exist_ok=True)
            os.symlink(link_target, target)

        for nrel, ndata in sorted(cef_source["notice_files"].items()):
            ntarget = pkg_root / nrel
            ntarget.parent.mkdir(parents=True, exist_ok=True)
            ntarget.write_bytes(ndata)
            os.chmod(ntarget, 0o644)

        # Normalize directory modes and post-1980 mtimes deterministically (never following symlinks).
        os.chmod(pkg_root, 0o755)
        for cur_root, dirnames, filenames in os.walk(pkg_root, topdown=False, followlinks=False):
            cur_p = Path(cur_root)
            for f in filenames:
                p = cur_p / f
                if not p.is_symlink():
                    os.utime(p, (CANONICAL_MTIME, CANONICAL_MTIME))
            for d in dirnames:
                p = cur_p / d
                if not p.is_symlink():
                    os.chmod(p, 0o755)
                    os.utime(p, (CANONICAL_MTIME, CANONICAL_MTIME))
        os.utime(pkg_root, (CANONICAL_MTIME, CANONICAL_MTIME))

        tree_report = verify_runtime_package(pkg_root, pin=pin, expect_signed=False)

        zip_meta: dict[str, Any] | None = None
        if zip_out is not None:
            zip_out.parent.mkdir(parents=True, exist_ok=True)
            tmp_zip = zip_out.parent / f".{zip_out.name}.tmp.{os.getpid()}"
            if tmp_zip.exists():
                tmp_zip.unlink()
            packager = _package_zip(pkg_root, tmp_zip, use_python_zip=use_python_zip)
            zip_report = verify_runtime_package(tmp_zip, pin=pin, expect_signed=False)
            os.replace(tmp_zip, zip_out)
            tmp_zip = None
            zip_meta = {
                "path": str(zip_out),
                "packager": packager,
                "zip_bytes": zip_report["zip_bytes"],
                "zip_sha256": zip_report["zip_sha256"],
                "entry_count": zip_report["entry_count"],
                "extracted_bytes": zip_report["extracted_bytes"],
            }

        out_root_path: str | None = None
        if out_dir is not None:
            out_dir.mkdir(parents=True, exist_ok=True)
            tmp_out_root = out_dir / f".{pin.package_root_name}.tmp.{os.getpid()}"
            if tmp_out_root.exists():
                shutil.rmtree(tmp_out_root)
            shutil.copytree(pkg_root, tmp_out_root, symlinks=True)
            final_root = out_dir / pin.package_root_name
            if final_root.exists():
                shutil.rmtree(final_root)
            os.replace(tmp_out_root, final_root)
            tmp_out_root = None
            out_root_path = str(final_root)

        staged_meta = {
            "package_dir": out_root_path,
            "zip": zip_meta,
            "entry_count": tree_report["entry_count"],
            "extracted_bytes": tree_report["extracted_bytes"],
        }
        contract = build_contract(pin, staged_output_meta=staged_meta)

        if manifest_out is not None:
            manifest_out.parent.mkdir(parents=True, exist_ok=True)
            tmp_manifest = manifest_out.parent / f".{manifest_out.name}.tmp.{os.getpid()}"
            tmp_manifest.write_text(json.dumps(contract, indent=2, sort_keys=True) + "\n", encoding="utf-8")
            os.replace(tmp_manifest, manifest_out)
            tmp_manifest = None

        return contract
    finally:
        if tmp_zip is not None and tmp_zip.exists():
            tmp_zip.unlink()
        if tmp_out_root is not None and tmp_out_root.exists():
            shutil.rmtree(tmp_out_root, ignore_errors=True)
        if tmp_manifest is not None and tmp_manifest.exists():
            tmp_manifest.unlink()
        shutil.rmtree(stage_work, ignore_errors=True)


# ---------------------------------------------------------------------------
# Verification of Unsigned & Signed Standalone CEF Package (Mini & Consumer)
# ---------------------------------------------------------------------------

def verify_runtime_package(
    target_path: Path,
    *,
    pin: DerivedCefPin,
    expect_signed: bool = False,
    baseline_framework_files: dict[str, bytes] | None = None,
    expected_zip_sha256: str | None = None,
) -> dict[str, Any]:
    """Verify an unsigned or Mini-signed standalone CEF runtime ZIP or directory."""
    inv = pin.inventory
    fw_rel_prefix = pin.framework_name
    allow_symlinks_under = f"{fw_rel_prefix}/" if inv.layout == "versioned" else None

    if target_path.is_dir():
        parsed = _read_tree_safe(
            target_path,
            root_name=pin.package_root_name,
            max_extracted_bytes=MAX_RUNTIME_EXTRACTED_BYTES,
            max_entries=MAX_RUNTIME_ARCHIVE_ENTRIES,
            allow_symlinks_under=allow_symlinks_under,
        )
    else:
        parsed = _read_zip_safe(
            target_path,
            root_name=pin.package_root_name,
            max_zip_bytes=MAX_RUNTIME_ZIP_BYTES,
            max_extracted_bytes=MAX_RUNTIME_EXTRACTED_BYTES,
            max_entries=MAX_RUNTIME_ARCHIVE_ENTRIES,
            allow_symlinks_under=allow_symlinks_under,
        )
        if parsed["zip_bytes"] < inv.min_runtime_zip_bytes:
            raise RuntimeContractError(
                f"runtime ZIP size {parsed['zip_bytes']} below pinned floor {inv.min_runtime_zip_bytes}"
            )
        if expected_zip_sha256 is not None and parsed["zip_sha256"] != expected_zip_sha256.lower():
            raise RuntimeContractError(
                f"runtime ZIP sha256 {parsed['zip_sha256']} != expected {expected_zip_sha256.lower()}"
            )

    dirs: dict[str, int] = parsed["dirs"]
    files: dict[str, tuple[int, bytes]] = parsed["files"]
    symlinks: dict[str, str] = parsed["symlinks"]

    if fw_rel_prefix in symlinks:
        raise RuntimeContractError(f"{fw_rel_prefix} must be a real directory, not a symlink")
    if fw_rel_prefix not in dirs:
        raise RuntimeContractError(f"{pin.package_root_name} missing {fw_rel_prefix}/ directory")

    expected_notice_map = {n.bundle_rel_path: n for n in inv.redistribution_notices}
    allowed_top_children = {fw_rel_prefix, "notices"}
    for entry_path in list(dirs) + list(files) + list(symlinks):
        top = entry_path.split("/", 1)[0]
        if top not in allowed_top_children:
            raise RuntimeContractError(f"unexpected entry outside framework/notices: {entry_path!r}")
        if top == "notices" and entry_path != "notices" and entry_path not in expected_notice_map:
            raise RuntimeContractError(f"unexpected entry under notices/: {entry_path!r}")

    verified_notices: dict[str, dict[str, Any]] = {}
    for nrel, nspec in sorted(expected_notice_map.items()):
        if nrel not in files:
            raise RuntimeContractError(f"missing required redistribution notice: {nrel}")
        nperm, ndata = files[nrel]
        if (nperm & 0o111) != 0 or is_macho_header(ndata):
            raise RuntimeContractError(f"invalid redistribution notice file: {nrel}")
        ndigest = sha256_bytes(ndata)
        if len(ndata) != nspec.expected_bytes or ndigest != nspec.expected_sha256:
            raise RuntimeContractError(f"redistribution notice {nrel} size/SHA-256 mismatch")
        verified_notices[nrel] = {"bytes": len(ndata), "sha256": ndigest}

    fw_dirs: set[str] = set()
    fw_files: dict[str, tuple[int, bytes]] = {}
    fw_symlinks: dict[str, str] = {}
    fw_slash = f"{fw_rel_prefix}/"
    for d in dirs:
        if d.startswith(fw_slash):
            fw_dirs.add(d[len(fw_slash) :])
    for f_rel, val in files.items():
        if f_rel.startswith(fw_slash):
            fw_files[f_rel[len(fw_slash) :]] = val
    for s_rel, target in symlinks.items():
        if s_rel.startswith(fw_slash):
            fw_symlinks[s_rel[len(fw_slash) :]] = target
        else:
            raise RuntimeContractError(f"symlink outside framework is forbidden: {s_rel!r}")

    verified_fw_natives = _validate_framework_contents(
        dirs=fw_dirs,
        files=fw_files,
        symlinks=fw_symlinks,
        pin=pin,
        expect_signed=expect_signed,
        baseline_framework_files=baseline_framework_files,
    )

    expected_entries = 1 + inv.expected_entry_count + 1 + len(inv.redistribution_notices)
    if expect_signed:
        expected_entries += 2
    if parsed["entry_count"] != expected_entries:
        raise RuntimeContractError(
            f"runtime package entry count {parsed['entry_count']} != expected {expected_entries}"
        )

    return {
        "verified": True,
        "signed": expect_signed,
        "package_root_name": pin.package_root_name,
        "cef_version": pin.cef_version,
        "platform": pin.platform,
        "cef_archive_sha256": pin.archive_sha256,
        "zip_bytes": parsed["zip_bytes"],
        "zip_sha256": parsed["zip_sha256"],
        "entry_count": parsed["entry_count"],
        "extracted_bytes": parsed["extracted_bytes"],
        "framework_natives": verified_fw_natives,
        "redistribution_notices": verified_notices,
    }


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def _load_inventory_override(path: str | None) -> UpstreamFrameworkInventory | None:
    if not path:
        return None
    raw = json.loads(Path(path).read_text(encoding="utf-8"))
    return _inventory_from_dict(raw, str(raw["cef_version"]), str(raw["archive_sha256"]))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="chromium_runtime.py",
        description="Standalone CEF-only unsigned runtime packager, contract emitter, and verifier.",
    )
    parser.add_argument("--gpui-root", default=None, help="Path to conn/apps/gpui (default: parent of script).")
    parser.add_argument(
        "--inventory-override-json",
        default=None,
        help="Offline test fixture only: override audited upstream framework inventory JSON.",
    )
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_contract = sub.add_parser("contract", help="Emit exact CEF-only pin, inventory, bounds, and verification contract JSON.")
    p_contract.add_argument("--out", default=None, help="Optional file path to write JSON contract.")

    p_prep = sub.add_parser("prepare-input", help="Validate the single pinned upstream CEF tar.bz2 input.")
    p_prep.add_argument("--cef-archive", required=True, help="Pinned upstream CEF macosarm64 minimal tar.bz2.")
    p_prep.add_argument("--manifest", default=None, help="Optional path to write contract JSON.")

    p_stage = sub.add_parser("stage", help="Deterministically stage unsigned standalone CEF runtime package.")
    p_stage.add_argument("--cef-archive", required=True, help="Pinned upstream CEF macosarm64 minimal tar.bz2.")
    p_stage.add_argument("--out", default=None, help="Directory to receive conn-cef-<version>-macosarm64/.")
    p_stage.add_argument("--zip", default=None, help="Output .zip path for packaged unsigned CEF runtime.")
    p_stage.add_argument("--manifest", default=None, help="Optional path to write contract JSON.")
    p_stage.add_argument("--python-zip", action="store_true", help="Force deterministic stdlib zipfile instead of ditto.")

    p_verify = sub.add_parser("verify", help="Verify an unsigned or signed standalone CEF runtime ZIP or directory.")
    p_verify.add_argument("target", help="Path to conn-cef-<version>-macosarm64 directory or .zip archive.")
    p_verify.add_argument("--signed", action="store_true", help="Verify signed layout, CodeResources, and stripped Mach-O equivalence.")
    p_verify.add_argument("--expected-zip-sha256", default=None, help="Optional pinned SHA-256 digest of the runtime ZIP.")
    p_verify.add_argument("--cef-archive", default=None, help="Optional upstream CEF tar.bz2 for baseline Mach-O checks.")

    args = parser.parse_args(argv)
    gpui_root = Path(args.gpui_root).resolve() if args.gpui_root else default_gpui_root()

    try:
        inv_override = _load_inventory_override(args.inventory_override_json)
        pin = derive_cef_pin(gpui_root, inventory_override=inv_override)

        if args.cmd == "contract":
            contract = build_contract(pin)
            rendered = json.dumps(contract, indent=2, sort_keys=True) + "\n"
            if args.out:
                out_p = Path(args.out)
                out_p.parent.mkdir(parents=True, exist_ok=True)
                out_p.write_text(rendered, encoding="utf-8")
            else:
                sys.stdout.write(rendered)
            return 0

        if args.cmd == "prepare-input":
            inspect_cef_upstream_archive(Path(args.cef_archive), pin)
            contract = build_contract(pin)
            rendered = json.dumps(contract, indent=2, sort_keys=True) + "\n"
            if args.manifest:
                m_p = Path(args.manifest)
                m_p.parent.mkdir(parents=True, exist_ok=True)
                m_p.write_text(rendered, encoding="utf-8")
            else:
                sys.stdout.write(rendered)
            return 0

        if args.cmd == "stage":
            if not args.out and not args.zip:
                raise RuntimeContractError("stage requires at least one of --out or --zip")
            cef_src = inspect_cef_upstream_archive(Path(args.cef_archive), pin)
            contract = stage_unsigned_runtime(
                pin=pin,
                cef_source=cef_src,
                out_dir=Path(args.out) if args.out else None,
                zip_out=Path(args.zip) if args.zip else None,
                manifest_out=Path(args.manifest) if args.manifest else None,
                use_python_zip=args.python_zip,
            )
            sys.stdout.write(json.dumps(contract, indent=2, sort_keys=True) + "\n")
            return 0

        if args.cmd == "verify":
            baseline_fw = None
            if args.cef_archive:
                cef_src = inspect_cef_upstream_archive(Path(args.cef_archive), pin)
                baseline_fw = {k: v[1] for k, v in cef_src["framework_files"].items()}
            report = verify_runtime_package(
                Path(args.target),
                pin=pin,
                expect_signed=args.signed,
                baseline_framework_files=baseline_fw,
                expected_zip_sha256=args.expected_zip_sha256,
            )
            sys.stdout.write(json.dumps(report, indent=2, sort_keys=True) + "\n")
            return 0

        raise RuntimeContractError(f"unknown subcommand: {args.cmd}")
    except RuntimeContractError as exc:
        sys.stderr.write(f"chromium_runtime: {exc}\n")
        return 1


if __name__ == "__main__":
    raise SystemExit(main())

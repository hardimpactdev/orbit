#!/usr/bin/env python3
"""Trusted standalone signing executable for the pinned CEF runtime (framework + notices).

Designed to be embedded and invoked directly on a configured macOS signing host under:
  /Library/Developer/CommandLineTools/usr/bin/python3 -I mini_sign_chromium_runtime.py \\
    --team-id <10-char-apple-team-id> \\
    --cef-archive <pinned-cef-macosarm64-minimal.tar.bz2> \\
    --output-zip <signed-cef-runtime.zip> \\
    [--receipt-json <receipt.json>]

Runs with NO repository checkout, NO mutable policy files, NO third-party packages, NO secrets,
and NO caller-supplied signing targets, identities, entitlements, or CEF pins.

Scope & security invariants (compiled-in, immutable):
- Decoupled from `conn-app`, Commander versions, Commander commits, and product helpers:
  packaged, signed, verified, and cached ONCE per upstream CEF version + architecture.
- Production rollout gate: `commander_app_signing_enabled = False` until packaged same-team
  macOS guest proof passes.
- Single fixed input: pinned upstream CEF `macosarm64_minimal.tar.bz2`, verified against
  compiled-in exact byte size, SHA-1, SHA-256, shallow 0-symlink layout, all 4 native thin
  arm64 `MH_DYLIB` digests, and all 3 upstream redistribution notices (`LICENSE.txt`,
  `CREDITS.html`, `README.txt`).
- Output root: `conn-cef-156.0.26+g8ea0c73+chromium-156.0.8078.88-macosarm64/` containing ONLY:
    - `Chromium Embedded Framework.framework/` (exact unmutated upstream 455 entries + sealed
      `_CodeSignature/CodeResources`)
    - `notices/{LICENSE.txt,CREDITS.html,README.txt}` (exact upstream bytes & SHA-256)
- Strict inside-out Developer ID Application signing (configured `--team-id`), hardened runtime
  (`--options runtime`), secure timestamp (`--timestamp`), strict Apple Developer ID designated
  requirements, ZERO entitlements (every entitlement denied on all 4 targets), and macOS
  Library Validation KEPT ENABLED:
    1. `Chromium Embedded Framework.framework/Libraries/libcef_sandbox.dylib`
    2. `Chromium Embedded Framework.framework/Libraries/libvk_swiftshader.dylib`
    3. `Chromium Embedded Framework.framework/Libraries/libvulkan.dylib`
    4. `Chromium Embedded Framework.framework`
- Normalizes all staged mtimes to post-1980 UTC (`2026-01-01T00:00:00Z`) so pre-1980 tarball
  timestamps never break `ditto` or ZIP DOS headers.
- Enforces tight CEF-only runtime bounds (`MIN_RUNTIME_ZIP_BYTES = 140,000,000`,
  `MAX_RUNTIME_ZIP_BYTES = 256 MiB`, `MAX_RUNTIME_EXTRACTED_BYTES = 512 MiB`,
  `MAX_RUNTIME_ARCHIVE_ENTRIES = 2048`).
- Packages via `/usr/bin/ditto -c -k --keepParent --norsrc --noextattr --noacl`, inspects the
  sealed ZIP, freshly re-extracts into a clean directory via `ditto -x -k`, verifies exact tree
  diff, verifies all 4 signatures/chains/timestamps/requirements/zero-entitlements, and proves
  original-vs-stripped thin arm64 `MH_DYLIB` equivalence via `codesign --remove-signature`
  before atomically writing `--output-zip`.

Compatible with Python 3.9.6+ standard library only (`python3 -I`).
"""

from __future__ import annotations

import argparse
import dataclasses
import hashlib
import io
import json
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import signal
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
from typing import Any
import zipfile

RECEIPT_SCHEMA_VERSION = 2

# ---------------------------------------------------------------------------
# Immutable compiled-in signing & pinned CEF constants (no repo/mutable policy)
# ---------------------------------------------------------------------------

APPROVED_REPOSITORY = "hardimpactdev/orbit"
TEAM_ID_RE = re.compile(r"^[A-Z0-9]{10}$")
DEVELOPER_ID_CA_OID = "1.2.840.113635.100.6.2.6"
DEVELOPER_ID_APPLICATION_OID = "1.2.840.113635.100.6.1.13"
COMMANDER_APP_SIGNING_ENABLED = False
PRODUCTION_ROLLOUT_GATE = "pending_packaged_same_team_guest_proof"

FRAMEWORK_NAME = "Chromium Embedded Framework.framework"
CEF_CRATE_VERSION = "=156.4.0"
CEF_VERSION = "156.0.26+g8ea0c73+chromium-156.0.8078.88"
CEF_PLATFORM = "macosarm64"
PACKAGE_ROOT_NAME = f"conn-cef-{CEF_VERSION}-{CEF_PLATFORM}"
CEF_ARCHIVE_FILE = "cef_binary_156.0.26+g8ea0c73+chromium-156.0.8078.88_macosarm64_minimal.tar.bz2"
CEF_ARCHIVE_TOP_DIR = "cef_binary_156.0.26+g8ea0c73+chromium-156.0.8078.88_macosarm64_minimal"
CEF_ARCHIVE_BYTES = 134_979_837
CEF_ARCHIVE_SHA1 = "ca4fafe7a9c52d9f28200bb8713971a9662b891c"
CEF_ARCHIVE_SHA256 = "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6"
CEF_FRAMEWORK_LAYOUT = "shallow"
CEF_FRAMEWORK_ENTRY_COUNT = 455
CEF_FRAMEWORK_DIR_COUNT = 223
CEF_FRAMEWORK_FILE_COUNT = 232
CEF_FRAMEWORK_SYMLINK_COUNT = 0
CEF_FRAMEWORK_EXTRACTED_BYTES = 341_857_302

FRAMEWORK_INFO_PLIST_EXPECTED: dict[str, str] = {
    "CFBundleIdentifier": "org.cef.framework",
    "CFBundleExecutable": "Chromium Embedded Framework",
    "CFBundlePackageType": "FMWK",
    "CFBundleShortVersionString": "156.0.26.0",
    "CFBundleVersion": "26.0",
}

REQUIRED_FRAMEWORK_RESOURCES: tuple[str, ...] = (
    "Libraries/vk_swiftshader_icd.json",
    "Resources/Info.plist",
    "Resources/chrome_100_percent.pak",
    "Resources/chrome_200_percent.pak",
    "Resources/gpu_shader_cache.bin",
    "Resources/icudtl.dat",
    "Resources/resources.pak",
    "Resources/v8_context_snapshot.arm64.bin",
)

# Thin arm64 Mach-O constants (little-endian MH_DYLIB only).
MH_MAGIC_64_LE = 0xFEEDFACF
CPU_TYPE_ARM64 = 0x0100000C
CPU_SUBTYPE_ARM64_ALL = 0
MH_DYLIB = 6
LC_SEGMENT_64 = 0x19
LC_CODE_SIGNATURE = 0x1D
CSMAGIC_EMBEDDED_SIGNATURE = 0xFADE0CC0
ARM64_PAGE_SIZE = 16 * 1024

# Tight runtime-only bounds for standalone CEF framework (326.02 MiB) + notices (5.06 MiB)
# = 331.08 MiB unsigned / ~349 MiB signed extracted; ~148.5-152 MiB DEFLATE ZIP.
MAX_CEF_UPSTREAM_TAR_BZ2_BYTES = 256 * 1024 * 1024     # exact pinned = 134,979,837 bytes
MAX_CEF_TAR_STREAM_BYTES = 512 * 1024 * 1024
MAX_CEF_FRAMEWORK_EXTRACTED_BYTES = 512 * 1024 * 1024  # exact pinned = 341,857,302 bytes
MIN_RUNTIME_ZIP_BYTES = 140_000_000
MAX_RUNTIME_ZIP_BYTES = 256 * 1024 * 1024              # 256 MiB signed CEF ZIP cap
MAX_RUNTIME_EXTRACTED_BYTES = 512 * 1024 * 1024        # 512 MiB signed CEF extracted cap
MAX_RUNTIME_ARCHIVE_ENTRIES = 2048                     # exact unsigned = 460, signed = 462
MAX_ZIP_CENTRAL_DIR_BYTES = 32 * 1024 * 1024

# Post-1980 canonical timestamp (2026-01-01T00:00:00Z) so pre-1980 tarball timestamps never
# break ditto or ZIP DOS timestamps.
CANONICAL_MTIME = 1_767_225_600

# Fixed absolute macOS system tools (no PATH lookup, no shell).
SECURITY_PATH = "/usr/bin/security"
CODESIGN_PATH = "/usr/bin/codesign"
DITTO_PATH = "/usr/bin/ditto"
SYSTEM_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"

QUICK_TOOL_TIMEOUT_SECS = 60
SIGN_TOOL_TIMEOUT_SECS = 120
ARCHIVE_TOOL_TIMEOUT_SECS = 180
MAX_DIAGNOSTIC_BYTES = 256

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

# Stable machine-readable error codes matching crates/proto/src/macos_signing.rs.
ERR_VALIDATION_FAILED = "validation.failed"
ERR_HOST_REFUSED = "macos_signing.host_refused"
ERR_SESSION_UNAVAILABLE = "macos_signing.session_unavailable"
ERR_IDENTITY_UNAVAILABLE = "macos_signing.identity_unavailable"
ERR_INPUT_MISMATCH = "macos_signing.input_mismatch"
ERR_ARCHIVE_INVALID = "macos_signing.archive_invalid"
ERR_POLICY_VIOLATION = "macos_signing.policy_violation"
ERR_SIGN_FAILED = "macos_signing.sign_failed"
ERR_VERIFY_FAILED = "macos_signing.verify_failed"
ERR_OUTPUT_FAILED = "macos_signing.output_failed"


class SigningError(Exception):
    """Fail-closed coded error with bounded sanitized diagnostics."""

    def __init__(self, code: str, message: str) -> None:
        self.code = code
        self.message = sanitize_diagnostic(message)
        super().__init__(f"[{self.code}] {self.message}")


def sanitize_diagnostic(text: str) -> str:
    cleaned = "".join(ch if 0x20 <= ord(ch) < 0x7F else " " for ch in text)
    collapsed = " ".join(cleaned.split())
    if len(collapsed) > MAX_DIAGNOSTIC_BYTES:
        return collapsed[: MAX_DIAGNOSTIC_BYTES - 3] + "..."
    return collapsed


@dataclasses.dataclass(frozen=True)
class FrameworkDylibSpec:
    rel_path: str
    signing_identifier: str
    expected_bytes: int
    expected_sha256: str


@dataclasses.dataclass(frozen=True)
class RedistributionNoticeSpec:
    tar_rel_path: str
    bundle_rel_path: str
    expected_bytes: int
    expected_sha256: str


@dataclasses.dataclass(frozen=True)
class SignTargetSpec:
    step: int
    kind: str  # "macho_dylib" | "framework_bundle"
    target_rel_path: str
    macho_rel_path: str
    macho_filetype: int
    signing_identifier: str
    code_resources_rel_path: str | None


REDISTRIBUTION_NOTICE_SPECS: tuple[RedistributionNoticeSpec, ...] = (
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
)

FRAMEWORK_DYLIB_SPECS: tuple[FrameworkDylibSpec, ...] = (
    FrameworkDylibSpec(
        rel_path="Libraries/libcef_sandbox.dylib",
        signing_identifier="org.cef.framework.libcef_sandbox",
        expected_bytes=69_200,
        expected_sha256="92d4a6c350ed091db3e158e496e5b3b0628200e7094c3759f669de5841df3c42",
    ),
    FrameworkDylibSpec(
        rel_path="Libraries/libvk_swiftshader.dylib",
        signing_identifier="org.cef.framework.libvk_swiftshader",
        expected_bytes=16_376_112,
        expected_sha256="ea43abacc6a514398543887d8acca7831a78402120214255968181cb0cfd7b91",
    ),
    FrameworkDylibSpec(
        rel_path="Libraries/libvulkan.dylib",
        signing_identifier="org.cef.framework.libvulkan",
        expected_bytes=499_488,
        expected_sha256="e1f8eeebbc2793d755834000971ce7896d0ece265090789df04aacd81856d2fc",
    ),
    FrameworkDylibSpec(
        rel_path="Chromium Embedded Framework",
        signing_identifier="org.cef.framework",
        expected_bytes=238_066_432,
        expected_sha256="69018c24a13208f132103d583bd8b5b528975f4ca82539ef2afe8030c693ecaf",
    ),
)


@dataclasses.dataclass(frozen=True)
class _PinnedPolicy:
    """Immutable signing policy (default production instance uses compiled-in constants only)."""

    cef_version: str = CEF_VERSION
    package_root_name: str = PACKAGE_ROOT_NAME
    cef_archive_top_dir: str = CEF_ARCHIVE_TOP_DIR
    cef_archive_bytes: int = CEF_ARCHIVE_BYTES
    cef_archive_sha1: str = CEF_ARCHIVE_SHA1
    cef_archive_sha256: str = CEF_ARCHIVE_SHA256
    fw_entry_count: int = CEF_FRAMEWORK_ENTRY_COUNT
    fw_dir_count: int = CEF_FRAMEWORK_DIR_COUNT
    fw_file_count: int = CEF_FRAMEWORK_FILE_COUNT
    fw_symlink_count: int = CEF_FRAMEWORK_SYMLINK_COUNT
    fw_extracted_bytes: int = CEF_FRAMEWORK_EXTRACTED_BYTES
    min_runtime_zip_bytes: int = MIN_RUNTIME_ZIP_BYTES
    max_runtime_zip_bytes: int = MAX_RUNTIME_ZIP_BYTES
    max_runtime_extracted_bytes: int = MAX_RUNTIME_EXTRACTED_BYTES
    framework_info_plist: dict[str, str] = dataclasses.field(
        default_factory=lambda: dict(FRAMEWORK_INFO_PLIST_EXPECTED)
    )
    framework_dylibs: tuple[FrameworkDylibSpec, ...] = FRAMEWORK_DYLIB_SPECS
    redistribution_notices: tuple[RedistributionNoticeSpec, ...] = REDISTRIBUTION_NOTICE_SPECS
    required_resources: tuple[str, ...] = REQUIRED_FRAMEWORK_RESOURCES


@dataclasses.dataclass(frozen=True)
class _SigningRuntime:
    """Internal runtime hooks (NEVER exposed on CLI or env vars; defaults are fixed macOS paths)."""

    security_path: str = SECURITY_PATH
    codesign_path: str = CODESIGN_PATH
    ditto_path: str = DITTO_PATH
    enforce_darwin_arm64: bool = True
    enforce_non_root: bool = True
    policy: _PinnedPolicy = dataclasses.field(default_factory=_PinnedPolicy)


PRODUCTION_RUNTIME = _SigningRuntime()


def build_sign_targets(policy: _PinnedPolicy) -> tuple[SignTargetSpec, ...]:
    """Return the exact closed 4-target inside-out signing sequence (3 dylibs + framework)."""
    targets: list[SignTargetSpec] = []
    for dylib in policy.framework_dylibs:
        is_main = dylib.rel_path == "Chromium Embedded Framework"
        targets.append(
            SignTargetSpec(
                step=len(targets) + 1,
                kind="framework_bundle" if is_main else "macho_dylib",
                target_rel_path=FRAMEWORK_NAME if is_main else f"{FRAMEWORK_NAME}/{dylib.rel_path}",
                macho_rel_path=f"{FRAMEWORK_NAME}/{dylib.rel_path}",
                macho_filetype=MH_DYLIB,
                signing_identifier=dylib.signing_identifier,
                code_resources_rel_path=f"{FRAMEWORK_NAME}/_CodeSignature/CodeResources" if is_main else None,
            )
        )
    return tuple(targets)


def validate_team_id(team_id: str) -> str:
    if not isinstance(team_id, str) or not TEAM_ID_RE.match(team_id):
        raise SigningError(ERR_VALIDATION_FAILED, "--team-id must be a 10-character uppercase alphanumeric Apple Team ID")
    return team_id


def designated_requirement_for(identifier: str, team_id: str) -> str:
    return (
        f'anchor apple generic and identifier "{identifier}" '
        f"and certificate 1[field.{DEVELOPER_ID_CA_OID}] exists "
        f"and certificate leaf[field.{DEVELOPER_ID_APPLICATION_OID}] exists "
        f'and certificate leaf[subject.OU] = "{team_id}"'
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


# ---------------------------------------------------------------------------
# Bounded shell-free system tool runner
# ---------------------------------------------------------------------------

@dataclasses.dataclass(frozen=True)
class ToolResult:
    returncode: int
    stdout: str
    stderr: str


def _sealed_tool_env(tmp_dir: Path) -> dict[str, str]:
    env = {
        "PATH": SYSTEM_PATH,
        "LANG": "C",
        "LC_ALL": "C",
        "TMPDIR": str(tmp_dir),
    }
    for key in ("HOME", "USER", "LOGNAME"):
        val = os.environ.get(key)
        if val:
            env[key] = val
    return env


def run_fixed_tool(
    argv: list[str],
    *,
    tmp_dir: Path,
    timeout_secs: int,
    error_code_on_fail: str,
) -> ToolResult:
    if not argv or not argv[0].startswith("/"):
        raise SigningError(error_code_on_fail, "refused non-absolute tool path")
    try:
        proc = subprocess.Popen(
            argv,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=_sealed_tool_env(tmp_dir),
            shell=False,
            start_new_session=True,
        )
    except OSError as exc:
        raise SigningError(error_code_on_fail, f"failed to spawn {Path(argv[0]).name}: {exc}") from exc

    try:
        out_b, err_b = proc.communicate(timeout=timeout_secs)
    except subprocess.TimeoutExpired as exc:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            proc.kill()
        proc.communicate()
        code = ERR_SESSION_UNAVAILABLE if Path(argv[0]).name == "codesign" else error_code_on_fail
        raise SigningError(
            code,
            f"{Path(argv[0]).name} timed out after {timeout_secs}s (possible interactive prompt)",
        ) from exc

    return ToolResult(
        returncode=proc.returncode,
        stdout=out_b.decode("utf-8", errors="replace"),
        stderr=err_b.decode("utf-8", errors="replace"),
    )


# ---------------------------------------------------------------------------
# Identity, signature, requirement, and zero-entitlements verification
# ---------------------------------------------------------------------------

def resolve_signing_identity(output: str, team_id: str) -> str:
    """Require exactly one valid `Developer ID Application: <org> (<team_id>)` identity SHA-1."""
    suffix = f" ({team_id})"
    found: set[str] = set()
    for raw_line in output.splitlines():
        line = raw_line.strip()
        if ")" not in line:
            continue
        _, after_idx = line.split(")", 1)
        rest = after_idx.lstrip()
        parts = rest.split(None, 1)
        if len(parts) != 2:
            continue
        sha1, after_hash = parts
        if len(sha1) != 40 or not all(c in "0123456789abcdefABCDEF" for c in sha1):
            continue
        quoted = after_hash.strip()
        if not (quoted.startswith('"') and quoted.endswith('"')):
            continue
        label = quoted[1:-1]
        if '"' in label or not label.startswith("Developer ID Application: "):
            continue
        subject = label[len("Developer ID Application: ") :]
        if not subject.endswith(suffix):
            continue
        if not subject[: -len(suffix)].strip():
            continue
        found.add(sha1.upper())

    if not found:
        raise SigningError(
            ERR_IDENTITY_UNAVAILABLE,
            f"no valid Developer ID Application identity for team {team_id} in active user session",
        )
    if len(found) > 1:
        raise SigningError(
            ERR_IDENTITY_UNAVAILABLE,
            f"found {len(found)} distinct Developer ID Application identities for team {team_id}; refusing ambiguous signing",
        )
    return next(iter(found))


def _has_hardened_runtime_flag(line: str) -> bool:
    idx = line.find("flags=0x")
    if idx < 0:
        return False
    rest = line[idx + len("flags=0x") :]
    i = 0
    while i < len(rest) and rest[i] in "0123456789abcdefABCDEF":
        i += 1
    if i == 0:
        return False
    after = rest[i:]
    if not after.startswith("(") or ")" not in after:
        return False
    inner = after[1 : after.index(")")]
    return any(flag.strip() == "runtime" for flag in inner.split(","))


def verify_signature_details(details: str, expected_identifier: str, team_id: str) -> None:
    identifiers: list[str] = []
    teams: list[str] = []
    authorities: list[str] = []
    has_runtime = False
    has_timestamp = False
    is_adhoc = False

    for raw in details.splitlines():
        line = raw.strip()
        if line.startswith("Identifier="):
            identifiers.append(line[len("Identifier=") :])
        elif line.startswith("TeamIdentifier="):
            teams.append(line[len("TeamIdentifier=") :])
        elif line.startswith("Authority="):
            authorities.append(line[len("Authority=") :])
        elif line == "Signature=adhoc":
            is_adhoc = True
        elif line.startswith("Timestamp="):
            ts = line[len("Timestamp=") :].strip()
            if ts and ts.lower() != "none":
                has_timestamp = True
        if _has_hardened_runtime_flag(line):
            has_runtime = True

    if is_adhoc:
        raise SigningError(ERR_VERIFY_FAILED, "signature is ad-hoc; Developer ID Application signature is required")
    if len(identifiers) != 1 or identifiers[0] != expected_identifier:
        raise SigningError(ERR_VERIFY_FAILED, f"signed Identifier did not match expected {expected_identifier}")
    if len(teams) != 1 or teams[0] != team_id:
        raise SigningError(ERR_VERIFY_FAILED, f"signed TeamIdentifier did not match trusted team {team_id}")
    if not has_runtime:
        raise SigningError(ERR_VERIFY_FAILED, f"{expected_identifier}: signature does not enable hardened runtime")
    if not has_timestamp:
        raise SigningError(ERR_VERIFY_FAILED, f"{expected_identifier}: signature does not carry a secure timestamp")
    leaf_suffix = f" ({team_id})"
    leaf_ok = (
        bool(authorities)
        and authorities[0].startswith("Developer ID Application: ")
        and authorities[0].endswith(leaf_suffix)
        and bool(authorities[0][len("Developer ID Application: ") : -len(leaf_suffix)].strip())
    )
    if (
        len(authorities) != 3
        or not leaf_ok
        or authorities[1] != "Developer ID Certification Authority"
        or authorities[2] != "Apple Root CA"
    ):
        raise SigningError(
            ERR_VERIFY_FAILED,
            f"{expected_identifier}: unexpected Developer ID authority chain for team {team_id}",
        )


def canonical_requirement(text: str) -> str:
    normalized = re.sub(r"/\*\s*exists\s*\*/", "exists", text)
    out: list[str] = []
    i = 0
    n = len(normalized)
    while i < n:
        if normalized[i] == '"':
            end = normalized.find('"', i + 1)
            if end != -1:
                token = normalized[i + 1 : end]
                if token and all(c.isalnum() or c in ".-" for c in token):
                    out.append(token)
                    i = end + 1
                    continue
        out.append(normalized[i])
        i += 1
    return " ".join("".join(out).split())


def verify_designated_requirement(output: str, expected: str) -> None:
    lines = [
        line.strip()[len("designated => ") :]
        for line in output.splitlines()
        if line.strip().startswith("designated => ")
    ]
    if len(lines) != 1:
        raise SigningError(ERR_VERIFY_FAILED, f"expected one designated requirement, found {len(lines)}")
    if canonical_requirement(lines[0]) != canonical_requirement(expected):
        raise SigningError(
            ERR_VERIFY_FAILED,
            "embedded designated requirement did not match approved Developer ID requirement",
        )


def verify_no_entitlements(stdout: str, *, label: str) -> None:
    """Enforce ZERO entitlements on all 4 CEF framework targets."""
    text = stdout.lstrip("\ufeff").strip()
    if not text:
        return
    if "<key>" in text:
        raise SigningError(
            ERR_POLICY_VIOLATION,
            f"{label}: signed binary carries entitlements outside policy (expected none)",
        )
    plist_pos = text.find("<plist")
    close_pos = text.rfind("</plist>")
    if plist_pos < 0 or close_pos < 0:
        raise SigningError(ERR_VERIFY_FAILED, f"{label}: malformed entitlements property list")
    try:
        parsed = plistlib.loads(text[plist_pos : close_pos + len("</plist>")].encode("utf-8"))
    except Exception as exc:
        raise SigningError(ERR_VERIFY_FAILED, f"{label}: failed to parse entitlements XML") from exc
    if parsed != {}:
        raise SigningError(
            ERR_POLICY_VIOLATION,
            f"{label}: signed binary carries entitlements outside policy (expected empty dict)",
        )


# ---------------------------------------------------------------------------
# Mach-O inspection and original-vs-stripped equivalence (matches app_sign.rs)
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


def _retained_layout(original: bytes, stripped: bytes, expected_filetype: int) -> dict[str, int] | None:
    parsed = parse_thin_arm64_macho(original)
    if (
        parsed is None
        or parsed["filetype"] != expected_filetype
        or parsed["linkedit"] is None
        or parsed["code_signature"] is None
    ):
        return None
    linkedit = parsed["linkedit"]
    sig = parsed["code_signature"]
    header_end = parsed["header_end"]
    if (
        len(stripped) <= header_end
        or len(stripped) >= len(original)
        or linkedit["fileoff"] + linkedit["filesize"] != len(original)
        or linkedit["fileoff"] >= len(stripped)
    ):
        return None

    sig_off = sig["dataoff"]
    sig_size = sig["datasize"]
    aligned_stripped = (len(stripped) + 15) & ~15
    if (
        sig_off != aligned_stripped
        or sig_size < 12
        or sig_off + sig_size != len(original)
        or any(b != 0 for b in original[len(stripped) : sig_off])
    ):
        return None

    magic_sb, used_sb, blobs = struct.unpack(">III", original[sig_off : sig_off + 12])
    if magic_sb != CSMAGIC_EMBEDDED_SIGNATURE or blobs == 0 or used_sb < 12 + blobs * 8 or used_sb > sig_size:
        return None

    if original[header_end : len(stripped)] != stripped[header_end:]:
        return None

    expected_hdr = bytearray(original[:header_end])
    struct.pack_into("<I", expected_hdr, 16, parsed["ncmds"] - 1)
    struct.pack_into("<I", expected_hdr, 20, parsed["sizeofcmds"] - 16)
    expected_hdr[sig["cmd_offset"] : header_end] = b"\x00" * 16
    new_filesize = len(stripped) - linkedit["fileoff"]
    struct.pack_into("<Q", expected_hdr, linkedit["cmd_offset"] + 48, new_filesize)

    if bytes(expected_hdr) != stripped[:header_end]:
        shrunk_vmsize = ((new_filesize + ARM64_PAGE_SIZE - 1) // ARM64_PAGE_SIZE) * ARM64_PAGE_SIZE
        struct.pack_into("<Q", expected_hdr, linkedit["cmd_offset"] + 32, shrunk_vmsize)
        if bytes(expected_hdr) != stripped[:header_end]:
            return None

    return {
        "vm_size_offset": linkedit["cmd_offset"] + 32,
        "slot_start": sig_off,
        "padding_start": sig_off + used_sb,
    }


def same_executable_pair(
    unsigned_orig: bytes,
    unsigned_stripped: bytes,
    signed_orig: bytes,
    signed_stripped: bytes,
    *,
    expected_filetype: int = MH_DYLIB,
) -> bool:
    """Mirror `app_sign.rs::same_executable` proving original-vs-stripped Mach-O equivalence."""
    if len(unsigned_stripped) != len(signed_stripped) or len(unsigned_stripped) < 32:
        return False
    u_parsed = parse_thin_arm64_macho(unsigned_stripped)
    if u_parsed is None or u_parsed["filetype"] != expected_filetype:
        return False

    candidate = _retained_layout(signed_orig, signed_stripped, expected_filetype)
    if candidate is None:
        return False

    linker = None
    if unsigned_orig != unsigned_stripped:
        linker = _retained_layout(unsigned_orig, unsigned_stripped, expected_filetype)
        if linker is None:
            return False

    if linker is not None:
        if (
            linker["slot_start"] != candidate["slot_start"]
            or linker["vm_size_offset"] != candidate["vm_size_offset"]
        ):
            return False
        if any(b != 0 for b in unsigned_orig[linker["padding_start"] :]):
            return False
        for i in range(candidate["padding_start"], len(signed_orig)):
            b = signed_orig[i]
            if b != 0 and (i >= len(unsigned_orig) or unsigned_orig[i] != b):
                return False
    else:
        if any(b != 0 for b in signed_orig[candidate["padding_start"] :]):
            return False

    if unsigned_stripped == signed_stripped:
        return True
    vm_off = candidate["vm_size_offset"]
    return (
        unsigned_stripped[:vm_off] == signed_stripped[:vm_off]
        and unsigned_stripped[vm_off + 8 :] == signed_stripped[vm_off + 8 :]
    )


# ---------------------------------------------------------------------------
# Archive & filesystem safety validation (pre-1980 safe, bounded streaming)
# ---------------------------------------------------------------------------

def validate_relative_path(raw: str, *, allow_empty: bool = False, err_code: str = ERR_ARCHIVE_INVALID) -> str:
    if "\x00" in raw or "\\" in raw:
        raise SigningError(err_code, f"unsafe path character in {raw!r}")
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in raw):
        raise SigningError(err_code, f"control character in path {raw!r}")
    if raw.startswith("/"):
        raise SigningError(err_code, f"absolute path not allowed: {raw!r}")
    norm = raw.rstrip("/")
    if not norm:
        if allow_empty:
            return ""
        raise SigningError(err_code, "empty archive entry path")
    for seg in norm.split("/"):
        if seg in ("", ".", "..", "__MACOSX", ".DS_Store") or seg.startswith("._"):
            raise SigningError(err_code, f"unsafe or disallowed path segment {seg!r}")
    return norm


def validate_unix_mode(label: str, mode: int, *, is_dir: bool, err_code: str = ERR_ARCHIVE_INVALID) -> int:
    perm = mode & 0o7777
    if (perm & 0o7000) != 0:
        raise SigningError(err_code, f"{label}: setuid/setgid/sticky mode 0o{perm:o} not allowed")
    if (perm & 0o022) != 0:
        raise SigningError(err_code, f"{label}: group/world-writable mode 0o{perm:o} not allowed")
    if is_dir:
        if (perm & 0o777) != 0o755:
            raise SigningError(err_code, f"{label}: directory mode 0o{perm:o}, expected 0o755")
    else:
        if (perm & 0o444) != 0o444:
            raise SigningError(err_code, f"{label}: file mode 0o{perm:o} is not readable")
    return perm


def _check_zip_local_header_consistency(raw_zip: bytes, info: zipfile.ZipInfo, err_code: str) -> None:
    off = info.header_offset
    if off < 0 or off + 30 > len(raw_zip):
        raise SigningError(err_code, f"{info.filename}: invalid ZIP local header offset")
    if raw_zip[off : off + 4] != b"PK\x03\x04":
        raise SigningError(err_code, f"{info.filename}: missing ZIP local header magic")
    flags, method, _, _, _, _, _, name_len, _ = struct.unpack("<HHHHIIIHH", raw_zip[off + 6 : off + 30])
    if off + 30 + name_len > len(raw_zip):
        raise SigningError(err_code, f"{info.filename}: truncated ZIP local header filename")
    local_name = raw_zip[off + 30 : off + 30 + name_len].decode("utf-8", errors="strict")
    if local_name != info.filename:
        raise SigningError(err_code, f"{info.filename}: ZIP local header disagrees with central directory")
    if method != info.compress_type or (flags & 0x1) != (info.flag_bits & 0x1):
        raise SigningError(err_code, f"{info.filename}: ZIP local/central flags or compression mismatch")


def inspect_package_zip(
    zip_path: Path,
    *,
    root_name: str,
    min_zip_bytes: int,
    max_zip_bytes: int,
    max_extracted_bytes: int,
    max_entries: int,
    err_code: str,
) -> dict[str, Any]:
    if not zip_path.is_file() or zip_path.is_symlink():
        raise SigningError(err_code, "ZIP path must be a regular non-symlink file")
    st_zip = os.lstat(zip_path)
    if st_zip.st_size < min_zip_bytes or st_zip.st_size > max_zip_bytes:
        raise SigningError(
            err_code,
            f"ZIP size {st_zip.st_size} outside allowed {min_zip_bytes}..={max_zip_bytes} bytes",
        )
    raw = zip_path.read_bytes()
    if raw[:4] != b"PK\x03\x04":
        raise SigningError(err_code, "archive missing ZIP local file header magic")

    zip_sha256 = sha256_bytes(raw)
    dirs: dict[str, int] = {}
    file_meta: dict[str, tuple[int, int, str, bool]] = {}
    seen_lower: set[str] = set()
    total_uncompressed = 0

    try:
        zf = zipfile.ZipFile(io.BytesIO(raw), "r")
    except zipfile.BadZipFile as exc:
        raise SigningError(err_code, f"invalid ZIP archive: {exc}") from exc

    with zf:
        infos = zf.infolist()
        if not infos or len(infos) > max_entries:
            raise SigningError(err_code, f"ZIP entry count {len(infos)} outside 1..={max_entries}")
        if len(raw) - zf.start_dir > MAX_ZIP_CENTRAL_DIR_BYTES:
            raise SigningError(err_code, "ZIP central directory exceeds size cap")

        root_prefix = f"{root_name}/"
        for info in infos:
            name = info.filename
            if (info.flag_bits & 0x1) != 0:
                raise SigningError(err_code, f"{name}: encrypted ZIP entries are forbidden")
            if info.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
                raise SigningError(err_code, f"{name}: unsupported ZIP compression method")
            if info.create_system != 3:
                raise SigningError(err_code, f"{name}: ZIP member lacks Unix create_system")
            _check_zip_local_header_consistency(raw, info, err_code)

            unix_mode = info.external_attr >> 16
            ftype = unix_mode & 0o170000
            if ftype == stat.S_IFLNK:
                raise SigningError(err_code, f"{name}: symlink ZIP members are forbidden")
            if ftype not in (stat.S_IFDIR, stat.S_IFREG):
                raise SigningError(err_code, f"{name}: unsupported Unix file type 0o{ftype:o}")
            is_dir = ftype == stat.S_IFDIR
            if is_dir and info.file_size != 0:
                raise SigningError(err_code, f"{name}: directory carries non-zero data")
            if not is_dir and name.endswith("/"):
                raise SigningError(err_code, f"{name}: regular file ends with '/'")

            norm = validate_relative_path(name, err_code=err_code)
            if norm != root_name and not norm.startswith(root_prefix):
                raise SigningError(err_code, f"{norm}: entry sits outside {root_name}/")
            low = norm.lower()
            if low in seen_lower:
                raise SigningError(err_code, f"{norm}: duplicate or case-colliding ZIP entry")
            seen_lower.add(low)

            perm = validate_unix_mode(norm, unix_mode, is_dir=is_dir, err_code=err_code)
            if norm == root_name:
                if not is_dir:
                    raise SigningError(err_code, f"{root_name}: root entry must be a directory")
                continue

            rel = norm[len(root_prefix) :]
            parts = rel.split("/")
            for i in range(1, len(parts)):
                parent = "/".join(parts[:i])
                if parent in file_meta:
                    raise SigningError(err_code, f"{rel}: collides with file ancestor {parent}")
                dirs.setdefault(parent, 0o755)

            if is_dir:
                if rel in file_meta:
                    raise SigningError(err_code, f"{rel}: directory collides with file")
                dirs[rel] = perm
                continue

            if rel in dirs:
                raise SigningError(err_code, f"{rel}: file collides with directory")
            remaining = max_extracted_bytes - total_uncompressed
            if info.file_size > remaining:
                raise SigningError(err_code, f"ZIP extracted bytes exceed cap {max_extracted_bytes}")

            head = bytearray()
            hasher = hashlib.sha256()
            actual_size = 0
            with zf.open(info, "r") as member_fh:
                while True:
                    chunk = member_fh.read(min(256 * 1024, remaining - actual_size + 1))
                    if not chunk:
                        break
                    actual_size += len(chunk)
                    if actual_size > remaining:
                        raise SigningError(err_code, f"ZIP extracted bytes exceed cap {max_extracted_bytes}")
                    if len(head) < 8:
                        head.extend(chunk[: 8 - len(head)])
                    hasher.update(chunk)
            if actual_size != info.file_size:
                raise SigningError(err_code, f"{rel}: decompressed size mismatch")
            total_uncompressed += actual_size
            file_meta[rel] = (perm, actual_size, hasher.hexdigest(), is_macho_header(bytes(head)))

    return {
        "zip_bytes": len(raw),
        "zip_sha256": zip_sha256,
        "entry_count": len(infos),
        "extracted_bytes": total_uncompressed,
        "dirs": dirs,
        "file_meta": file_meta,
    }


def walk_extracted_package(
    root_dir: Path,
    *,
    root_name: str,
    max_extracted_bytes: int,
    max_entries: int,
    err_code: str,
) -> dict[str, Any]:
    if root_dir.name != root_name:
        raise SigningError(err_code, f"extracted root name {root_dir.name!r} != {root_name!r}")
    st_root = os.lstat(root_dir)
    if not stat.S_ISDIR(st_root.st_mode):
        raise SigningError(err_code, "extracted package root is not a real directory")
    validate_unix_mode(root_name, st_root.st_mode, is_dir=True, err_code=err_code)

    dirs: dict[str, int] = {}
    file_meta: dict[str, tuple[int, int, str]] = {}
    seen_lower: set[str] = {root_name.lower()}
    entry_count = 1
    total_bytes = 0

    for cur_root, dirnames, filenames in os.walk(root_dir, topdown=True, followlinks=False):
        dirnames.sort()
        filenames.sort()
        cur_p = Path(cur_root)
        real_dirs: list[str] = []
        for name in dirnames:
            child = cur_p / name
            rel = child.relative_to(root_dir).as_posix()
            validate_relative_path(f"{root_name}/{rel}", err_code=err_code)
            low = f"{root_name}/{rel}".lower()
            if low in seen_lower:
                raise SigningError(err_code, f"{rel}: case-colliding extracted directory")
            seen_lower.add(low)
            entry_count += 1
            if entry_count > max_entries:
                raise SigningError(err_code, f"extracted entry count exceeds {max_entries}")
            st = os.lstat(child)
            if not stat.S_ISDIR(st.st_mode):
                raise SigningError(err_code, f"{rel}: symlink or non-directory in extracted tree")
            dirs[rel] = validate_unix_mode(rel, st.st_mode, is_dir=True, err_code=err_code)
            real_dirs.append(name)
        dirnames[:] = real_dirs

        for name in filenames:
            child = cur_p / name
            rel = child.relative_to(root_dir).as_posix()
            validate_relative_path(f"{root_name}/{rel}", err_code=err_code)
            low = f"{root_name}/{rel}".lower()
            if low in seen_lower:
                raise SigningError(err_code, f"{rel}: case-colliding extracted file")
            seen_lower.add(low)
            entry_count += 1
            if entry_count > max_entries:
                raise SigningError(err_code, f"extracted entry count exceeds {max_entries}")
            st = os.lstat(child)
            if not stat.S_ISREG(st.st_mode):
                raise SigningError(err_code, f"{rel}: symlink or non-regular file in extracted tree")
            if st.st_nlink != 1:
                raise SigningError(err_code, f"{rel}: hardlinked file not allowed in extracted tree")
            perm = validate_unix_mode(rel, st.st_mode, is_dir=False, err_code=err_code)
            remaining = max_extracted_bytes - total_bytes
            if st.st_size > remaining:
                raise SigningError(err_code, f"extracted bytes exceed cap {max_extracted_bytes}")
            hasher = hashlib.sha256()
            size = 0
            with child.open("rb") as fh:
                while True:
                    chunk = fh.read(256 * 1024)
                    if not chunk:
                        break
                    size += len(chunk)
                    if size > remaining:
                        raise SigningError(err_code, f"extracted bytes exceed cap {max_extracted_bytes}")
                    hasher.update(chunk)
            total_bytes += size
            file_meta[rel] = (perm, size, hasher.hexdigest())

    return {
        "entry_count": entry_count,
        "extracted_bytes": total_bytes,
        "dirs": dirs,
        "file_meta": file_meta,
    }


def normalize_tree_timestamps(root: Path, mtime: int = CANONICAL_MTIME) -> None:
    """Stamp all regular files and directories bottom-up to a post-1980 UTC mtime."""
    for cur_root, dirnames, filenames in os.walk(root, topdown=False, followlinks=False):
        cur_p = Path(cur_root)
        for name in filenames:
            p = cur_p / name
            if not p.is_symlink():
                os.utime(p, (mtime, mtime))
        for name in dirnames:
            p = cur_p / name
            if not p.is_symlink():
                os.utime(p, (mtime, mtime))
    os.utime(root, (mtime, mtime))


# ---------------------------------------------------------------------------
# Upstream extraction, inside-out 4-target signing, and fresh re-extraction verify
# ---------------------------------------------------------------------------

def _extract_verified_cef_package(
    cef_archive_path: Path,
    dest_pkg_root: Path,
    *,
    policy: _PinnedPolicy,
) -> dict[str, Any]:
    """Verify exact pinned upstream CEF tar.bz2 and stream-extract framework + notices."""
    if not cef_archive_path.is_file() or cef_archive_path.is_symlink():
        raise SigningError(ERR_INPUT_MISMATCH, "CEF archive must be a regular non-symlink file")
    actual_bytes, actual_sha1, actual_sha256 = sha1_and_sha256_file(cef_archive_path)
    if actual_bytes > MAX_CEF_UPSTREAM_TAR_BZ2_BYTES or actual_bytes != policy.cef_archive_bytes:
        raise SigningError(
            ERR_INPUT_MISMATCH,
            f"CEF archive size {actual_bytes} != pinned {policy.cef_archive_bytes}",
        )
    if actual_sha1 != policy.cef_archive_sha1 or actual_sha256 != policy.cef_archive_sha256:
        raise SigningError(ERR_INPUT_MISMATCH, "CEF archive digest did not match fixed upstream pin")

    fw_prefix = f"{policy.cef_archive_top_dir}/Release/{FRAMEWORK_NAME}"
    native_map = {spec.rel_path: spec for spec in policy.framework_dylibs}
    notice_tar_map = {
        f"{policy.cef_archive_top_dir}/{spec.tar_rel_path}": spec
        for spec in policy.redistribution_notices
    }
    dest_fw_dir = dest_pkg_root / FRAMEWORK_NAME
    dest_fw_dir.mkdir(parents=True, exist_ok=False)

    fw_dirs: set[str] = set()
    fw_file_meta: dict[str, tuple[int, int, str]] = {}
    notice_meta: dict[str, tuple[int, int, str]] = {}
    seen_lower: set[str] = set()
    seen_natives: set[str] = set()
    total_tar_bytes = 0
    fw_extracted_bytes = 0
    notices_extracted_bytes = 0
    info_plist_bytes: bytes | None = None

    try:
        tf = tarfile.open(cef_archive_path, mode="r:bz2")
    except (tarfile.TarError, OSError) as exc:
        raise SigningError(ERR_ARCHIVE_INVALID, f"failed to open pinned CEF tar.bz2: {exc}") from exc

    with tf:
        for member in tf:
            cleaned = member.name[2:] if member.name.startswith("./") else member.name
            norm = validate_relative_path(cleaned, allow_empty=True, err_code=ERR_ARCHIVE_INVALID)
            if not norm:
                continue
            if norm.split("/", 1)[0] != policy.cef_archive_top_dir:
                raise SigningError(ERR_ARCHIVE_INVALID, "CEF tar entry outside pinned top directory")
            total_tar_bytes += max(0, member.size)
            if total_tar_bytes > MAX_CEF_TAR_STREAM_BYTES:
                raise SigningError(ERR_ARCHIVE_INVALID, "CEF tar uncompressed stream exceeded cap")

            if norm in notice_tar_map:
                nspec = notice_tar_map[norm]
                if not member.isreg() or member.issym() or member.islnk():
                    raise SigningError(
                        ERR_ARCHIVE_INVALID,
                        f"redistribution notice {nspec.tar_rel_path} is not a regular file",
                    )
                if (member.mode & 0o7000) != 0 or (member.mode & 0o111) != 0:
                    raise SigningError(
                        ERR_POLICY_VIOLATION,
                        f"redistribution notice {nspec.tar_rel_path} has disallowed mode",
                    )
                if member.size != nspec.expected_bytes:
                    raise SigningError(
                        ERR_POLICY_VIOLATION,
                        f"redistribution notice {nspec.tar_rel_path} size mismatch",
                    )
                ef = tf.extractfile(member)
                if ef is None:
                    raise SigningError(ERR_ARCHIVE_INVALID, f"unreadable notice {nspec.tar_rel_path}")
                ndata = ef.read(nspec.expected_bytes + 1)
                if len(ndata) != nspec.expected_bytes or is_macho_header(ndata):
                    raise SigningError(
                        ERR_POLICY_VIOLATION,
                        f"redistribution notice {nspec.tar_rel_path} invalid payload",
                    )
                ndigest = sha256_bytes(ndata)
                if ndigest != nspec.expected_sha256:
                    raise SigningError(
                        ERR_POLICY_VIOLATION,
                        f"redistribution notice {nspec.tar_rel_path} SHA-256 mismatch",
                    )
                notice_out = dest_pkg_root / nspec.bundle_rel_path
                notice_out.parent.mkdir(parents=True, exist_ok=True)
                notice_out.write_bytes(ndata)
                os.chmod(notice_out, 0o644)
                notice_meta[nspec.bundle_rel_path] = (0o644, len(ndata), ndigest)
                notices_extracted_bytes += len(ndata)
                continue

            if norm != fw_prefix and not norm.startswith(f"{fw_prefix}/"):
                continue
            rel = norm[len(fw_prefix) :].lstrip("/")
            if not rel:
                if not member.isdir():
                    raise SigningError(ERR_ARCHIVE_INVALID, "CEF framework root is not a directory")
                continue

            low = rel.lower()
            if low in seen_lower:
                raise SigningError(ERR_ARCHIVE_INVALID, f"duplicate/case-colliding CEF entry: {rel}")
            seen_lower.add(low)

            if "_CodeSignature" in rel.split("/"):
                raise SigningError(ERR_POLICY_VIOLATION, f"pre-existing _CodeSignature in CEF archive: {rel}")

            if member.isdir():
                if rel in fw_file_meta:
                    raise SigningError(ERR_ARCHIVE_INVALID, f"CEF dir collides with file: {rel}")
                for seg in rel.split("/"):
                    if seg.lower().endswith(DISALLOWED_NESTED_BUNDLE_SUFFIXES):
                        raise SigningError(ERR_POLICY_VIOLATION, f"disallowed nested bundle in CEF: {rel}")
                fw_dirs.add(rel)
                (dest_fw_dir / rel).mkdir(parents=True, exist_ok=True)
                continue

            if member.issym() or member.islnk() or not member.isreg():
                raise SigningError(
                    ERR_ARCHIVE_INVALID,
                    f"unexpected link or non-regular entry in shallow CEF framework: {rel}",
                )
            if rel in fw_dirs:
                raise SigningError(ERR_ARCHIVE_INVALID, f"CEF file collides with directory: {rel}")
            if (member.mode & 0o7000) != 0:
                raise SigningError(ERR_ARCHIVE_INVALID, f"CEF file has setuid/setgid/sticky mode: {rel}")

            remaining = MAX_CEF_FRAMEWORK_EXTRACTED_BYTES - fw_extracted_bytes
            if member.size > remaining:
                raise SigningError(ERR_ARCHIVE_INVALID, "CEF framework extracted bytes exceed cap")
            ef = tf.extractfile(member)
            if ef is None:
                raise SigningError(ERR_ARCHIVE_INVALID, f"unreadable CEF member: {rel}")

            out_path = dest_fw_dir / rel
            out_path.parent.mkdir(parents=True, exist_ok=True)
            parts = rel.split("/")
            for i in range(1, len(parts)):
                fw_dirs.add("/".join(parts[:i]))

            hasher = hashlib.sha256()
            head = bytearray()
            plist_buf = bytearray() if rel == "Resources/Info.plist" else None
            actual_sz = 0
            with out_path.open("wb") as out_fh:
                while True:
                    chunk = ef.read(min(256 * 1024, remaining - actual_sz + 1))
                    if not chunk:
                        break
                    actual_sz += len(chunk)
                    if actual_sz > remaining:
                        raise SigningError(ERR_ARCHIVE_INVALID, "CEF framework extracted bytes exceed cap")
                    if len(head) < 8:
                        head.extend(chunk[: 8 - len(head)])
                    hasher.update(chunk)
                    if plist_buf is not None:
                        plist_buf.extend(chunk)
                    out_fh.write(chunk)
            if actual_sz != member.size:
                raise SigningError(ERR_ARCHIVE_INVALID, f"CEF member size mismatch: {rel}")
            fw_extracted_bytes += actual_sz
            digest = hasher.hexdigest()

            if rel in native_map:
                spec = native_map[rel]
                if actual_sz != spec.expected_bytes or digest != spec.expected_sha256:
                    raise SigningError(ERR_POLICY_VIOLATION, f"CEF native binary {rel} digest/size mismatch")
                macho = parse_thin_arm64_macho(out_path.read_bytes())
                if macho is None or macho["filetype"] != MH_DYLIB:
                    raise SigningError(ERR_POLICY_VIOLATION, f"CEF native {rel} is not thin arm64 MH_DYLIB")
                os.chmod(out_path, 0o755)
                fw_file_meta[rel] = (0o755, actual_sz, digest)
                seen_natives.add(rel)
            else:
                if (member.mode & 0o111) != 0:
                    raise SigningError(ERR_POLICY_VIOLATION, f"CEF non-native file is executable: {rel}")
                if rel.lower().endswith((".dylib", ".so")) or is_macho_header(bytes(head)):
                    raise SigningError(ERR_POLICY_VIOLATION, f"unauthorized native binary in CEF: {rel}")
                os.chmod(out_path, 0o644)
                fw_file_meta[rel] = (0o644, actual_sz, digest)

            if plist_buf is not None:
                info_plist_bytes = bytes(plist_buf)

    if seen_natives != set(native_map):
        raise SigningError(ERR_POLICY_VIOLATION, "CEF framework missing required pinned native binaries")
    expected_notice_paths = {spec.bundle_rel_path for spec in policy.redistribution_notices}
    if set(notice_meta.keys()) != expected_notice_paths:
        raise SigningError(
            ERR_POLICY_VIOLATION,
            "CEF archive missing required upstream redistribution notices (LICENSE.txt, CREDITS.html, README.txt)",
        )
    for req in policy.required_resources:
        if req not in fw_file_meta:
            raise SigningError(ERR_POLICY_VIOLATION, f"CEF framework missing required resource: {req}")
    if info_plist_bytes is None:
        raise SigningError(ERR_POLICY_VIOLATION, "CEF framework missing Resources/Info.plist")
    try:
        fw_plist = plistlib.loads(info_plist_bytes)
    except Exception as exc:
        raise SigningError(ERR_POLICY_VIOLATION, "invalid CEF framework Info.plist") from exc
    for k, want in policy.framework_info_plist.items():
        if fw_plist.get(k) != want:
            raise SigningError(ERR_POLICY_VIOLATION, f"CEF framework Info.plist {k} mismatch")

    dir_count = 1 + len(fw_dirs)
    file_count = len(fw_file_meta)
    entry_count = dir_count + file_count
    if (
        dir_count != policy.fw_dir_count
        or file_count != policy.fw_file_count
        or entry_count != policy.fw_entry_count
        or fw_extracted_bytes != policy.fw_extracted_bytes
    ):
        raise SigningError(ERR_POLICY_VIOLATION, "CEF framework entry count or byte total mismatch")

    return {
        "fw_dirs": fw_dirs,
        "fw_file_meta": fw_file_meta,
        "notice_meta": notice_meta,
        "fw_extracted_bytes": fw_extracted_bytes,
        "notices_extracted_bytes": notices_extracted_bytes,
    }


def run_signing_pipeline(
    *,
    cef_archive_path: Path,
    output_zip_path: Path,
    team_id: str,
    receipt_json_path: Path | None = None,
    _runtime: _SigningRuntime = PRODUCTION_RUNTIME,
) -> dict[str, Any]:
    """Execute the complete fail-closed CEF-only signing & fresh re-extraction verify pipeline."""
    validated_team_id = validate_team_id(team_id)
    if output_zip_path.suffix != ".zip":
        raise SigningError(ERR_VALIDATION_FAILED, "output_zip must end with .zip")
    if output_zip_path.is_dir() or output_zip_path.is_symlink():
        raise SigningError(ERR_VALIDATION_FAILED, "output_zip must be a regular non-symlink file path")
    if receipt_json_path is not None and (receipt_json_path.is_dir() or receipt_json_path.is_symlink()):
        raise SigningError(ERR_VALIDATION_FAILED, "receipt_json must be a regular non-symlink file path")

    if _runtime.enforce_darwin_arm64:
        if sys.platform != "darwin" or platform.machine() != "arm64":
            raise SigningError(ERR_HOST_REFUSED, "Mini CEF runtime signing requires macOS arm64")
    if _runtime.enforce_non_root and hasattr(os, "geteuid") and os.geteuid() == 0:
        raise SigningError(
            ERR_SESSION_UNAVAILABLE,
            "refusing root execution; run as unprivileged primary_user inside active Aqua session",
        )

    policy = _runtime.policy
    targets = build_sign_targets(policy)

    # Check runtime-only extracted size budget before touching disk.
    notices_bytes = sum(n.expected_bytes for n in policy.redistribution_notices)
    projected_extracted = policy.fw_extracted_bytes + notices_bytes + (4 * 1024 * 1024)
    if projected_extracted > policy.max_runtime_extracted_bytes:
        raise SigningError(
            ERR_POLICY_VIOLATION,
            f"projected CEF runtime extracted bytes {projected_extracted} exceed cap {policy.max_runtime_extracted_bytes}",
        )

    work = Path(tempfile.mkdtemp(prefix="conn-mini-cef-sign-"))
    os.chmod(work, 0o700)
    tmp_out_zip: Path | None = None
    tmp_receipt: Path | None = None
    try:
        tmp_dir = work / "tmp"
        baseline_dir = work / "baseline"
        stage_root = work / "stage"
        out_dir = work / "out"
        verify_dir = work / "verify"
        compare_dir = work / "compare"
        for d in (tmp_dir, baseline_dir, stage_root, out_dir, verify_dir, compare_dir):
            d.mkdir(mode=0o700)

        # 1. Resolve exact unambiguous Developer ID Application identity for configured team.
        sec_res = run_fixed_tool(
            [_runtime.security_path, "find-identity", "-v", "-p", "codesigning"],
            tmp_dir=tmp_dir,
            timeout_secs=QUICK_TOOL_TIMEOUT_SECS,
            error_code_on_fail=ERR_IDENTITY_UNAVAILABLE,
        )
        if sec_res.returncode != 0:
            raise SigningError(ERR_IDENTITY_UNAVAILABLE, "security find-identity failed")
        identity_sha1 = resolve_signing_identity(sec_res.stdout, validated_team_id)

        # 2. Extract and verify pinned upstream CEF framework + redistribution notices.
        pkg_root = stage_root / policy.package_root_name
        pkg_root.mkdir(mode=0o755)
        cef_info = _extract_verified_cef_package(cef_archive_path, pkg_root, policy=policy)

        baseline_dirs: set[str] = {FRAMEWORK_NAME, "notices"}
        for d in cef_info["fw_dirs"]:
            baseline_dirs.add(f"{FRAMEWORK_NAME}/{d}")
        baseline_files: dict[str, tuple[int, int, str]] = {}
        for rel, meta in cef_info["fw_file_meta"].items():
            baseline_files[f"{FRAMEWORK_NAME}/{rel}"] = meta
        for nrel, nmeta in cef_info["notice_meta"].items():
            baseline_files[nrel] = nmeta

        os.chmod(pkg_root, 0o755)
        for cur_root, dirnames, _ in os.walk(pkg_root, followlinks=False):
            for d in dirnames:
                os.chmod(Path(cur_root) / d, 0o755)

        # Save immutable unsigned baseline copies of all 4 framework Mach-Os before codesign runs.
        baseline_macho_paths: dict[str, Path] = {}
        for t in targets:
            dst = baseline_dir / f"macho-{t.step}"
            shutil.copyfile(pkg_root / t.macho_rel_path, dst)
            os.chmod(dst, 0o600)
            baseline_macho_paths[t.macho_rel_path] = dst

        # 3. Strict inside-out Developer ID Application signing (3 dylibs + framework, ZERO entitlements).
        for t in targets:
            req = designated_requirement_for(t.signing_identifier, validated_team_id)
            argv = [
                _runtime.codesign_path,
                "--force",
                "--sign",
                identity_sha1,
                "--options",
                "runtime",
                "--timestamp",
                "--identifier",
                t.signing_identifier,
                "--requirements",
                f"=designated => {req}",
                str(pkg_root / t.target_rel_path),
            ]
            res = run_fixed_tool(
                argv,
                tmp_dir=tmp_dir,
                timeout_secs=SIGN_TOOL_TIMEOUT_SECS,
                error_code_on_fail=ERR_SIGN_FAILED,
            )
            if res.returncode != 0:
                combined = f"{res.stdout}\n{res.stderr}"
                if "errSecInteractionNotAllowed" in combined or "User interaction is not allowed" in combined:
                    raise SigningError(
                        ERR_SESSION_UNAVAILABLE,
                        "keychain rejected non-interactive signing (errSecInteractionNotAllowed)",
                    )
                raise SigningError(
                    ERR_SIGN_FAILED,
                    f"codesign failed for {t.signing_identifier} (exit {res.returncode})",
                )

        # Normalize modes on newly created _CodeSignature and stamp post-1980 mtimes before ditto.
        for cur_root, dirnames, filenames in os.walk(pkg_root, followlinks=False):
            cur_p = Path(cur_root)
            for d in dirnames:
                os.chmod(cur_p / d, 0o755)
            for f in filenames:
                p = cur_p / f
                rel = p.relative_to(pkg_root).as_posix()
                os.chmod(p, 0o755 if rel in baseline_macho_paths else 0o644)
        normalize_tree_timestamps(pkg_root, CANONICAL_MTIME)

        # 4. Package signed CEF runtime into sealed out/signed.zip via ditto.
        sealed_zip = out_dir / "signed.zip"
        zip_res = run_fixed_tool(
            [
                _runtime.ditto_path,
                "-c",
                "-k",
                "--keepParent",
                "--norsrc",
                "--noextattr",
                "--noacl",
                str(pkg_root),
                str(sealed_zip),
            ],
            tmp_dir=tmp_dir,
            timeout_secs=ARCHIVE_TOOL_TIMEOUT_SECS,
            error_code_on_fail=ERR_SIGN_FAILED,
        )
        if zip_res.returncode != 0 or not sealed_zip.is_file():
            raise SigningError(ERR_SIGN_FAILED, "ditto failed to package signed CEF runtime ZIP")

        # 5. Inspect sealed ZIP structure, bounds, and exact tree diff vs unsigned baseline.
        signed_zip_info = inspect_package_zip(
            sealed_zip,
            root_name=policy.package_root_name,
            min_zip_bytes=policy.min_runtime_zip_bytes,
            max_zip_bytes=policy.max_runtime_zip_bytes,
            max_extracted_bytes=policy.max_runtime_extracted_bytes,
            max_entries=MAX_RUNTIME_ARCHIVE_ENTRIES,
            err_code=ERR_VERIFY_FAILED,
        )

        expected_cs_files = {t.code_resources_rel_path for t in targets if t.code_resources_rel_path}
        expected_cs_dirs = {str(Path(p).parent.as_posix()) for p in expected_cs_files}
        if set(signed_zip_info["dirs"].keys()) != (baseline_dirs | expected_cs_dirs):
            raise SigningError(ERR_VERIFY_FAILED, "signed ZIP directory tree disagrees with unsigned baseline")
        if set(signed_zip_info["file_meta"].keys()) != (set(baseline_files.keys()) | expected_cs_files):
            raise SigningError(ERR_VERIFY_FAILED, "signed ZIP file inventory disagrees with unsigned baseline")

        for rel, (perm, sz, digest, is_macho) in signed_zip_info["file_meta"].items():
            if rel in expected_cs_files:
                if (perm & 0o777) != 0o644 or sz == 0 or is_macho:
                    raise SigningError(ERR_VERIFY_FAILED, f"invalid CodeResources entry: {rel}")
            elif rel in baseline_macho_paths:
                if (perm & 0o777) != 0o755 or not is_macho:
                    raise SigningError(ERR_VERIFY_FAILED, f"signed native binary mode/header invalid: {rel}")
            else:
                base_perm, base_sz, base_sha = baseline_files[rel]
                if perm != base_perm or sz != base_sz or digest != base_sha or is_macho:
                    raise SigningError(ERR_VERIFY_FAILED, f"signed archive mutated non-Mach-O file: {rel}")

        # 6. Freshly re-extract sealed ZIP into verify/ and bind every extracted file back to sealed ZIP.
        extract_res = run_fixed_tool(
            [
                _runtime.ditto_path,
                "-x",
                "-k",
                "--norsrc",
                "--noextattr",
                "--noacl",
                str(sealed_zip),
                str(verify_dir),
            ],
            tmp_dir=tmp_dir,
            timeout_secs=ARCHIVE_TOOL_TIMEOUT_SECS,
            error_code_on_fail=ERR_VERIFY_FAILED,
        )
        if extract_res.returncode != 0:
            raise SigningError(ERR_VERIFY_FAILED, "ditto failed to freshly re-extract signed ZIP")

        top_entries = sorted(p.name for p in verify_dir.iterdir())
        if top_entries != [policy.package_root_name]:
            raise SigningError(ERR_VERIFY_FAILED, "re-extracted signed ZIP contained unexpected top-level entries")

        verify_root = verify_dir / policy.package_root_name
        extracted_tree = walk_extracted_package(
            verify_root,
            root_name=policy.package_root_name,
            max_extracted_bytes=policy.max_runtime_extracted_bytes,
            max_entries=MAX_RUNTIME_ARCHIVE_ENTRIES,
            err_code=ERR_VERIFY_FAILED,
        )
        if set(extracted_tree["dirs"].keys()) != set(signed_zip_info["dirs"].keys()):
            raise SigningError(ERR_VERIFY_FAILED, "re-extracted directory set disagrees with sealed ZIP")
        zip_meta_cmp = {k: (v[0], v[1], v[2]) for k, v in signed_zip_info["file_meta"].items()}
        if extracted_tree["file_meta"] != zip_meta_cmp:
            raise SigningError(ERR_VERIFY_FAILED, "re-extracted files disagree with sealed ZIP")

        # 7. Verify all 4 targets in the freshly re-extracted tree:
        #    codesign --verify, -dvvv, -d -r -, -d --entitlements (ZERO), and --remove-signature diff.
        verified_targets: list[dict[str, Any]] = []
        for t in targets:
            target_path = verify_root / t.target_rel_path
            macho_path = verify_root / t.macho_rel_path
            req = designated_requirement_for(t.signing_identifier, validated_team_id)

            verify_argv = [_runtime.codesign_path, "--verify", "--strict"]
            if t.kind != "macho_dylib":
                verify_argv.append("--deep")
            verify_argv.extend(["--verbose=4", str(target_path)])
            v_res = run_fixed_tool(
                verify_argv,
                tmp_dir=tmp_dir,
                timeout_secs=QUICK_TOOL_TIMEOUT_SECS,
                error_code_on_fail=ERR_VERIFY_FAILED,
            )
            if v_res.returncode != 0:
                raise SigningError(ERR_VERIFY_FAILED, f"codesign --verify failed for {t.signing_identifier}")

            d_res = run_fixed_tool(
                [_runtime.codesign_path, "-dvvv", str(target_path)],
                tmp_dir=tmp_dir,
                timeout_secs=QUICK_TOOL_TIMEOUT_SECS,
                error_code_on_fail=ERR_VERIFY_FAILED,
            )
            if d_res.returncode != 0:
                raise SigningError(ERR_VERIFY_FAILED, f"codesign -dvvv failed for {t.signing_identifier}")
            verify_signature_details(
                f"{d_res.stdout}\n{d_res.stderr}",
                t.signing_identifier,
                validated_team_id,
            )

            r_res = run_fixed_tool(
                [_runtime.codesign_path, "-d", "-r", "-", str(target_path)],
                tmp_dir=tmp_dir,
                timeout_secs=QUICK_TOOL_TIMEOUT_SECS,
                error_code_on_fail=ERR_VERIFY_FAILED,
            )
            if r_res.returncode != 0:
                raise SigningError(ERR_VERIFY_FAILED, f"codesign -d -r - failed for {t.signing_identifier}")
            verify_designated_requirement(f"{r_res.stdout}\n{r_res.stderr}", req)

            e_res = run_fixed_tool(
                [_runtime.codesign_path, "-d", "--entitlements", "-", "--xml", str(target_path)],
                tmp_dir=tmp_dir,
                timeout_secs=QUICK_TOOL_TIMEOUT_SECS,
                error_code_on_fail=ERR_VERIFY_FAILED,
            )
            if e_res.returncode != 0:
                raise SigningError(ERR_VERIFY_FAILED, f"codesign -d --entitlements failed for {t.signing_identifier}")
            verify_no_entitlements(e_res.stdout, label=t.signing_identifier)

            # Original-vs-stripped thin arm64 MH_DYLIB equivalence via codesign --remove-signature.
            unsigned_orig_path = baseline_macho_paths[t.macho_rel_path]
            unsigned_copy = compare_dir / f"unsigned-{t.step}"
            signed_copy = compare_dir / f"signed-{t.step}"
            shutil.copyfile(unsigned_orig_path, unsigned_copy)
            shutil.copyfile(macho_path, signed_copy)
            os.chmod(unsigned_copy, 0o700)
            os.chmod(signed_copy, 0o700)

            for copy_path in (unsigned_copy, signed_copy):
                rm_res = run_fixed_tool(
                    [_runtime.codesign_path, "--remove-signature", str(copy_path)],
                    tmp_dir=tmp_dir,
                    timeout_secs=QUICK_TOOL_TIMEOUT_SECS,
                    error_code_on_fail=ERR_VERIFY_FAILED,
                )
                if rm_res.returncode != 0:
                    if copy_path == unsigned_copy:
                        parsed_u = parse_thin_arm64_macho(unsigned_orig_path.read_bytes())
                        if parsed_u is not None and parsed_u["code_signature"] is None:
                            continue
                    raise SigningError(
                        ERR_VERIFY_FAILED,
                        f"codesign --remove-signature failed for {t.signing_identifier}",
                    )

            if not same_executable_pair(
                unsigned_orig_path.read_bytes(),
                unsigned_copy.read_bytes(),
                macho_path.read_bytes(),
                signed_copy.read_bytes(),
                expected_filetype=t.macho_filetype,
            ):
                raise SigningError(
                    ERR_VERIFY_FAILED,
                    f"{t.signing_identifier}: failed original-vs-stripped thin arm64 MH_DYLIB equivalence",
                )

            _, signed_sz, signed_sha = extracted_tree["file_meta"][t.macho_rel_path]
            verified_targets.append(
                {
                    "step": t.step,
                    "kind": t.kind,
                    "target_path": t.target_rel_path,
                    "macho_path": t.macho_rel_path,
                    "identifier": t.signing_identifier,
                    "team_id": validated_team_id,
                    "hardened_runtime": True,
                    "library_validation_intact": True,
                    "entitlements": [],
                    "signed_macho_bytes": signed_sz,
                    "signed_macho_sha256": signed_sha,
                }
            )

        # 8. Atomically write verified signed ZIP (never before all checks pass).
        try:
            output_zip_path.parent.mkdir(parents=True, exist_ok=True)
            tmp_out_zip = output_zip_path.parent / f".{output_zip_path.name}.tmp.{os.getpid()}"
            if tmp_out_zip.exists():
                tmp_out_zip.unlink()
            shutil.copyfile(sealed_zip, tmp_out_zip)
            os.chmod(tmp_out_zip, 0o644)
            os.replace(tmp_out_zip, output_zip_path)
            tmp_out_zip = None
        except OSError as exc:
            raise SigningError(ERR_OUTPUT_FAILED, f"failed to write verified signed ZIP: {exc}") from exc

        receipt: dict[str, Any] = {
            "schema_version": RECEIPT_SCHEMA_VERSION,
            "target": "commander-cef-runtime-darwin-arm64",
            "cache_key": f"{policy.cef_version}-{CEF_PLATFORM}",
            "package_root_name": policy.package_root_name,
            "team_id": validated_team_id,
            "hardened_runtime": True,
            "library_validation_intact": True,
            "entitlements": [],
            "commander_app_signing_enabled": COMMANDER_APP_SIGNING_ENABLED,
            "production_rollout_gate": PRODUCTION_ROLLOUT_GATE,
            "cef_version": policy.cef_version,
            "cef_platform": CEF_PLATFORM,
            "cef_archive_sha256": policy.cef_archive_sha256,
            "redistribution_notices": [
                {
                    "upstream_path": spec.tar_rel_path,
                    "package_path": spec.bundle_rel_path,
                    "bytes": spec.expected_bytes,
                    "sha256": spec.expected_sha256,
                }
                for spec in policy.redistribution_notices
            ],
            "signed_zip_path": str(output_zip_path),
            "signed_zip_sha256": signed_zip_info["zip_sha256"],
            "signed_zip_bytes": signed_zip_info["zip_bytes"],
            "signed_entry_count": signed_zip_info["entry_count"],
            "signed_extracted_bytes": signed_zip_info["extracted_bytes"],
            "signed_targets": verified_targets,
        }

        if receipt_json_path is not None:
            try:
                receipt_json_path.parent.mkdir(parents=True, exist_ok=True)
                tmp_receipt = receipt_json_path.parent / f".{receipt_json_path.name}.tmp.{os.getpid()}"
                tmp_receipt.write_text(json.dumps(receipt, indent=2, sort_keys=True) + "\n", encoding="utf-8")
                os.chmod(tmp_receipt, 0o644)
                os.replace(tmp_receipt, receipt_json_path)
                tmp_receipt = None
            except OSError as exc:
                raise SigningError(ERR_OUTPUT_FAILED, f"failed to write receipt JSON: {exc}") from exc

        return receipt
    finally:
        if tmp_out_zip is not None and tmp_out_zip.exists():
            tmp_out_zip.unlink()
        if tmp_receipt is not None and tmp_receipt.exists():
            tmp_receipt.unlink()
        shutil.rmtree(work, ignore_errors=True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="mini_sign_chromium_runtime.py",
        description=(
            "Narrow trusted Mini signing executable for the pinned standalone CEF runtime "
            "(3 nested dylibs + Chromium Embedded Framework.framework + redistribution notices). "
            "No Commander app dependency; no caller-supplied targets, identities, or entitlements."
        ),
        allow_abbrev=False,
    )
    parser.add_argument(
        "--team-id",
        required=True,
        help="10-character uppercase alphanumeric Apple Team ID from root-owned apple-signing.toml.",
    )
    parser.add_argument("--cef-archive", required=True, help="Local copy of pinned upstream CEF tar.bz2.")
    parser.add_argument("--output-zip", required=True, help="Destination path for verified signed CEF runtime ZIP.")
    parser.add_argument("--receipt-json", default=None, help="Optional destination path for signing receipt JSON.")
    args = parser.parse_args(argv)

    try:
        receipt = run_signing_pipeline(
            cef_archive_path=Path(args.cef_archive),
            output_zip_path=Path(args.output_zip),
            team_id=args.team_id,
            receipt_json_path=Path(args.receipt_json) if args.receipt_json else None,
            _runtime=PRODUCTION_RUNTIME,
        )
        sys.stdout.write(json.dumps(receipt, indent=2, sort_keys=True) + "\n")
        return 0
    except SigningError as exc:
        sys.stderr.write(f"mini_sign_chromium_runtime: {exc}\n")
        return 1


if __name__ == "__main__":
    raise SystemExit(main())

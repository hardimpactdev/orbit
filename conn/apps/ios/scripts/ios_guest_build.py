#!/usr/bin/env python3
"""Standalone unsigned Release build and offscreen simulator test runner for `nick-vm`.

Executes ONLY inside a disposable VMPal clone of stopped `nick-vm` (refuses to run on
physical signing host `nick`). Designed to be embedded directly into the Technician
(`crates/agent/src/macos/polar_release.rs`) and run under `/usr/bin/python3 -I`
(macOS system Python 3.9.6+ in the guest) with stdlib only (no PyYAML or third-party
dependencies). Physical `nick` host invocations of `ios_release.py` continue to use
`/usr/local/bin/python3 -I`.

Callable interface (invoked inside the guest via `vmpal exec`):

    /usr/bin/python3 -I polar-build.py \\
        --orbit-archive polar-orbit.tar.gz \\
        --designkit-archive polar-design-kit.tar.gz \\
        --build-number <positive-decimal-int> \\
        --output-zip polar-unsigned.zip \\
        --work-dir polar-work-<build> \\
        [--expected-marketing-version <X.Y.Z>] \\
        [--output-report polar-build-report.json]

Build & verification steps (all fail closed):
    1. Verify macOS VM guest (`kern.hv_vmm_present == 1`, `hostname -s != nick`).
    2. Safely extract pinned Orbit and sibling DesignKit tarballs into isolated work dir.
    3. Verify `project.yml`, run `xcodegen generate --spec project.yml`, verify `Conn.xcodeproj`.
    4. Run `apps/ios/scripts/ios-bindings.sh --check` and `apps/ios/scripts/build-core.sh`.
    5. Create a dedicated disposable iOS simulator, run full `Conn` scheme simulator tests
       (`ConnTests` + `ConnUITests`) offscreen with `CODE_SIGNING_ALLOWED=NO`, verify exact
       `xcresulttool` summary & bundle test nodes, and unconditionally delete the simulator.
    6. Archive generic iOS Release `Conn.app` with `CODE_SIGNING_ALLOWED=NO` and assigned
       `CURRENT_PROJECT_VERSION=<build-number>`, verify unsigned bundle/Info.plist/Mach-O.
    7. Package `Conn.app` with `ditto -c -k --keepParent --norsrc --noextattr --noacl`.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
import grp
import json
import os
from pathlib import Path, PurePosixPath
import plistlib
import re
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
from typing import Any, Dict, List, Optional, Tuple

SCHEMA_GUEST_REPORT = "conn-ios-guest-build-report/1"
BUNDLE_NAME = "Conn.app"
BUNDLE_ID = "com.nckrtl.conn.ios"
EXECUTABLE_NAME = "Conn"
TEAM_ID = "9SVJ4SYB9B"
EXPECTED_DESIGNKIT_REL = "../../../../design-kit/DesignKit"
FORBIDDEN_SIGNING_HOST = "nick"

SAFE_HOME_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")
BUILD_INT_RE = re.compile(r"^[1-9][0-9]*$")
VERSION_RE = re.compile(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:\.(0|[1-9][0-9]*))?$")
BREW_VERSION_RE = re.compile(r"^[0-9]+(?:\.[0-9A-Za-z._-]+)*$")
CANONICAL_IOS_RUNTIME_RE = re.compile(r"^com\.apple\.CoreSimulator\.SimRuntime\.iOS-\d+(?:-\d+)+$")
TRUSTED_CELLAR_GROUPS = frozenset(("admin", "wheel"))
MACOS_ADMIN_GID = 80

# Thin arm64 iOS Mach-O constants
MH_MAGIC_64 = 0xFEEDFACF
CPU_TYPE_ARM64 = 0x0100000C
CPU_SUBTYPE_ARM64_ALL = 0
MH_EXECUTE = 2
LC_VERSION_MIN_IPHONEOS = 0x25
LC_BUILD_VERSION = 0x32
PLATFORM_IOS = 2

TOOL_TIMEOUT_QUICK = 120
TOOL_TIMEOUT_XCRESULT_DIAG = 30
TOOL_TIMEOUT_RUST = 20 * 60
TOOL_TIMEOUT_TEST = 20 * 60
TOOL_TIMEOUT_ARCHIVE = 20 * 60

# Fits cleanly inside polar_release.rs's MAX_GUEST_ERROR_MESSAGE_BYTES (240) and
# app_sign.rs's MAX_DIAGNOSTIC_BYTES (256) after the host error prefix.
MAX_TEST_FAILURE_DETAIL_BYTES = 180
MAX_DIAG_SCAN_BYTES = 512 * 1024
MAX_DIAG_ITEMS = 3

ANSI_ESCAPE_RE = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])")
CONTROL_OR_WS_RE = re.compile(r"[\x00-\x1f\x7f-\x9f\s]+")
SECRET_URL_CRED_RE = re.compile(r"(https?://)[^/\s:@]+:[^/\s@]+@")
_SECRET_VAL = r"(?:\\\"[^\"]*\\\"|\\'[^']*\\'|\"[^\"]*\"|'[^']*'|[^\s,;\"')]+)"
SECRET_COOKIE_RE = re.compile(
    rf"(?i)\b((?:set-)?cookie\s*:\s*)"
    rf"(?:[A-Za-z0-9_.-]+=(?:{_SECRET_VAL})?(?:\s*;\s*(?:[A-Za-z0-9_.-]+=(?:{_SECRET_VAL})?|[A-Za-z0-9_-]+))*|{_SECRET_VAL})"
)
SECRET_AUTH_RE = re.compile(
    rf"(?i)\b(authorization\s*:\s*(?:(?:bearer|basic|token|digest)\s+)?|bearer\s+|basic\s+){_SECRET_VAL}"
)
SECRET_TOKEN_RE = re.compile(r"\b(?:gh[pousr]_[A-Za-z0-9_]{16,}|github_pat_[A-Za-z0-9_]{16,}|AKIA[0-9A-Z]{16})\b")
SECRET_PEM_RE = re.compile(
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)"
)
SECRET_KV_RE = re.compile(
    rf"(?i)\b([A-Za-z0-9_.-]*(?:token|secret|password|passwd|cookie|api[_-]?key|access[_-]?key|"
    rf"private[_-]?key|session[_-]?id|credential)s?(?:\\?[\"'])?\s*[:=]\s*){_SECRET_VAL}"
)
WORK_PREFIX_RE = re.compile(r"/(?:[^\s:/]+/)*?(?:conn/apps/ios/|workspace/|design-kit/)")
LONG_ABS_SRC_RE = re.compile(r"/(?:[^\s:/]+/){2,}([^\s:/]+/[^\s:/]+:\d+(?::\d+)?:)")
ENV_NOISE_RE = re.compile(r"^(?:export\s+|setenv\s+|[A-Z][A-Z0-9_]{2,}=)")
COMPILER_ERROR_RE = re.compile(r"(?:^|:\s*)(?:fatal\s+)?error:\s*\S", re.IGNORECASE)
LINKER_ERROR_RE = re.compile(r"^(?:ld:\s*(?!warning:)\S|undefined symbols for architecture\b|duplicate symbol\b)", re.IGNORECASE)
UNDEFINED_SYM_HEADER_RE = re.compile(r"^undefined symbols for architecture\b", re.IGNORECASE)
REFERENCED_SYM_RE = re.compile(r'^"([^"]+)"\s*,\s*referenced from\b')
COMMAND_FAILED_RE = re.compile(r"^Command\s+\S.*\s+failed\b", re.IGNORECASE)

SYSTEM_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"
XCODEGEN_CANDIDATES = (
    Path("/opt/homebrew/bin/xcodegen"),
    Path("/usr/local/bin/xcodegen"),
    Path("/usr/bin/xcodegen"),
)

MAX_TAR_ENTRIES = 65536
MAX_TAR_BYTES = 2 * 1024 * 1024 * 1024


class GuestBuildError(Exception):
    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


@dataclass(frozen=True)
class GuestRuntime:
    platform: str
    home: Path
    xcodebuild_bin: Path
    xcrun_bin: Path
    ditto_bin: Path
    sysctl_bin: Path
    hostname_bin: Path
    bash_bin: Path
    xcodegen_candidates: Tuple[Path, ...] = XCODEGEN_CANDIDATES
    extra_env: Dict[str, str] = field(default_factory=dict)

    @classmethod
    def live(cls) -> GuestRuntime:
        home_raw = os.environ.get("HOME", "")
        if not home_raw or not home_raw.startswith("/"):
            raise GuestBuildError("invalid_environment", "HOME must be an absolute path")
        return cls(
            platform=sys.platform,
            home=Path(home_raw).resolve(),
            xcodebuild_bin=Path("/usr/bin/xcodebuild"),
            xcrun_bin=Path("/usr/bin/xcrun"),
            ditto_bin=Path("/usr/bin/ditto"),
            sysctl_bin=Path("/usr/sbin/sysctl"),
            hostname_bin=Path("/bin/hostname"),
            bash_bin=Path("/bin/bash"),
        )

    def tool_env(self, *, tmpdir: Path, cargo_target_dir: Optional[Path] = None) -> Dict[str, str]:
        cargo_bin = self.home / ".cargo" / "bin"
        path_parts = [str(cargo_bin)] if cargo_bin.is_dir() else []
        path_parts.append(SYSTEM_PATH)
        env: Dict[str, str] = {
            "PATH": ":".join(path_parts),
            "HOME": str(self.home),
            "USER": os.environ.get("USER", ""),
            "LOGNAME": os.environ.get("LOGNAME", os.environ.get("USER", "")),
            "TMPDIR": str(tmpdir),
            "LANG": "C",
            "LC_ALL": "C",
            "CARGO_INCREMENTAL": "0",
            "CARGO_BUILD_JOBS": "2",
        }
        if cargo_target_dir is not None:
            env["CARGO_TARGET_DIR"] = str(cargo_target_dir)
        if self.extra_env:
            env.update(self.extra_env)
        return env


def run_cmd(
    cmd: List[str],
    rt: GuestRuntime,
    *,
    cwd: Optional[Path] = None,
    tmpdir: Path,
    cargo_target_dir: Optional[Path] = None,
    timeout: int = TOOL_TIMEOUT_QUICK,
) -> subprocess.CompletedProcess:
    try:
        return subprocess.run(
            cmd,
            cwd=str(cwd) if cwd is not None else None,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=rt.tool_env(tmpdir=tmpdir, cargo_target_dir=cargo_target_dir),
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired:
        raise GuestBuildError("tool_timeout", f"command timed out: {Path(cmd[0]).name}")
    except OSError:
        raise GuestBuildError("tool_unavailable", f"required tool unavailable: {Path(cmd[0]).name}")


def _validate_home_rel_name(name: str, label: str) -> Path:
    if not SAFE_HOME_NAME_RE.match(name) or "/" in name or "\\" in name or ".." in name:
        raise GuestBuildError("unsafe_path", f"{label} must be a single safe filename under HOME")
    return Path(name)


def _is_trusted_cellar_group_writable(st: os.stat_result) -> bool:
    """Allow standard macOS Homebrew 0775 Cellar root owned by current user/root and admin/wheel."""
    if st.st_uid not in (0, os.geteuid()):
        return False
    if st.st_gid == MACOS_ADMIN_GID:
        return True
    try:
        return grp.getgrgid(st.st_gid).gr_name in TRUSTED_CELLAR_GROUPS
    except KeyError:
        return False


def _validate_xcodegen_candidate(cand: Path) -> Optional[Path]:
    """Validate a fixed xcodegen install path.

    Accepts either a non-writable regular executable directly at `cand` OR a Homebrew
    symlink `<prefix>/bin/xcodegen` resolving strictly to
    `<prefix>/Cellar/xcodegen/<version>/bin/xcodegen` (regular executable, no group/other
    write bits on the binary or its `xcodegen/<version>/bin` directories; Homebrew's
    shared `Cellar` root may be `0775` only when owned by current UID or root and group
    `admin`/`wheel`, never world-writable). Arbitrary symlinks are refused.
    """
    try:
        lstat = os.lstat(cand)
    except FileNotFoundError:
        return None
    except OSError:
        return None

    if not stat.S_ISLNK(lstat.st_mode):
        if not stat.S_ISREG(lstat.st_mode) or not os.access(cand, os.X_OK):
            return None
        if (lstat.st_mode & 0o022) != 0:
            raise GuestBuildError("tool_unsafe", "xcodegen binary is writable by group or others")
        return cand

    # Symlink: permit ONLY validated Homebrew Cellar version bin under the same prefix.
    if cand.parent.name != "bin" or cand.name != "xcodegen":
        raise GuestBuildError("tool_unsafe", "refusing unexpected xcodegen symlink path")
    prefix = cand.parent.parent.resolve()
    try:
        resolved = cand.resolve(strict=True)
    except OSError:
        raise GuestBuildError("tool_unsafe", "xcodegen symlink target does not exist")
    try:
        rel = resolved.relative_to(prefix)
    except ValueError:
        raise GuestBuildError("tool_unsafe", "refusing xcodegen symlink escaping Homebrew prefix")

    # Exact layout: Cellar/xcodegen/<version>/bin/xcodegen
    if (
        len(rel.parts) != 5
        or rel.parts[0] != "Cellar"
        or rel.parts[1] != "xcodegen"
        or not BREW_VERSION_RE.match(rel.parts[2])
        or rel.parts[3] != "bin"
        or rel.parts[4] != "xcodegen"
    ):
        raise GuestBuildError("tool_unsafe", "refusing xcodegen symlink outside validated Cellar/xcodegen/<ver>/bin/xcodegen")

    cur = prefix
    for idx, part in enumerate(rel.parts[:-1]):
        cur = cur / part
        dst = os.lstat(cur)
        if stat.S_ISLNK(dst.st_mode) or not stat.S_ISDIR(dst.st_mode):
            raise GuestBuildError("tool_unsafe", "xcodegen Cellar path contains unexpected symlink")
        if (dst.st_mode & 0o002) != 0:
            raise GuestBuildError("tool_unsafe", "xcodegen Cellar directory is writable by others")
        if (dst.st_mode & 0o020) != 0:
            if not (idx == 0 and part == "Cellar" and _is_trusted_cellar_group_writable(dst)):
                raise GuestBuildError("tool_unsafe", "xcodegen Cellar directory is writable by group or others")

    tst = os.lstat(resolved)
    if stat.S_ISLNK(tst.st_mode) or not stat.S_ISREG(tst.st_mode) or not os.access(resolved, os.X_OK):
        raise GuestBuildError("tool_unsafe", "xcodegen Cellar target is not a regular executable")
    if (tst.st_mode & 0o022) != 0:
        raise GuestBuildError("tool_unsafe", "xcodegen Cellar binary is writable by group or others")
    return resolved


def _find_xcodegen(rt: GuestRuntime) -> Path:
    for cand in rt.xcodegen_candidates:
        validated = _validate_xcodegen_candidate(cand)
        if validated is not None:
            return validated
    raise GuestBuildError("tool_unavailable", "xcodegen binary not found at fixed guest paths")


def verify_guest_vm_host(rt: GuestRuntime, tmpdir: Path) -> str:
    """Refuse to run anywhere except inside a disposable macOS VM guest (never physical nick)."""
    if rt.platform != "darwin":
        raise GuestBuildError("host_refused", "guest build runs inside macOS VM guest only")
    for bin_path in (rt.xcodebuild_bin, rt.xcrun_bin, rt.ditto_bin, rt.sysctl_bin, rt.hostname_bin, rt.bash_bin):
        if not bin_path.is_file() or not os.access(bin_path, os.X_OK):
            raise GuestBuildError("tool_unavailable", f"required guest tool missing: {bin_path.name}")

    hv = run_cmd([str(rt.sysctl_bin), "-n", "kern.hv_vmm_present"], rt, tmpdir=tmpdir)
    if hv.returncode != 0 or hv.stdout.decode("utf-8", "replace").strip() != "1":
        raise GuestBuildError("host_refused", "guest build must run inside a VM (kern.hv_vmm_present != 1)")

    hn = run_cmd([str(rt.hostname_bin), "-s"], rt, tmpdir=tmpdir)
    short_host = hn.stdout.decode("utf-8", "replace").strip() if hn.returncode == 0 else ""
    if not short_host or short_host.lower() == FORBIDDEN_SIGNING_HOST:
        raise GuestBuildError("host_refused", "guest build refuses to run on physical signing host nick")
    return short_host


def safe_extract_tar_gz(archive_path: Path, dest_dir: Path, *, label: str) -> None:
    """Extract a tar.gz strictly inside `dest_dir`, rejecting traversal, escaping links, and devices."""
    if archive_path.is_symlink() or not archive_path.is_file():
        raise GuestBuildError("archive_missing", f"{label} archive is missing or a symlink")
    dest_resolved = dest_dir.resolve()
    try:
        with tarfile.open(archive_path, "r:gz") as tf:
            members = tf.getmembers()
            if not members or len(members) > MAX_TAR_ENTRIES:
                raise GuestBuildError("archive_unsafe", f"{label} archive entry count out of bounds")
            total_bytes = 0
            for m in members:
                if m.isdev() or m.ischr() or m.isblk() or m.isfifo():
                    raise GuestBuildError("archive_unsafe", f"{label} archive contains special device entry")
                raw = m.name
                if raw.startswith("/") or "\\" in raw or "\x00" in raw:
                    raise GuestBuildError("archive_unsafe", f"{label} archive contains unsafe path")
                parts = PurePosixPath(raw).parts
                if any(p == ".." for p in parts):
                    raise GuestBuildError("archive_unsafe", f"{label} archive contains path traversal")
                target = (dest_resolved / raw).resolve()
                if target != dest_resolved and not target.is_relative_to(dest_resolved):
                    raise GuestBuildError("archive_unsafe", f"{label} archive escapes destination directory")
                if m.issym() or m.islnk():
                    link_base = target.parent if m.issym() else dest_resolved
                    link_target = (link_base / m.linkname).resolve()
                    if link_target != dest_resolved and not link_target.is_relative_to(dest_resolved):
                        raise GuestBuildError("archive_unsafe", f"{label} archive contains escaping link")
                if m.isfile():
                    total_bytes += m.size
                    if total_bytes > MAX_TAR_BYTES:
                        raise GuestBuildError("archive_unsafe", f"{label} archive exceeds extracted size cap")
            tf.extractall(dest_resolved, members=members)
    except GuestBuildError:
        raise
    except (tarfile.TarError, OSError):
        raise GuestBuildError("archive_unsafe", f"failed to safely read or extract {label} tar.gz")


@dataclass(frozen=True)
class ProjectSpecInfo:
    marketing_version: str
    deployment_target: str
    designkit_rel: str


def parse_and_verify_project_yml(ios_dir: Path, repo_root: Path, expected_version: Optional[str]) -> ProjectSpecInfo:
    """Stdlib-only validation of project.yml (no PyYAML required in guest)."""
    spec_path = ios_dir / "project.yml"
    if spec_path.is_symlink() or not spec_path.is_file():
        raise GuestBuildError("project_invalid", "conn/apps/ios/project.yml is missing")
    text = spec_path.read_text(encoding="utf-8")

    def extract_one(pattern: str, name: str) -> str:
        matches = re.findall(pattern, text, re.M)
        if not matches:
            raise GuestBuildError("project_invalid", f"project.yml missing {name}")
        return matches[0]

    marketing_version = extract_one(r'^\s*MARKETING_VERSION:\s*"?([0-9]+(?:\.[0-9]+){1,2})"?\s*$', "MARKETING_VERSION")
    if not VERSION_RE.match(marketing_version):
        raise GuestBuildError("project_invalid", "project.yml MARKETING_VERSION is invalid")
    if expected_version is not None and marketing_version != expected_version:
        raise GuestBuildError(
            "version_mismatch",
            f"project.yml MARKETING_VERSION ({marketing_version}) does not match expected ({expected_version})",
        )

    bundle_id = extract_one(r'^\s*PRODUCT_BUNDLE_IDENTIFIER:\s*"?([^"\s]+)"?\s*$', "PRODUCT_BUNDLE_IDENTIFIER")
    if bundle_id != BUNDLE_ID:
        raise GuestBuildError("project_invalid", f"unexpected PRODUCT_BUNDLE_IDENTIFIER: {bundle_id}")

    team_id = extract_one(r'^\s*DEVELOPMENT_TEAM:\s*"?([A-Z0-9]+)"?\s*$', "DEVELOPMENT_TEAM")
    if team_id != TEAM_ID:
        raise GuestBuildError("project_invalid", f"unexpected DEVELOPMENT_TEAM: {team_id}")

    deployment_target = extract_one(r'^\s*iOS:\s*"([0-9.]+)"\s*$', "deploymentTarget.iOS")
    dk_match = re.search(r"^\s*DesignKit:\s*\n\s*path:\s*([^\s#]+)\s*$", text, re.M)
    if not dk_match:
        raise GuestBuildError("project_invalid", "project.yml missing DesignKit package path")
    designkit_rel = dk_match.group(1).strip('"').strip("'")
    if designkit_rel != EXPECTED_DESIGNKIT_REL:
        raise GuestBuildError("project_invalid", f"unexpected DesignKit path in project.yml: {designkit_rel}")

    resolved_dk = Path(os.path.normpath(ios_dir / designkit_rel))
    expected_dk = Path(os.path.normpath(repo_root.parent / "design-kit" / "DesignKit"))
    if resolved_dk.is_relative_to(repo_root) or resolved_dk != expected_dk:
        raise GuestBuildError("project_invalid", "DesignKit path must resolve outside workspace to sibling design-kit/DesignKit")
    if not (resolved_dk / "Package.swift").is_file():
        raise GuestBuildError("designkit_missing", "sibling DesignKit/Package.swift not found")

    for req_src in ("Conn", "ConnCore/Generated/conn_ffi.swift", "ConnTests", "ConnUITests"):
        if not (ios_dir / req_src).exists():
            raise GuestBuildError("project_invalid", f"required source missing: {req_src}")

    return ProjectSpecInfo(
        marketing_version=marketing_version,
        deployment_target=deployment_target,
        designkit_rel=designkit_rel,
    )


def verify_generated_pbxproj(ios_dir: Path, expected_designkit_rel: str) -> None:
    pbx = ios_dir / "Conn.xcodeproj" / "project.pbxproj"
    if pbx.is_symlink() or not pbx.is_file():
        raise GuestBuildError("project_invalid", "generated Conn.xcodeproj/project.pbxproj is missing")
    text = pbx.read_text(encoding="utf-8")
    refs = set(re.findall(r'(?:relativePath|path) = "?([^";]*design-kit[^";]*)"?;', text))
    refs |= set(re.findall(r'XCLocalSwiftPackageReference "([^"]+)"', text))
    if not refs or refs != {expected_designkit_rel}:
        raise GuestBuildError("project_invalid", "generated Conn.xcodeproj DesignKit reference disagrees with project.yml")


def _parse_version_tuple(raw: str) -> Tuple[int, ...]:
    parts = [int(p) for p in raw.split(".") if p.isdigit()]
    return tuple(parts) if parts else (0,)


def _list_iphone_devicetypes(rt: GuestRuntime, tmpdir: Path) -> Dict[str, Tuple[int, str]]:
    dt_res = run_cmd([str(rt.xcrun_bin), "simctl", "list", "devicetypes", "--json"], rt, tmpdir=tmpdir)
    if dt_res.returncode != 0:
        raise GuestBuildError("simctl_failed", "xcrun simctl list devicetypes failed")
    try:
        devicetypes = json.loads(dt_res.stdout.decode("utf-8")).get("devicetypes", [])
    except (UnicodeDecodeError, json.JSONDecodeError, AttributeError):
        raise GuestBuildError("simctl_failed", "simctl list devicetypes returned malformed JSON")
    if not isinstance(devicetypes, list):
        raise GuestBuildError("simctl_failed", "simctl list devicetypes returned malformed JSON")

    iphones: Dict[str, Tuple[int, str]] = {}
    for item in devicetypes:
        if not isinstance(item, dict):
            continue
        ident = item.get("identifier", "")
        name = str(item.get("name", ""))
        family = item.get("productFamily", "")
        if not isinstance(ident, str) or not ident or ("iPhone" not in ident and family != "iPhone"):
            continue
        priority = 2 if "Pro" in name and "Max" not in name else 1
        iphones[ident] = (priority, ident)
    return iphones


def _find_matching_ios_target(
    deployment_target: str,
    rt: GuestRuntime,
    tmpdir: Path,
) -> Optional[Tuple[str, str]]:
    rt_res = run_cmd([str(rt.xcrun_bin), "simctl", "list", "runtimes", "--json"], rt, tmpdir=tmpdir)
    if rt_res.returncode != 0:
        raise GuestBuildError("simctl_failed", "xcrun simctl list runtimes failed")
    try:
        runtimes = json.loads(rt_res.stdout.decode("utf-8")).get("runtimes", [])
    except (UnicodeDecodeError, json.JSONDecodeError, AttributeError):
        raise GuestBuildError("simctl_failed", "simctl list runtimes returned malformed JSON")
    if not isinstance(runtimes, list):
        raise GuestBuildError("simctl_failed", "simctl list runtimes returned malformed JSON")

    min_ver = _parse_version_tuple(deployment_target)
    candidate_runtimes: List[Tuple[Tuple[int, ...], str, Optional[List[Any]]]] = []
    for item in runtimes:
        if not isinstance(item, dict):
            continue
        if item.get("isAvailable") is not True:
            continue
        ident = item.get("identifier", "")
        platform = item.get("platform", "")
        ver = str(item.get("version", ""))
        if not isinstance(ident, str) or ("iOS" not in ident and platform != "iOS"):
            continue
        vt = _parse_version_tuple(ver)
        if vt >= min_ver:
            if "supportedDeviceTypes" in item and item.get("supportedDeviceTypes") is not None:
                raw_supported = item.get("supportedDeviceTypes")
                supported: Optional[List[Any]] = raw_supported if isinstance(raw_supported, list) else []
            else:
                supported = None
            candidate_runtimes.append((vt, ident, supported))
    if not candidate_runtimes:
        return None

    all_iphones = _list_iphone_devicetypes(rt, tmpdir)
    if not all_iphones:
        return None

    ranked: List[Tuple[Tuple[int, ...], bool, int, str, List[Tuple[int, str]]]] = []
    for vt, ident, supported in candidate_runtimes:
        if supported is None:
            compat = list(all_iphones.values())
        else:
            compat_map: Dict[str, Tuple[int, str]] = {}
            for dt in supported:
                if not isinstance(dt, dict):
                    continue
                dt_ident = dt.get("identifier", "")
                if isinstance(dt_ident, str) and dt_ident in all_iphones:
                    compat_map[dt_ident] = all_iphones[dt_ident]
            compat = list(compat_map.values())
        if not compat:
            continue
        is_canonical = bool(CANONICAL_IOS_RUNTIME_RE.match(ident))
        ranked.append((vt, is_canonical, len(compat), ident, compat))

    if not ranked:
        return None

    ranked.sort(key=lambda entry: (entry[0], entry[1], entry[2], entry[3]), reverse=True)
    _, _, _, chosen_runtime, compat_iphones = ranked[0]
    compat_iphones.sort(key=lambda pair: (pair[0], pair[1]), reverse=True)
    return compat_iphones[0][1], chosen_runtime


def select_simulator_target(deployment_target: str, rt: GuestRuntime, tmpdir: Path) -> Tuple[str, str, bool]:
    """Select an available iOS simulator runtime >= deployment_target and a compatible iPhone device type.

    On a freshly cloned disposable `nick-vm` guest, CoreSimulator may not have registered
    pre-installed local runtime disk images yet. Perform at most one guest-only local
    `xcrun simctl runtime rescan` (never downloads) before failing closed.
    """
    rescanned = False
    target = _find_matching_ios_target(deployment_target, rt, tmpdir)
    if target is None:
        rescan = run_cmd([str(rt.xcrun_bin), "simctl", "runtime", "rescan"], rt, tmpdir=tmpdir)
        if rescan.returncode != 0:
            raise GuestBuildError(
                "simulator_unavailable",
                f"no available iOS simulator runtime >= {deployment_target} and simctl runtime rescan failed",
            )
        rescanned = True
        target = _find_matching_ios_target(deployment_target, rt, tmpdir)
    if target is None:
        raise GuestBuildError(
            "simulator_unavailable",
            f"no compatible iOS simulator runtime >= {deployment_target} and iPhone device type found",
        )
    device_type, runtime_id = target
    return device_type, runtime_id, rescanned


def _normalize_utf8_text(text: str) -> str:
    return text.encode("utf-8", "replace").decode("utf-8")


def _truncate_utf8_bytes(text: str, max_bytes: int) -> str:
    text = _normalize_utf8_text(text)
    raw = text.encode("utf-8")
    if len(raw) <= max_bytes:
        return text
    suffix = "..."
    if max_bytes <= len(suffix):
        return suffix[:max_bytes]
    budget = max_bytes - len(suffix)
    out: List[str] = []
    used = 0
    for ch in text:
        clen = len(ch.encode("utf-8"))
        if used + clen > budget:
            break
        out.append(ch)
        used += clen
    return "".join(out).rstrip() + suffix


def _sanitize_diagnostic_text(raw: str) -> str:
    text = _normalize_utf8_text(raw)
    text = ANSI_ESCAPE_RE.sub("", text)
    text = SECRET_PEM_RE.sub("[REDACTED_PRIVATE_KEY]", text)

    cleaned_lines: List[str] = []
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or ENV_NOISE_RE.match(line):
            continue
        line = SECRET_URL_CRED_RE.sub(r"\1[REDACTED]@", line)
        line = SECRET_COOKIE_RE.sub(r"\1[REDACTED]", line)
        line = SECRET_AUTH_RE.sub(r"\1[REDACTED]", line)
        line = SECRET_TOKEN_RE.sub("[REDACTED]", line)
        line = SECRET_KV_RE.sub(r"\1[REDACTED]", line)
        line = WORK_PREFIX_RE.sub("", line)
        line = LONG_ABS_SRC_RE.sub(r"\1", line)
        line = CONTROL_OR_WS_RE.sub(" ", line).strip()
        if line:
            cleaned_lines.append(line)

    if not cleaned_lines:
        return ""
    return CONTROL_OR_WS_RE.sub(" ", " ".join(cleaned_lines)).strip()


def _decode_bounded_tail(data: Optional[bytes]) -> str:
    if not data:
        return ""
    if len(data) > MAX_DIAG_SCAN_BYTES:
        data = data[-MAX_DIAG_SCAN_BYTES:]
    return data.decode("utf-8", "replace")


def _extract_compiler_errors(stdout: Optional[bytes], stderr: Optional[bytes]) -> List[str]:
    primary: List[str] = []
    secondary: List[str] = []
    seen = set()

    for blob in (stdout, stderr):
        text = _decode_bounded_tail(blob)
        if not text:
            continue
        lines = text.splitlines()
        idx = 0
        while idx < len(lines):
            raw_line = ANSI_ESCAPE_RE.sub("", lines[idx]).strip()
            idx += 1
            if not raw_line or ENV_NOISE_RE.match(raw_line):
                continue

            if COMPILER_ERROR_RE.search(raw_line) or LINKER_ERROR_RE.match(raw_line):
                combined = raw_line
                if UNDEFINED_SYM_HEADER_RE.match(raw_line) and idx < len(lines):
                    next_line = ANSI_ESCAPE_RE.sub("", lines[idx]).strip()
                    sym_match = REFERENCED_SYM_RE.match(next_line)
                    if sym_match:
                        combined = f"{raw_line} {sym_match.group(1)}"
                        idx += 1
                clean = _sanitize_diagnostic_text(combined)
                if clean and clean not in seen:
                    seen.add(clean)
                    primary.append(clean)
                    if len(primary) >= MAX_DIAG_ITEMS:
                        return primary
            elif COMMAND_FAILED_RE.match(raw_line):
                clean = _sanitize_diagnostic_text(raw_line)
                if clean and clean not in seen and len(secondary) < MAX_DIAG_ITEMS:
                    seen.add(clean)
                    secondary.append(clean)

    return primary if primary else secondary


def _extract_xcresult_test_failures(
    xcresult_path: Path,
    rt: GuestRuntime,
    tmpdir: Path,
) -> List[str]:
    if not xcresult_path.exists():
        return []
    try:
        sum_res = run_cmd(
            [str(rt.xcrun_bin), "xcresulttool", "get", "test-results", "summary", "--path", str(xcresult_path)],
            rt,
            tmpdir=tmpdir,
            timeout=TOOL_TIMEOUT_XCRESULT_DIAG,
        )
    except Exception:
        return []
    if sum_res.returncode != 0 or not sum_res.stdout:
        return []
    try:
        summary = json.loads(sum_res.stdout.decode("utf-8", "replace"))
    except Exception:
        return []
    if not isinstance(summary, dict):
        return []

    raw_failures = summary.get("testFailures")
    if not isinstance(raw_failures, list):
        return []

    items: List[str] = []
    seen = set()
    for entry in raw_failures:
        if not isinstance(entry, dict):
            continue
        ident = entry.get("testIdentifierString")
        target = entry.get("targetName")
        test_name = entry.get("testName")
        name = ""
        if isinstance(ident, str) and ident.strip():
            name = ident.strip()
        elif isinstance(test_name, str) and test_name.strip():
            if isinstance(target, str) and target.strip():
                name = f"{target.strip()}/{test_name.strip()}"
            else:
                name = test_name.strip()

        msg = entry.get("failureText")
        if not isinstance(msg, str) or not msg.strip():
            msg = entry.get("message")
        name_clean = _sanitize_diagnostic_text(name) if name else ""
        msg_clean = _sanitize_diagnostic_text(msg) if isinstance(msg, str) and msg.strip() else ""

        if name_clean and msg_clean:
            item = f"{name_clean}: {msg_clean}"
        elif name_clean:
            item = name_clean
        elif msg_clean:
            item = msg_clean
        else:
            continue

        if item not in seen:
            seen.add(item)
            items.append(item)
            if len(items) >= MAX_DIAG_ITEMS:
                break
    return items


def format_xcodebuild_test_failure(
    test_res: subprocess.CompletedProcess,
    xcresult_path: Path,
    rt: GuestRuntime,
    tmpdir: Path,
) -> str:
    """Build a bounded, sanitized diagnostic summary for a failed `xcodebuild test` run."""
    test_failures = _extract_xcresult_test_failures(xcresult_path, rt, tmpdir)
    compiler_errors = _extract_compiler_errors(test_res.stdout, test_res.stderr)

    if test_failures and compiler_errors:
        detail = f"xcodebuild test failed: tests: {'; '.join(test_failures)}; errors: {'; '.join(compiler_errors)}"
    elif test_failures:
        detail = f"xcodebuild test failed: failed tests: {'; '.join(test_failures)}"
    elif compiler_errors:
        detail = f"xcodebuild test failed: {'; '.join(compiler_errors)}"
    elif test_res.returncode != 0:
        detail = f"xcodebuild test -scheme Conn failed (exit {test_res.returncode})"
    else:
        detail = "xcodebuild test -scheme Conn failed"

    return _truncate_utf8_bytes(detail, MAX_TEST_FAILURE_DETAIL_BYTES)


def verify_xcresult_tests(
    summary_raw: bytes,
    nodes_raw: bytes,
) -> Dict[str, Any]:
    """Strictly verify full Conn scheme simulator test results (ConnTests + ConnUITests)."""
    try:
        summary = json.loads(summary_raw.decode("utf-8"))
        nodes = json.loads(nodes_raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise GuestBuildError("test_result_invalid", "xcresulttool returned malformed test JSON")
    if not isinstance(summary, dict) or not isinstance(nodes, dict):
        raise GuestBuildError("test_result_invalid", "xcresulttool JSON roots must be objects")

    if summary.get("result") != "Passed":
        raise GuestBuildError("tests_failed", f"Conn simulator tests did not pass (result={summary.get('result')})")
    total = summary.get("totalTestCount")
    passed = summary.get("passedTests")
    failed = summary.get("failedTests")
    skipped = summary.get("skippedTests", 0)
    expected_failures = summary.get("expectedFailures", 0)
    failures_list = summary.get("testFailures", [])

    if (
        type(total) is not int
        or type(passed) is not int
        or type(failed) is not int
        or type(skipped) is not int
        or type(expected_failures) is not int
        or total <= 0
        or passed <= 0
        or failed != 0
        or expected_failures != 0
        or (isinstance(failures_list, list) and len(failures_list) > 0)
        or passed + skipped != total
    ):
        raise GuestBuildError("tests_failed", "Conn simulator test summary counts failed verification")

    # Walk testNodes tree to verify per-bundle pass/fail/skip invariants:
    # - ConnTests: must run with passed > 0, failed == 0, skipped == 0
    # - ConnUITests: must run with passed > 0, failed == 0 (fixture-gated XCTSkip allowed)
    bundle_counts: Dict[str, Dict[str, int]] = {}

    def count_cases(node: Any, counts: Dict[str, int]) -> None:
        if not isinstance(node, dict):
            return
        ntype = node.get("nodeType")
        if ntype == "Test Case":
            res = node.get("result")
            if res == "Passed":
                counts["passed"] += 1
            elif res == "Skipped":
                counts["skipped"] += 1
            else:
                counts["failed"] += 1
            return
        for child in node.get("children", []) or []:
            count_cases(child, counts)

    def walk_bundles(node: Any) -> None:
        if not isinstance(node, dict):
            return
        if node.get("nodeType") == "Unit test bundle" or node.get("nodeType") == "UI test bundle" or node.get("name") in ("ConnTests", "ConnUITests"):
            name = str(node.get("name", ""))
            if name in ("ConnTests", "ConnUITests"):
                c = bundle_counts.setdefault(name, {"passed": 0, "failed": 0, "skipped": 0})
                count_cases(node, c)
                return
        for child in node.get("children", []) or []:
            walk_bundles(child)

    for root_node in nodes.get("testNodes", []) or []:
        walk_bundles(root_node)

    unit = bundle_counts.get("ConnTests")
    if unit is None or unit["passed"] <= 0 or unit["failed"] != 0 or unit["skipped"] != 0:
        raise GuestBuildError("tests_failed", "ConnTests unit test bundle must pass with zero failures and zero skips")
    ui = bundle_counts.get("ConnUITests")
    if ui is None or ui["passed"] <= 0 or ui["failed"] != 0:
        raise GuestBuildError("tests_failed", "ConnUITests bundle must run with passed > 0 and zero failures")

    return {
        "result": "Passed",
        "total_tests": total,
        "passed_tests": passed,
        "failed_tests": failed,
        "skipped_tests": skipped,
        "bundles": bundle_counts,
    }


def verify_unsigned_app_bundle(app_dir: Path, expected_version: str, expected_build: str) -> None:
    """Confirm unsigned Release Conn.app is an iOS arm64 unsigned device app before packaging."""
    if app_dir.is_symlink() or not app_dir.is_dir():
        raise GuestBuildError("release_build_invalid", "archived Conn.app directory is missing")
    for forbidden in ("_CodeSignature", "embedded.mobileprovision", "PlugIns", "Frameworks", "Extensions"):
        if (app_dir / forbidden).exists() or (app_dir / forbidden).is_symlink():
            raise GuestBuildError("release_build_invalid", f"unsigned Conn.app contains forbidden entry: {forbidden}")

    info_path = app_dir / "Info.plist"
    if info_path.is_symlink() or not info_path.is_file():
        raise GuestBuildError("release_build_invalid", "unsigned Conn.app lacks Info.plist")
    try:
        info = plistlib.loads(info_path.read_bytes())
    except Exception:
        raise GuestBuildError("release_build_invalid", "unsigned Conn.app Info.plist is unreadable")
    if (
        info.get("CFBundleIdentifier") != BUNDLE_ID
        or info.get("CFBundleExecutable") != EXECUTABLE_NAME
        or info.get("CFBundlePackageType") != "APPL"
        or info.get("CFBundleShortVersionString") != expected_version
        or info.get("CFBundleVersion") != expected_build
        or info.get("CFBundleSupportedPlatforms") != ["iPhoneOS"]
    ):
        raise GuestBuildError("release_build_invalid", "unsigned Conn.app Info.plist does not match Release expectations")

    exe_path = app_dir / EXECUTABLE_NAME
    if exe_path.is_symlink() or not exe_path.is_file():
        raise GuestBuildError("release_build_invalid", "unsigned Conn.app lacks Conn executable")
    exe = exe_path.read_bytes()
    if len(exe) < 32:
        raise GuestBuildError("release_build_invalid", "Conn executable is truncated")
    magic, cputype, cpusubtype, filetype, ncmds, sizeofcmds = struct.unpack_from("<IIIIII", exe, 0)
    if (
        magic != MH_MAGIC_64
        or cputype != CPU_TYPE_ARM64
        or (cpusubtype & 0x00FFFFFF) != CPU_SUBTYPE_ARM64_ALL
        or filetype != MH_EXECUTE
        or 32 + sizeofcmds > len(exe)
    ):
        raise GuestBuildError("release_build_invalid", "Conn executable is not a thin arm64 MH_EXECUTE binary")

    pos = 32
    saw_ios = False
    for _ in range(ncmds):
        if pos + 8 > 32 + sizeofcmds:
            raise GuestBuildError("release_build_invalid", "malformed Mach-O load commands")
        cmd, cmdsize = struct.unpack_from("<II", exe, pos)
        if cmdsize < 8 or pos + cmdsize > 32 + sizeofcmds:
            raise GuestBuildError("release_build_invalid", "malformed Mach-O command size")
        if cmd == LC_BUILD_VERSION and cmdsize >= 24:
            platform = struct.unpack_from("<I", exe, pos + 8)[0]
            if platform != PLATFORM_IOS:
                raise GuestBuildError("release_build_invalid", "Conn executable does not target PLATFORM_IOS")
            saw_ios = True
        elif cmd == LC_VERSION_MIN_IPHONEOS:
            saw_ios = True
        pos += cmdsize
    if not saw_ios:
        raise GuestBuildError("release_build_invalid", "Conn executable lacks iOS device platform load command")


def execute_guest_build(
    *,
    orbit_archive_name: str,
    designkit_archive_name: str,
    build_number: str,
    output_zip_name: str,
    work_dir_name: str,
    expected_marketing_version: Optional[str] = None,
    output_report_name: Optional[str] = None,
    rt: Optional[GuestRuntime] = None,
) -> Tuple[int, Dict[str, Any]]:
    old_umask = os.umask(0o077)
    try:
        runtime = rt if rt is not None else GuestRuntime.live()
        return _execute_guest_build_inner(
            orbit_archive_name=orbit_archive_name,
            designkit_archive_name=designkit_archive_name,
            build_number=build_number,
            output_zip_name=output_zip_name,
            work_dir_name=work_dir_name,
            expected_marketing_version=expected_marketing_version,
            output_report_name=output_report_name,
            rt=runtime,
        )
    except GuestBuildError as err:
        return 1, {
            "schema": SCHEMA_GUEST_REPORT,
            "status": "failed",
            "error_code": err.code,
            "message": err.message,
        }
    finally:
        os.umask(old_umask)


def _execute_guest_build_inner(
    *,
    orbit_archive_name: str,
    designkit_archive_name: str,
    build_number: str,
    output_zip_name: str,
    work_dir_name: str,
    expected_marketing_version: Optional[str],
    output_report_name: Optional[str],
    rt: GuestRuntime,
) -> Tuple[int, Dict[str, Any]]:
    if not BUILD_INT_RE.match(build_number):
        raise GuestBuildError("invalid_arguments", "--build-number must be a positive base-10 integer")
    if expected_marketing_version is not None and not VERSION_RE.match(expected_marketing_version):
        raise GuestBuildError("invalid_arguments", "--expected-marketing-version is invalid")

    orbit_rel = _validate_home_rel_name(orbit_archive_name, "--orbit-archive")
    dk_rel = _validate_home_rel_name(designkit_archive_name, "--designkit-archive")
    out_zip_rel = _validate_home_rel_name(output_zip_name, "--output-zip")
    work_rel = _validate_home_rel_name(work_dir_name, "--work-dir")
    report_rel = _validate_home_rel_name(output_report_name, "--output-report") if output_report_name else None

    if not out_zip_rel.name.endswith(".zip"):
        raise GuestBuildError("invalid_arguments", "--output-zip must end with .zip")
    if len({orbit_rel.name, dk_rel.name, out_zip_rel.name, work_rel.name}) != 4:
        raise GuestBuildError("unsafe_path", "guest input/output/work paths must be distinct")

    work_dir = rt.home / work_rel
    if work_dir.is_symlink():
        raise GuestBuildError("unsafe_path", "work directory must not be a symlink")
    if work_dir.exists():
        shutil.rmtree(work_dir)
    work_dir.mkdir(mode=0o700)

    tmpdir = work_dir / "tmp"
    tmpdir.mkdir(mode=0o700)
    guest_host = verify_guest_vm_host(rt, tmpdir)
    xcodegen_bin = _find_xcodegen(rt)

    workspace = work_dir / "workspace"
    design_kit_dir = work_dir / "design-kit"
    cargo_target_dir = work_dir / "target"
    build_dir = work_dir / "build"
    for d in (workspace, design_kit_dir, cargo_target_dir, build_dir):
        d.mkdir(mode=0o700)

    # 1. Extract pinned Orbit and DesignKit archives safely
    safe_extract_tar_gz(rt.home / orbit_rel, workspace, label="orbit")
    safe_extract_tar_gz(rt.home / dk_rel, design_kit_dir, label="design-kit")

    conn_dir = workspace / "conn"
    ios_dir = conn_dir / "apps" / "ios"
    spec = parse_and_verify_project_yml(ios_dir, workspace, expected_marketing_version)

    # 2. Regenerate Xcode project from project.yml via XcodeGen and verify references
    xg_res = run_cmd(
        [str(xcodegen_bin), "generate", "--spec", str(ios_dir / "project.yml")],
        rt,
        cwd=ios_dir,
        tmpdir=tmpdir,
    )
    if xg_res.returncode != 0:
        raise GuestBuildError("xcodegen_failed", "xcodegen generate failed")
    verify_generated_pbxproj(ios_dir, spec.designkit_rel)

    # 3. Verify UniFFI bindings and build release ConnCore.xcframework
    bind_res = run_cmd(
        [str(rt.bash_bin), str(ios_dir / "scripts" / "ios-bindings.sh"), "--check"],
        rt,
        cwd=conn_dir,
        tmpdir=tmpdir,
        cargo_target_dir=cargo_target_dir,
        timeout=TOOL_TIMEOUT_RUST,
    )
    if bind_res.returncode != 0:
        raise GuestBuildError("bindings_check_failed", "ios-bindings.sh --check failed")

    core_res = run_cmd(
        [str(rt.bash_bin), str(ios_dir / "scripts" / "build-core.sh")],
        rt,
        cwd=conn_dir,
        tmpdir=tmpdir,
        cargo_target_dir=cargo_target_dir,
        timeout=TOOL_TIMEOUT_RUST,
    )
    if core_res.returncode != 0 or not (ios_dir / "build" / "ConnCore.xcframework").is_dir():
        raise GuestBuildError("build_core_failed", "build-core.sh failed to produce ConnCore.xcframework")

    # 4. Create disposable iOS simulator, run full Conn scheme tests offscreen, always delete simulator
    dev_type, runtime_id, simulator_runtime_rescanned = select_simulator_target(spec.deployment_target, rt, tmpdir)
    sim_name = f"ConnPolarBuild-{build_number}-{os.getpid()}"
    create_res = run_cmd([str(rt.xcrun_bin), "simctl", "create", sim_name, dev_type, runtime_id], rt, tmpdir=tmpdir)
    sim_udid = create_res.stdout.decode("utf-8", "replace").strip().splitlines()[0] if create_res.returncode == 0 and create_res.stdout.strip() else ""
    if not sim_udid:
        raise GuestBuildError("simulator_create_failed", "xcrun simctl create failed")

    xcresult_path = build_dir / "ConnTests.xcresult"
    simulator_deleted = False
    try:
        test_res = run_cmd(
            [
                str(rt.xcodebuild_bin),
                "test",
                "-project",
                str(ios_dir / "Conn.xcodeproj"),
                "-scheme",
                "Conn",
                "-configuration",
                "Debug",
                "-destination",
                f"platform=iOS Simulator,id={sim_udid}",
                "-derivedDataPath",
                str(work_dir / "DerivedData-Test"),
                "-resultBundlePath",
                str(xcresult_path),
                "-parallel-testing-enabled",
                "NO",
                "CODE_SIGNING_ALLOWED=NO",
                "CODE_SIGNING_REQUIRED=NO",
                f"MARKETING_VERSION={spec.marketing_version}",
                f"CURRENT_PROJECT_VERSION={build_number}",
            ],
            rt,
            cwd=ios_dir,
            tmpdir=tmpdir,
            timeout=TOOL_TIMEOUT_TEST,
        )
        if test_res.returncode != 0 or not xcresult_path.exists():
            detail = format_xcodebuild_test_failure(test_res, xcresult_path, rt, tmpdir)
            raise GuestBuildError("tests_failed", detail)

        sum_res = run_cmd(
            [str(rt.xcrun_bin), "xcresulttool", "get", "test-results", "summary", "--path", str(xcresult_path)],
            rt,
            tmpdir=tmpdir,
        )
        nodes_res = run_cmd(
            [str(rt.xcrun_bin), "xcresulttool", "get", "test-results", "tests", "--path", str(xcresult_path)],
            rt,
            tmpdir=tmpdir,
        )
        if sum_res.returncode != 0 or nodes_res.returncode != 0:
            raise GuestBuildError("test_result_invalid", "xcresulttool failed to read ConnTests.xcresult")
        test_report = verify_xcresult_tests(sum_res.stdout, nodes_res.stdout)
    finally:
        run_cmd([str(rt.xcrun_bin), "simctl", "shutdown", sim_udid], rt, tmpdir=tmpdir)
        del_res = run_cmd([str(rt.xcrun_bin), "simctl", "delete", sim_udid], rt, tmpdir=tmpdir)
        simulator_deleted = del_res.returncode == 0

    if not simulator_deleted:
        raise GuestBuildError("simulator_cleanup_failed", "failed to delete disposable simulator")

    # 5. Archive unsigned generic iOS Release Conn.app (CODE_SIGNING_ALLOWED=NO)
    archive_path = build_dir / "Conn.xcarchive"
    arch_res = run_cmd(
        [
            str(rt.xcodebuild_bin),
            "-project",
            str(ios_dir / "Conn.xcodeproj"),
            "-scheme",
            "Conn",
            "-configuration",
            "Release",
            "-sdk",
            "iphoneos",
            "-destination",
            "generic/platform=iOS",
            "-derivedDataPath",
            str(work_dir / "DerivedData-Release"),
            "-archivePath",
            str(archive_path),
            "CODE_SIGNING_ALLOWED=NO",
            "CODE_SIGNING_REQUIRED=NO",
            "CODE_SIGN_IDENTITY=",
            "CODE_SIGNING_ENTITLEMENTS=",
            "PROVISIONING_PROFILE_SPECIFIER=",
            f"MARKETING_VERSION={spec.marketing_version}",
            f"CURRENT_PROJECT_VERSION={build_number}",
            "archive",
        ],
        rt,
        cwd=ios_dir,
        tmpdir=tmpdir,
        timeout=TOOL_TIMEOUT_ARCHIVE,
    )
    if arch_res.returncode != 0:
        raise GuestBuildError("release_archive_failed", "xcodebuild Release archive failed")

    app_path = archive_path / "Products" / "Applications" / BUNDLE_NAME
    verify_unsigned_app_bundle(app_path, spec.marketing_version, build_number)

    # 6. Package clean unsigned ZIP atomically into HOME/<output-zip>
    out_zip_final = rt.home / out_zip_rel
    if out_zip_final.is_symlink():
        raise GuestBuildError("unsafe_path", "output zip target must not be a symlink")
    tmp_zip = build_dir / f".{out_zip_rel.name}.tmp"
    zip_res = run_cmd(
        [
            str(rt.ditto_bin),
            "-c",
            "-k",
            "--keepParent",
            "--norsrc",
            "--noextattr",
            "--noacl",
            str(app_path),
            str(tmp_zip),
        ],
        rt,
        tmpdir=tmpdir,
    )
    if zip_res.returncode != 0 or not tmp_zip.is_file():
        raise GuestBuildError("package_failed", "ditto failed to package unsigned Conn.app.zip")
    os.chmod(tmp_zip, 0o600)
    os.replace(tmp_zip, out_zip_final)

    report = {
        "schema": SCHEMA_GUEST_REPORT,
        "status": "ok",
        "guest_host": guest_host,
        "bundle_id": BUNDLE_ID,
        "marketing_version": spec.marketing_version,
        "build_number": build_number,
        "deployment_target": spec.deployment_target,
        "output_zip": out_zip_rel.name,
        "simulator_deleted": True,
        "simulator_runtime_rescanned": simulator_runtime_rescanned,
        "tests": test_report,
    }
    if report_rel is not None:
        report_final = rt.home / report_rel
        if report_final.is_symlink():
            raise GuestBuildError("unsafe_path", "output report target must not be a symlink")
        tmp_rep = build_dir / f".{report_rel.name}.tmp"
        tmp_rep.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        os.chmod(tmp_rep, 0o600)
        os.replace(tmp_rep, report_final)
    return 0, report


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="ios_guest_build.py",
        description="Disposable nick-vm guest unsigned Conn.app Release builder and offscreen simulator test runner.",
    )
    parser.add_argument("--orbit-archive", required=True, help="Tar.gz filename in guest HOME containing pinned Orbit source")
    parser.add_argument("--designkit-archive", required=True, help="Tar.gz filename in guest HOME containing pinned DesignKit/")
    parser.add_argument("--build-number", required=True, help="Strictly positive integer CFBundleVersion assigned by host")
    parser.add_argument("--output-zip", required=True, help="Output unsigned Conn.app zip filename in guest HOME")
    parser.add_argument("--work-dir", required=True, help="Isolated work directory name in guest HOME")
    parser.add_argument("--expected-marketing-version", default=None, help="Optional expected MARKETING_VERSION from source")
    parser.add_argument("--output-report", default=None, help="Optional JSON report filename in guest HOME")
    return parser


def main(argv: Optional[List[str]] = None) -> int:
    parser = build_parser()
    try:
        args = parser.parse_args(argv)
    except SystemExit as exc:
        code = exc.code if isinstance(exc.code, int) else 1
        return 0 if code == 0 else 1

    code, result = execute_guest_build(
        orbit_archive_name=args.orbit_archive,
        designkit_archive_name=args.designkit_archive,
        build_number=args.build_number,
        output_zip_name=args.output_zip,
        work_dir_name=args.work_dir,
        expected_marketing_version=args.expected_marketing_version,
        output_report_name=args.output_report,
    )
    print(json.dumps(result, indent=2, sort_keys=True))
    return code


if __name__ == "__main__":
    sys.exit(main())

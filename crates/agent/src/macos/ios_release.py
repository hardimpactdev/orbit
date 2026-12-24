#!/usr/bin/env python3
"""Generic macOS iOS signing and pinned-device in-place delivery tool for Orbit.

Runs only on a configured physical macOS delivery host with standard Apple tools
(`/usr/bin/codesign`, `/usr/bin/security`, `/usr/bin/ditto`, `/usr/bin/xcrun`,
`/usr/sbin/scutil`, `/usr/sbin/sysctl`, `/bin/hostname`). All identity, device,
app, and 0..N extension expectations are loaded strictly from a root-owned
`--spec-json` synthesized from local `ios-delivery.toml`.

Never executes submitted code, never uploads, never launches the app, never
uninstalls, never alters phone settings or prompts, and never prints certificate
labels, certificates, profiles, private IDs, UDIDs, CoreDevice IDs, or keys.

Exit codes:
    0  Installed new build, replayed already-installed build, skipped equal, or status ok
    1  Refused (validation, trust, host, config, signing, or install failure)
    3  Refused downgrade (candidate older than installed or recorded build)
    4  Refused because another delivery invocation holds the target/device lock
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
import fcntl
import fnmatch
import hashlib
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
import tempfile
import xml.etree.ElementTree as ET
import zlib
from typing import Any

# ---- Fixed protocol & trust constants ---------------------------------------

SCHEMA_SPEC = 1
SCHEMA_EVIDENCE = "orbit-ios-unsigned-release-evidence/1"
SCHEMA_RESULT = "orbit-ios-delivery-result/1"
SCHEMA_STATE = "orbit-ios-delivery-state/1"
SCHEMA_DEVICE_PIN = 1

ALLOWED_IDENTITY_PREFIX = "Apple Development:"
SAFARI_WEB_EXTENSION_POINT = "com.apple.Safari.web-extension"
AUTOFILL_ENTITLEMENT_KEY = "com.apple.developer.authentication-services.autofill-credential-provider"
ASSOCIATED_DOMAINS_ENTITLEMENT_KEY = "com.apple.developer.associated-domains"
APP_GROUPS_ENTITLEMENT_KEY = "com.apple.security.application-groups"
KEYCHAIN_GROUPS_ENTITLEMENT_KEY = "keychain-access-groups"
APP_ID_ENTITLEMENT_KEY = "application-identifier"
TEAM_ID_ENTITLEMENT_KEY = "com.apple.developer.team-identifier"
GET_TASK_ALLOW_KEY = "get-task-allow"

ALLOWED_ASSOCIATED_DOMAIN_SERVICES = frozenset({
    "applinks",
    "webcredentials",
    "activitycontinuation",
    "appclips",
})
MAX_ALLOWED_EMBEDDED_FRAMEWORKS = 32
MAX_REQUIRED_ASSOCIATED_DOMAINS = 32

# Apple provisioning profiles may include literal com.apple.token alongside TEAM.* grants;
# permitted in the profile only (never in the signed app's own entitlements).
PROFILE_ONLY_KEYCHAIN_GROUPS = frozenset({"com.apple.token"})

# Security bounds
MAX_SPEC_BYTES = 1024 * 1024
MAX_ARCHIVE_BYTES = 256 * 1024 * 1024
MAX_EXTRACTED_BYTES = 512 * 1024 * 1024
MAX_ARCHIVE_ENTRIES = 8192
MAX_COMPRESSION_RATIO = 100
COMPRESSION_RATIO_MIN_BYTES = 10 * 1024 * 1024
MAX_EVIDENCE_BYTES = 8 * 1024 * 1024
MAX_CONFIG_BYTES = 2 * 1024 * 1024
MAX_EVIDENCE_AGE_SECONDS = 4 * 24 * 3600
MAX_CLOCK_SKEW_SECONDS = 300
MIN_VALIDITY_MARGIN_SECONDS = 300
MAX_STORED_OPERATIONS = 64

TOOL_TIMEOUT_QUICK = 60
TOOL_TIMEOUT_SIGN = 120
TOOL_TIMEOUT_INSTALL = 300

SYSTEM_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"

EXIT_OK = 0
EXIT_ERROR = 1
EXIT_DOWNGRADE = 3
EXIT_LOCK_BUSY = 4

TEAM_ID_RE = re.compile(r"^[A-Z0-9]{10}$")
TARGET_ID_RE = re.compile(r"^[a-z0-9][a-z0-9._-]{0,63}$")
CONFIG_DIR_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
BUNDLE_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_-]*(?:\.[A-Za-z0-9][A-Za-z0-9_-]*)+$")
FRAMEWORK_BUNDLE_ID_RE = re.compile(
    r"\A[_-]*[A-Za-z0-9][A-Za-z0-9_-]*(?:\.[_-]*[A-Za-z0-9][A-Za-z0-9_-]*)+\Z"
)
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
HEX40_RE = re.compile(r"^[0-9a-f]{40}$")
RELEASE_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")
BUILD_HOST_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")
VERSION_RE = re.compile(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:\.(0|[1-9][0-9]*))?$")
BUILD_NUM_RE = re.compile(r"^[1-9][0-9]*$")
UDID_RE = re.compile(r"^(?:[0-9A-Fa-f]{8}-[0-9A-Fa-f]{16}|[0-9A-Fa-f]{40})$")
UUID_RE = re.compile(r"^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}$")
IDENTITY_LINE_RE = re.compile(r'^\s*\d+\)\s+([0-9A-Fa-f]{40})\s+"([^"]+)"\s*$')

FORBIDDEN_TOP_DIRS_ALWAYS = frozenset({
    "extensions",
    "watch",
    "appclips",
    "xpcservices",
    "frameworks",
    "libraries",
    "helpers",
    "contents",
    "sc_info",
    "_codesignature",
})
FORBIDDEN_CODE_BUNDLE_SUFFIXES = (
    ".app",
    ".appex",
    ".framework",
    ".xcframework",
    ".dylib",
    ".so",
    ".kext",
    ".dext",
    ".xpc",
    ".pluginkit",
    ".qlgenerator",
    ".prefpane",
)
FORBIDDEN_FILE_SUFFIXES = (
    ".mobileprovision",
    ".provisionprofile",
    ".xcent",
    ".entitlements",
    ".sh",
    ".bash",
    ".zsh",
    ".py",
    ".rb",
    ".pl",
    ".js",
    ".mjs",
    ".cjs",
    ".scpt",
    ".command",
    ".o",
    ".a",
    ".tbd",
)
FORBIDDEN_MAGIC_PREFIXES = (
    b"\xcf\xfa\xed\xfe",  # Mach-O 64 LE
    b"\xfe\xed\xfa\xcf",  # Mach-O 64 BE
    b"\xce\xfa\xed\xfe",  # Mach-O 32 LE
    b"\xfe\xed\xfa\xce",  # Mach-O 32 BE
    b"\xca\xfe\xba\xbe",  # Fat Mach-O / Java class
    b"\xbe\xba\xfe\xca",  # Fat Mach-O swapped
    b"\xca\xfe\xba\xbf",  # Fat Mach-O 64
    b"\xbf\xba\xfe\xca",  # Fat Mach-O 64 swapped
    b"\x7fELF",           # ELF
    b"!<arch>\n",         # Static archive
    b"#!",                # Script shebang
)

# Mach-O constants (arm64 iOS thin executable / dylib)
MH_MAGIC_64 = 0xFEEDFACF
CPU_TYPE_ARM64 = 0x0100000C
CPU_SUBTYPE_ARM64_ALL = 0
MH_EXECUTE = 2
MH_DYLIB = 6
LC_SEGMENT_64 = 0x19
LC_CODE_SIGNATURE = 0x1D
LC_VERSION_MIN_IPHONEOS = 0x25
LC_BUILD_VERSION = 0x32
PLATFORM_MACOS = 1
PLATFORM_IOS = 2
PLATFORM_IOSSIMULATOR = 7
ARM64_PAGE_SIZE = 0x4000
CSMAGIC_EMBEDDED_SIGNATURE = 0xFADE0CC0

REDACT_PATTERNS = (
    re.compile(r"-----BEGIN [A-Z0-9 ]+-----[\s\S]*?-----END [A-Z0-9 ]+-----"),
    re.compile(r"Apple Development:[^\"\n\r]+"),
    re.compile(r"Developer ID [^\"\n\r]+"),
    re.compile(r"\b[0-9A-Fa-f]{8}-[0-9A-Fa-f]{16}\b"),
    re.compile(r"\b[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}\b"),
)


class ReleaseError(Exception):
    """Fail-closed delivery refusal with a stable error code and redacted message."""

    def __init__(self, code: str, message: str, *, exit_code: int = EXIT_ERROR) -> None:
        super().__init__(message)
        self.code = code
        self.message = message
        self.exit_code = exit_code


class Redactor:
    """Scrubs secrets, private IDs, UDIDs, profile names, and cert labels from output."""

    def __init__(self) -> None:
        self._tokens: set[str] = set()

    def register(self, value: str | None) -> None:
        if not value or not isinstance(value, str):
            return
        stripped = value.strip()
        if len(stripped) >= 6:
            self._tokens.add(stripped)
            self._tokens.add(stripped.lower())
            self._tokens.add(stripped.upper())

    def scrub(self, text: str) -> str:
        out = text
        for token in sorted(self._tokens, key=len, reverse=True):
            if token in out:
                out = out.replace(token, "[REDACTED]")
        for pattern in REDACT_PATTERNS:
            out = pattern.sub("[REDACTED]", out)
        return out

    def scrub_obj(self, obj: Any) -> Any:
        if isinstance(obj, str):
            return self.scrub(obj)
        if isinstance(obj, list):
            return [self.scrub_obj(item) for item in obj]
        if isinstance(obj, dict):
            return {str(k): self.scrub_obj(v) for k, v in obj.items()}
        return obj


# ---- Policy spec dataclasses (loaded strictly from --spec-json) -------------

@dataclass(frozen=True)
class ExtensionSpec:
    bundle_name: str
    bundle_id: str
    executable_name: str
    extension_point: str
    profile_path: str
    xcent_path: str
    required_app_groups: tuple[str, ...]
    required_keychain_access_groups: tuple[str, ...]
    requires_autofill_credential_provider: bool
    allowed_resource_bundles: tuple[str, ...]
    allowed_safari_js: tuple[str, ...]

    @property
    def bundle_rel_path(self) -> str:
        return f"PlugIns/{self.bundle_name}"

    @property
    def executable_rel_path(self) -> str:
        return f"PlugIns/{self.bundle_name}/{self.executable_name}"

    @property
    def info_plist_rel_path(self) -> str:
        return f"PlugIns/{self.bundle_name}/Info.plist"

    @property
    def embedded_profile_rel_path(self) -> str:
        return f"PlugIns/{self.bundle_name}/embedded.mobileprovision"

    @property
    def code_resources_rel_path(self) -> str:
        return f"PlugIns/{self.bundle_name}/_CodeSignature/CodeResources"


@dataclass(frozen=True)
class AppSpec:
    target_id: str
    allowed_repositories: tuple[str, ...]
    bundle_name: str
    bundle_id: str
    executable_name: str
    commit_plist_key: str
    baseline_build_number: int
    profile_path: str
    xcent_path: str
    required_app_groups: tuple[str, ...]
    required_keychain_access_groups: tuple[str, ...]
    requires_autofill_credential_provider: bool
    required_associated_domains: tuple[str, ...]
    allowed_embedded_frameworks: tuple[str, ...]
    extra_required_plist_values: dict[str, str]
    extensions: tuple[ExtensionSpec, ...]

    @property
    def executable_path(self) -> str:
        return f"{self.bundle_name}/{self.executable_name}"

    @property
    def info_plist_path(self) -> str:
        return f"{self.bundle_name}/Info.plist"

    @property
    def embedded_profile_path(self) -> str:
        return f"{self.bundle_name}/embedded.mobileprovision"

    @property
    def code_resources_path(self) -> str:
        return f"{self.bundle_name}/_CodeSignature/CodeResources"


@dataclass(frozen=True)
class DeviceSpec:
    alias: str
    name: str
    udid: str | None
    coredevice_id: str | None


@dataclass(frozen=True)
class DeliverySpec:
    team_id: str
    certificate_class: str
    config_dir_name: str
    device: DeviceSpec
    app: AppSpec


def _is_safe_rel_path(path: str) -> bool:
    if not isinstance(path, str) or not path or len(path) > 512:
        return False
    if path.startswith("/") or path.endswith("/") or "\\" in path:
        return False
    if any(ord(c) <= 0x1F or ord(c) == 0x7F for c in path):
        return False
    return all(seg not in ("", ".", "..") for seg in path.split("/"))


def _is_safe_single_name(name: str, suffix: str) -> bool:
    return (
        isinstance(name, str)
        and len(name) > len(suffix)
        and len(name) <= 128
        and name.endswith(suffix)
        and "/" not in name
        and "\\" not in name
        and ".." not in name
        and not name.startswith(".")
        and name == name.strip()
        and not any(ord(c) <= 0x1F or ord(c) == 0x7F for c in name)
    )


def _is_valid_embedded_framework_name(name: Any) -> bool:
    if not isinstance(name, str) or not name.endswith(".framework") or len(name) > 128:
        return False
    stem = name[: -len(".framework")]
    if not stem or stem.startswith(".") or stem.endswith(".") or ".." in stem:
        return False
    return all(c.isascii() and (c.isalnum() or c in "_-.") for c in stem)


def _is_valid_associated_domain(entry: Any) -> bool:
    if not isinstance(entry, str) or ":" not in entry:
        return False
    service, domain = entry.split(":", 1)
    if service not in ALLOWED_ASSOCIATED_DOMAIN_SERVICES:
        return False
    if not domain or len(domain) > 253:
        return False
    host = domain[2:] if domain.startswith("*.") else domain
    if not host or "." not in host:
        return False
    for label in host.split("."):
        if not (1 <= len(label) <= 63):
            return False
        if label.startswith("-") or label.endswith("-"):
            return False
        if not all(("a" <= c <= "z") or ("0" <= c <= "9") or c == "-" for c in label):
            return False
    return True


def _validate_associated_domains(domains: Any, label: str) -> tuple[str, ...]:
    if not isinstance(domains, list):
        raise ReleaseError("spec_invalid", f"{label} must be a list")
    if len(domains) > MAX_REQUIRED_ASSOCIATED_DOMAINS:
        raise ReleaseError("spec_invalid", f"{label} exceeds maximum of {MAX_REQUIRED_ASSOCIATED_DOMAINS} entries")
    out: list[str] = []
    seen: set[str] = set()
    for dom in domains:
        if not _is_valid_associated_domain(dom):
            raise ReleaseError("spec_invalid", f"{label} contains invalid associated domain")
        if dom in seen:
            raise ReleaseError("spec_invalid", f"{label} contains duplicate associated domain")
        seen.add(dom)
        out.append(dom)
    return tuple(out)


def _validate_embedded_frameworks(frameworks: Any, label: str) -> tuple[str, ...]:
    if not isinstance(frameworks, list):
        raise ReleaseError("spec_invalid", f"{label} must be a list")
    if len(frameworks) > MAX_ALLOWED_EMBEDDED_FRAMEWORKS:
        raise ReleaseError("spec_invalid", f"{label} exceeds maximum of {MAX_ALLOWED_EMBEDDED_FRAMEWORKS} entries")
    out: list[str] = []
    seen_lower: set[str] = set()
    for fw in frameworks:
        if not _is_valid_embedded_framework_name(fw):
            raise ReleaseError("spec_invalid", f"{label} contains invalid embedded framework name")
        low = fw.lower()
        if low in seen_lower:
            raise ReleaseError("spec_invalid", f"{label} contains duplicate embedded framework name")
        seen_lower.add(low)
        out.append(fw)
    return tuple(out)


def _validate_app_groups(groups: Any, label: str) -> tuple[str, ...]:
    if not isinstance(groups, list):
        raise ReleaseError("spec_invalid", f"{label} must be a list")
    out: list[str] = []
    for g in groups:
        if (
            not isinstance(g, str)
            or not g.startswith("group.")
            or len(g) <= 6
            or len(g) > 255
            or "*" in g
            or ".." in g
        ):
            raise ReleaseError("spec_invalid", f"{label} contains invalid app group")
        out.append(g)
    return tuple(out)


def _validate_keychain_groups(groups: Any, team_id: str, label: str) -> tuple[str, ...]:
    if not isinstance(groups, list):
        raise ReleaseError("spec_invalid", f"{label} must be a list")
    out: list[str] = []
    team_prefix = f"{team_id}."
    for g in groups:
        if not isinstance(g, str) or not g or len(g) > 255 or "*" in g or ".." in g:
            raise ReleaseError("spec_invalid", f"{label} contains invalid keychain access group")
        if g.startswith("$(AppIdentifierPrefix)"):
            resolved = team_prefix + g[len("$(AppIdentifierPrefix)") :]
        elif g.startswith(team_prefix):
            resolved = g
        else:
            raise ReleaseError("spec_invalid", f"{label} keychain group must start with team prefix")
        if len(resolved) <= len(team_prefix):
            raise ReleaseError("spec_invalid", f"{label} keychain group suffix is empty")
        out.append(resolved)
    return tuple(out)


def parse_delivery_spec(data: Any, redactor: Redactor) -> DeliverySpec:
    if not isinstance(data, dict) or data.get("schema") != SCHEMA_SPEC:
        raise ReleaseError("spec_invalid", "app-spec.json has unsupported schema")

    ident = data.get("identity")
    if not isinstance(ident, dict):
        raise ReleaseError("spec_invalid", "app-spec.json missing identity object")
    team_id = ident.get("team_id")
    if not isinstance(team_id, str) or not TEAM_ID_RE.match(team_id):
        raise ReleaseError("spec_invalid", "app-spec.json identity.team_id is invalid")
    cert_class = ident.get("certificate_class")
    if cert_class != "Apple Development":
        raise ReleaseError("spec_invalid", "app-spec.json certificate_class must be Apple Development")
    config_dir_name = ident.get("config_dir")
    if (
        not isinstance(config_dir_name, str)
        or not CONFIG_DIR_NAME_RE.match(config_dir_name)
        or config_dir_name in (".", "..")
    ):
        raise ReleaseError("spec_invalid", "app-spec.json identity.config_dir is invalid")

    dev_raw = data.get("device")
    if not isinstance(dev_raw, dict):
        raise ReleaseError("spec_invalid", "app-spec.json missing device object")
    dev_alias = dev_raw.get("alias")
    if not isinstance(dev_alias, str) or not TARGET_ID_RE.match(dev_alias) or ".." in dev_alias:
        raise ReleaseError("spec_invalid", "app-spec.json device.alias is invalid")
    dev_name = dev_raw.get("name")
    if (
        not isinstance(dev_name, str)
        or not dev_name
        or len(dev_name) > 64
        or dev_name != dev_name.strip()
        or dev_name.startswith("-")
        or any(ord(c) < 0x20 or ord(c) == 0x7F for c in dev_name)
    ):
        raise ReleaseError("spec_invalid", "app-spec.json device.name is invalid")
    dev_udid = dev_raw.get("udid")
    if dev_udid is not None:
        if not isinstance(dev_udid, str) or not UDID_RE.match(dev_udid):
            raise ReleaseError("spec_invalid", "app-spec.json device.udid is invalid")
        redactor.register(dev_udid)
    dev_core = dev_raw.get("coredevice_id")
    if dev_core is not None:
        if not isinstance(dev_core, str) or not UUID_RE.match(dev_core):
            raise ReleaseError("spec_invalid", "app-spec.json device.coredevice_id is invalid")
        redactor.register(dev_core)
    device = DeviceSpec(alias=dev_alias, name=dev_name, udid=dev_udid, coredevice_id=dev_core)

    app_raw = data.get("app")
    if not isinstance(app_raw, dict):
        raise ReleaseError("spec_invalid", "app-spec.json missing app object")
    target_id = app_raw.get("id")
    if not isinstance(target_id, str) or not TARGET_ID_RE.match(target_id) or ".." in target_id:
        raise ReleaseError("spec_invalid", "app-spec.json app.id is invalid")
    repos_raw = app_raw.get("allowed_repositories")
    if (
        not isinstance(repos_raw, list)
        or not repos_raw
        or not all(isinstance(r, str) and REPO_RE.match(r) for r in repos_raw)
    ):
        raise ReleaseError("spec_invalid", "app-spec.json app.allowed_repositories is invalid")
    bundle_name = app_raw.get("bundle_name")
    if not _is_safe_single_name(bundle_name, ".app"):
        raise ReleaseError("spec_invalid", "app-spec.json app.bundle_name is invalid")
    bundle_id = app_raw.get("bundle_id")
    if not isinstance(bundle_id, str) or not BUNDLE_ID_RE.match(bundle_id):
        raise ReleaseError("spec_invalid", "app-spec.json app.bundle_id is invalid")
    executable_name = app_raw.get("executable_name")
    if (
        not isinstance(executable_name, str)
        or not executable_name
        or len(executable_name) > 128
        or "/" in executable_name
        or "\\" in executable_name
        or ".." in executable_name
    ):
        raise ReleaseError("spec_invalid", "app-spec.json app.executable_name is invalid")
    commit_plist_key = app_raw.get("commit_plist_key", "OrbitAppCommit")
    if not isinstance(commit_plist_key, str) or not commit_plist_key or len(commit_plist_key) > 128:
        raise ReleaseError("spec_invalid", "app-spec.json app.commit_plist_key is invalid")
    baseline_build = app_raw.get("baseline_build_number")
    if type(baseline_build) is not int or baseline_build < 1:
        raise ReleaseError("spec_invalid", "app-spec.json app.baseline_build_number must be >= 1")
    profile_path = app_raw.get("profile_path")
    if not _is_safe_rel_path(profile_path) or not profile_path.endswith(".mobileprovision"):
        raise ReleaseError("spec_invalid", "app-spec.json app.profile_path is invalid")
    xcent_path = app_raw.get("xcent_path")
    if not _is_safe_rel_path(xcent_path) or not (
        xcent_path.endswith(".xcent") or xcent_path.endswith(".entitlements")
    ):
        raise ReleaseError("spec_invalid", "app-spec.json app.xcent_path is invalid")
    req_groups = _validate_app_groups(app_raw.get("required_app_groups", []), "app.required_app_groups")
    req_kags = _validate_keychain_groups(
        app_raw.get("required_keychain_access_groups", []),
        team_id,
        "app.required_keychain_access_groups",
    )
    req_autofill = app_raw.get("requires_autofill_credential_provider", False)
    if type(req_autofill) is not bool:
        raise ReleaseError("spec_invalid", "app.requires_autofill_credential_provider must be boolean")
    req_domains = _validate_associated_domains(
        app_raw.get("required_associated_domains", []),
        "app.required_associated_domains",
    )
    allowed_frameworks = _validate_embedded_frameworks(
        app_raw.get("allowed_embedded_frameworks", []),
        "app.allowed_embedded_frameworks",
    )
    extra_plist_raw = app_raw.get("extra_required_plist_values", {})
    if not isinstance(extra_plist_raw, dict) or not all(
        isinstance(k, str) and isinstance(v, str) and k and v for k, v in extra_plist_raw.items()
    ):
        raise ReleaseError("spec_invalid", "app.extra_required_plist_values is invalid")

    exts_raw = app_raw.get("extensions", [])
    if not isinstance(exts_raw, list):
        raise ReleaseError("spec_invalid", "app.extensions must be a list")
    extensions: list[ExtensionSpec] = []
    seen_ext_names: set[str] = set()
    seen_ext_ids: set[str] = set()
    ext_prefix = f"{bundle_id}."
    for ext in exts_raw:
        if not isinstance(ext, dict):
            raise ReleaseError("spec_invalid", "extension entry must be an object")
        eb_name = ext.get("bundle_name")
        if not _is_safe_single_name(eb_name, ".appex"):
            raise ReleaseError("spec_invalid", "extension bundle_name is invalid")
        if eb_name.lower() in seen_ext_names:
            raise ReleaseError("spec_invalid", f"duplicate extension bundle_name: {eb_name}")
        seen_ext_names.add(eb_name.lower())
        eb_id = ext.get("bundle_id")
        if not isinstance(eb_id, str) or not BUNDLE_ID_RE.match(eb_id) or not eb_id.startswith(ext_prefix):
            raise ReleaseError("spec_invalid", "extension bundle_id must be prefixed by outer app bundle_id")
        if eb_id in seen_ext_ids:
            raise ReleaseError("spec_invalid", f"duplicate extension bundle_id: {eb_id}")
        seen_ext_ids.add(eb_id)
        e_exec = ext.get("executable_name")
        if (
            not isinstance(e_exec, str)
            or not e_exec
            or len(e_exec) > 128
            or "/" in e_exec
            or "\\" in e_exec
            or ".." in e_exec
        ):
            raise ReleaseError("spec_invalid", "extension executable_name is invalid")
        e_point = ext.get("extension_point")
        if not isinstance(e_point, str) or not BUNDLE_ID_RE.match(e_point):
            raise ReleaseError("spec_invalid", "extension extension_point is invalid")
        e_prof = ext.get("profile_path")
        if not _is_safe_rel_path(e_prof) or not e_prof.endswith(".mobileprovision"):
            raise ReleaseError("spec_invalid", "extension profile_path is invalid")
        e_xcent = ext.get("xcent_path")
        if not _is_safe_rel_path(e_xcent) or not (
            e_xcent.endswith(".xcent") or e_xcent.endswith(".entitlements")
        ):
            raise ReleaseError("spec_invalid", "extension xcent_path is invalid")
        e_groups = _validate_app_groups(ext.get("required_app_groups", []), f"extension {eb_name} app groups")
        e_kags = _validate_keychain_groups(
            ext.get("required_keychain_access_groups", []),
            team_id,
            f"extension {eb_name} keychain groups",
        )
        e_autofill = ext.get("requires_autofill_credential_provider", False)
        if type(e_autofill) is not bool:
            raise ReleaseError("spec_invalid", f"extension {eb_name} requires_autofill_credential_provider must be boolean")
        rb_raw = ext.get("allowed_resource_bundles", [])
        if not isinstance(rb_raw, list) or not all(_is_safe_single_name(r, ".bundle") for r in rb_raw):
            raise ReleaseError("spec_invalid", f"extension {eb_name} allowed_resource_bundles is invalid")
        js_raw = ext.get("allowed_safari_js", [])
        if not isinstance(js_raw, list) or not all(_is_safe_single_name(j, ".js") for j in js_raw):
            raise ReleaseError("spec_invalid", f"extension {eb_name} allowed_safari_js is invalid")
        if js_raw and e_point != SAFARI_WEB_EXTENSION_POINT:
            raise ReleaseError(
                "spec_invalid",
                f"extension {eb_name} allowed_safari_js is only allowed for {SAFARI_WEB_EXTENSION_POINT}",
            )
        extensions.append(
            ExtensionSpec(
                bundle_name=eb_name,
                bundle_id=eb_id,
                executable_name=e_exec,
                extension_point=e_point,
                profile_path=e_prof,
                xcent_path=e_xcent,
                required_app_groups=e_groups,
                required_keychain_access_groups=e_kags,
                requires_autofill_credential_provider=e_autofill,
                allowed_resource_bundles=tuple(rb_raw),
                allowed_safari_js=tuple(js_raw),
            )
        )

    app = AppSpec(
        target_id=target_id,
        allowed_repositories=tuple(repos_raw),
        bundle_name=bundle_name,
        bundle_id=bundle_id,
        executable_name=executable_name,
        commit_plist_key=commit_plist_key,
        baseline_build_number=baseline_build,
        profile_path=profile_path,
        xcent_path=xcent_path,
        required_app_groups=req_groups,
        required_keychain_access_groups=req_kags,
        requires_autofill_credential_provider=req_autofill,
        required_associated_domains=req_domains,
        allowed_embedded_frameworks=allowed_frameworks,
        extra_required_plist_values=dict(extra_plist_raw),
        extensions=tuple(extensions),
    )
    return DeliverySpec(
        team_id=team_id,
        certificate_class=cert_class,
        config_dir_name=config_dir_name,
        device=device,
        app=app,
    )


def apple_development_requirement(team_id: str, bundle_id: str) -> str:
    """Apple Code Signing Requirement Language: Apple Root CA -> WWDR CA (6.2.1) ->
    Apple Development leaf (6.1.2) -> team -> bundle id."""
    return (
        f'anchor apple generic and identifier "{bundle_id}" '
        "and certificate 1[field.1.2.840.113635.100.6.2.1] exists "
        "and certificate leaf[field.1.2.840.113635.100.6.1.2] exists "
        f'and certificate leaf[subject.OU] = "{team_id}"'
    )


@dataclass(frozen=True)
class RuntimeConfig:
    """Host paths and fixed Apple tool binaries."""

    platform: str
    uid: int
    home: Path
    config_dir: Path
    state_dir: Path
    login_keychain: Path
    temp_parent: Path
    codesign_bin: Path
    security_bin: Path
    ditto_bin: Path
    xcrun_bin: Path
    scutil_bin: Path
    sysctl_bin: Path
    hostname_bin: Path
    spec: DeliverySpec
    now_utc: datetime | None = None
    quick_timeout_seconds: int = TOOL_TIMEOUT_QUICK
    allowed_root_symlinks: frozenset[tuple[str, str]] = frozenset({
        ("/var", "private/var"),
        ("/tmp", "private/tmp"),
        ("/etc", "private/etc"),
    })
    extra_subprocess_env: dict[str, str] = field(default_factory=dict)

    @classmethod
    def production(cls, spec: DeliverySpec) -> RuntimeConfig:
        home_raw = os.environ.get("HOME", "")
        if not home_raw or not home_raw.startswith("/"):
            raise ReleaseError("invalid_environment", "HOME must be an absolute path")
        home = Path(home_raw)
        return cls(
            platform=sys.platform,
            uid=os.getuid(),
            home=home,
            config_dir=home / ".config" / spec.config_dir_name,
            state_dir=home / ".local" / "state" / spec.config_dir_name / spec.app.target_id / spec.device.alias,
            login_keychain=home / "Library" / "Keychains" / "login.keychain-db",
            temp_parent=Path("/private/tmp") if sys.platform == "darwin" else Path(tempfile.gettempdir()),
            codesign_bin=Path("/usr/bin/codesign"),
            security_bin=Path("/usr/bin/security"),
            ditto_bin=Path("/usr/bin/ditto"),
            xcrun_bin=Path("/usr/bin/xcrun"),
            scutil_bin=Path("/usr/sbin/scutil"),
            sysctl_bin=Path("/usr/sbin/sysctl"),
            hostname_bin=Path("/bin/hostname"),
            spec=spec,
        )

    def now(self) -> datetime:
        return self.now_utc if self.now_utc is not None else datetime.now(timezone.utc)

    def sealed_env(self, tmpdir: Path) -> dict[str, str]:
        env: dict[str, str] = {
            "PATH": SYSTEM_PATH,
            "HOME": str(self.home),
            "USER": os.environ.get("USER", ""),
            "LOGNAME": os.environ.get("LOGNAME", os.environ.get("USER", "")),
            "TMPDIR": str(tmpdir),
            "LANG": "C",
            "LC_ALL": "C",
        }
        if self.extra_subprocess_env:
            env.update(self.extra_subprocess_env)
        return env


# ---- Safe filesystem & symlink-redirection guards ---------------------------

def _is_allowed_root_symlink(prefix: Path, target: str, allowed_root_symlinks: frozenset[tuple[str, str]]) -> bool:
    return (str(prefix), target) in allowed_root_symlinks


def verify_no_symlink_components(
    path: Path,
    uid: int,
    *,
    allowed_root_symlinks: frozenset[tuple[str, str]],
    allow_missing_leaf: bool = False,
) -> None:
    """Reject relative paths or any symlink component along `path`."""
    if not path.is_absolute():
        raise ReleaseError("unsafe_path", "path must be absolute")
    parts = path.parts
    cur = Path(parts[0])
    for idx, part in enumerate(parts[1:], start=1):
        if part in ("", ".", ".."):
            raise ReleaseError("unsafe_path", "path contains unsafe traversal component")
        cur = cur / part
        is_leaf = idx == len(parts) - 1
        try:
            st = os.lstat(cur)
        except FileNotFoundError:
            if allow_missing_leaf and is_leaf:
                return
            raise ReleaseError("missing_path", f"required path does not exist: {path.name}")
        if stat.S_ISLNK(st.st_mode):
            target = os.readlink(cur)
            if not _is_allowed_root_symlink(cur, target, allowed_root_symlinks):
                raise ReleaseError("symlink_rejected", f"refusing symlinked path component at {cur.name}")
            continue
        if not is_leaf:
            if not stat.S_ISDIR(st.st_mode):
                raise ReleaseError("unsafe_path", f"expected directory component at {cur.name}")
            is_sticky_tmp = (st.st_mode & stat.S_ISVTX) != 0 and st.st_uid == 0
            if not is_sticky_tmp and (st.st_mode & 0o022) != 0:
                raise ReleaseError("unsafe_permissions", f"ancestor directory is writable by group or others: {cur.name}")
            if st.st_uid not in (0, uid):
                raise ReleaseError("unsafe_ownership", f"ancestor directory has unexpected owner: {cur.name}")


def verify_private_dir(path: Path, ctx: RuntimeConfig, *, create: bool = False) -> None:
    """Ensure `path` is a real directory owned by `ctx.uid` with mode 0700."""
    if create:
        if not path.is_absolute():
            raise ReleaseError("unsafe_path", "directory path must be absolute")
        parts = path.parts
        cur = Path(parts[0])
        for part in parts[1:]:
            if part in ("", ".", ".."):
                raise ReleaseError("unsafe_path", "directory path contains unsafe traversal component")
            cur = cur / part
            try:
                st = os.lstat(cur)
            except FileNotFoundError:
                os.mkdir(cur, 0o700)
                os.chmod(cur, 0o700)
                continue
            if stat.S_ISLNK(st.st_mode):
                target = os.readlink(cur)
                if not _is_allowed_root_symlink(cur, target, ctx.allowed_root_symlinks):
                    raise ReleaseError("symlink_rejected", f"refusing symlinked path component at {cur.name}")
                continue
            if not stat.S_ISDIR(st.st_mode):
                raise ReleaseError("unsafe_path", f"expected directory component at {cur.name}")
            is_sticky_tmp = (st.st_mode & stat.S_ISVTX) != 0 and st.st_uid == 0
            if not is_sticky_tmp and (st.st_mode & 0o022) != 0:
                raise ReleaseError("unsafe_permissions", f"ancestor directory is writable by group or others: {cur.name}")
            if st.st_uid not in (0, ctx.uid):
                raise ReleaseError("unsafe_ownership", f"ancestor directory has unexpected owner: {cur.name}")
    else:
        verify_no_symlink_components(
            path,
            ctx.uid,
            allowed_root_symlinks=ctx.allowed_root_symlinks,
            allow_missing_leaf=False,
        )
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        raise ReleaseError("missing_directory", f"required private directory missing: {path.name}")
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
        raise ReleaseError("symlink_rejected", f"expected real directory, not symlink: {path.name}")
    if st.st_uid != ctx.uid:
        raise ReleaseError("unsafe_ownership", f"private directory is not owned by current user: {path.name}")
    if (st.st_mode & 0o077) != 0:
        raise ReleaseError("unsafe_permissions", f"private directory must not allow group or other access: {path.name}")


def read_safe_file(
    path: Path,
    uid: int,
    *,
    allowed_root_symlinks: frozenset[tuple[str, str]],
    max_bytes: int,
    strict_private_mode: bool,
    allow_root_owned: bool = False,
    label: str,
) -> bytes:
    """Open `path` with O_NOFOLLOW, verify ownership/permissions, and return exact bytes."""
    verify_no_symlink_components(path, uid, allowed_root_symlinks=allowed_root_symlinks)
    flags = os.O_RDONLY | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0)
    try:
        fd = os.open(path, flags)
    except OSError as exc:
        raise ReleaseError("file_open_failed", f"cannot safely open {label}: {exc.strerror or 'error'}")
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise ReleaseError("unsafe_file", f"{label} must be a regular file")
        if st.st_nlink != 1:
            raise ReleaseError("unsafe_file", f"{label} must not be hardlinked")
        allowed_uids = (0, uid) if allow_root_owned else (uid,)
        if st.st_uid not in allowed_uids:
            raise ReleaseError("unsafe_ownership", f"{label} has unexpected owner")
        if (st.st_mode & 0o022) != 0:
            raise ReleaseError("unsafe_permissions", f"{label} must not be writable by group or others")
        if strict_private_mode:
            if (st.st_mode & 0o077) != 0:
                raise ReleaseError("unsafe_permissions", f"{label} must have private permissions (0600/0400)")
        elif (st.st_mode & 0o077) != 0:
            parent_st = os.lstat(path.parent)
            if parent_st.st_uid not in allowed_uids or (parent_st.st_mode & 0o077) != 0:
                raise ReleaseError(
                    "unsafe_permissions",
                    f"{label} is not privately staged (file or parent directory must deny group/other access)",
                )
        if st.st_size > max_bytes:
            raise ReleaseError("file_too_large", f"{label} exceeds size limit")
        chunks: list[bytes] = []
        total = 0
        while True:
            chunk = os.read(fd, 65536)
            if not chunk:
                break
            total += len(chunk)
            if total > max_bytes:
                raise ReleaseError("file_too_large", f"{label} grew past size limit while reading")
            chunks.append(chunk)
        return b"".join(chunks)
    finally:
        os.close(fd)


def load_spec_file(
    spec_path: Path,
    redactor: Redactor,
    *,
    uid: int | None = None,
    allowed_root_symlinks: frozenset[tuple[str, str]] = frozenset({
        ("/var", "private/var"),
        ("/tmp", "private/tmp"),
        ("/etc", "private/etc"),
    }),
) -> DeliverySpec:
    effective_uid = os.getuid() if uid is None else uid
    raw = read_safe_file(
        spec_path,
        effective_uid,
        allowed_root_symlinks=allowed_root_symlinks,
        max_bytes=MAX_SPEC_BYTES,
        strict_private_mode=False,
        allow_root_owned=True,
        label="app-spec.json",
    )
    try:
        parsed = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise ReleaseError("spec_invalid", "app-spec.json is not valid JSON")
    return parse_delivery_spec(parsed, redactor)


def resolve_config_subpath(config_dir: Path, rel_path: str, ctx: RuntimeConfig, label: str) -> Path:
    if not _is_safe_rel_path(rel_path):
        raise ReleaseError("unsafe_path", f"{label} must be a clean relative path under config_dir")
    full = config_dir / rel_path
    verify_no_symlink_components(full, ctx.uid, allowed_root_symlinks=ctx.allowed_root_symlinks)
    try:
        full.relative_to(config_dir)
    except ValueError:
        raise ReleaseError("unsafe_path", f"{label} escapes config_dir")
    return full


def copy_staged_file_with_sha256(
    src: Path,
    dst: Path,
    ctx: RuntimeConfig,
    *,
    max_bytes: int,
    label: str,
) -> tuple[str, int]:
    """Copy a privately staged input file into isolated staging via O_NOFOLLOW and hash it."""
    verify_no_symlink_components(src, ctx.uid, allowed_root_symlinks=ctx.allowed_root_symlinks)
    flags_in = os.O_RDONLY | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0)
    try:
        fd_in = os.open(src, flags_in)
    except OSError as exc:
        raise ReleaseError("file_open_failed", f"cannot safely open {label}: {exc.strerror or 'error'}")
    try:
        st = os.fstat(fd_in)
        if not stat.S_ISREG(st.st_mode):
            raise ReleaseError("unsafe_file", f"{label} must be a regular file")
        if st.st_nlink != 1:
            raise ReleaseError("unsafe_file", f"{label} must not be hardlinked")
        if st.st_uid != ctx.uid:
            raise ReleaseError("unsafe_ownership", f"{label} is not owned by current user")
        if (st.st_mode & 0o022) != 0:
            raise ReleaseError("unsafe_permissions", f"{label} must not be writable by group or others")
        if (st.st_mode & 0o077) != 0:
            parent_st = os.lstat(src.parent)
            if parent_st.st_uid != ctx.uid or (parent_st.st_mode & 0o077) != 0:
                raise ReleaseError(
                    "unsafe_permissions",
                    f"{label} is not privately staged (file or parent directory must deny group/other access)",
                )
        if st.st_size > max_bytes:
            raise ReleaseError("file_too_large", f"{label} exceeds maximum archive size")
        flags_out = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0)
        fd_out = os.open(dst, flags_out, 0o600)
        try:
            h = hashlib.sha256()
            total = 0
            while True:
                chunk = os.read(fd_in, 131072)
                if not chunk:
                    break
                total += len(chunk)
                if total > max_bytes:
                    raise ReleaseError("file_too_large", f"{label} exceeded maximum archive size")
                h.update(chunk)
                view = memoryview(chunk)
                written = 0
                while written < len(view):
                    written += os.write(fd_out, view[written:])
            os.fsync(fd_out)
            return h.hexdigest(), total
        finally:
            os.close(fd_out)
    finally:
        os.close(fd_in)


def atomic_write_private(path: Path, data: bytes) -> None:
    """Atomically write `data` to `path` with mode 0600 and fsync."""
    parent = path.parent
    tmp_path = parent / f".{path.name}.tmp.{os.getpid()}.{os.urandom(6).hex()}"
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0)
    fd = os.open(tmp_path, flags, 0o600)
    try:
        view = memoryview(data)
        written = 0
        while written < len(view):
            written += os.write(fd, view[written:])
        os.fsync(fd)
    except Exception:
        os.close(fd)
        try:
            os.unlink(tmp_path)
        except OSError:
            pass
        raise
    os.close(fd)
    os.replace(tmp_path, path)


# ---- Subprocess runner (fixed binaries, sealed environment, no shell) -------

def _is_keychain_interaction_refused(stdout: bytes, stderr: bytes) -> bool:
    combined = (stderr + b"\n" + stdout).decode("utf-8", "replace").lower()
    return (
        "errsecinteractionnotallowed" in combined
        or "user interaction is not allowed" in combined
    )


def run_tool(
    cmd: list[str],
    ctx: RuntimeConfig,
    tmpdir: Path,
    *,
    timeout: int = TOOL_TIMEOUT_QUICK,
) -> subprocess.CompletedProcess[bytes]:
    try:
        return subprocess.run(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=ctx.sealed_env(tmpdir),
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired:
        raise ReleaseError("tool_timeout", f"Apple tool timed out: {Path(cmd[0]).name}")
    except OSError:
        raise ReleaseError("tool_unavailable", f"required Apple tool unavailable: {Path(cmd[0]).name}")


# ---- Host validation (physical macOS delivery host only) --------------------

def verify_signing_host(ctx: RuntimeConfig, tmpdir: Path) -> str:
    if ctx.platform != "darwin":
        raise ReleaseError("host_refused", "iOS signing runs on a physical macOS delivery host only")

    for bin_path in (
        ctx.codesign_bin,
        ctx.security_bin,
        ctx.ditto_bin,
        ctx.xcrun_bin,
        ctx.scutil_bin,
        ctx.sysctl_bin,
        ctx.hostname_bin,
    ):
        if not bin_path.is_file() or not os.access(bin_path, os.X_OK):
            raise ReleaseError("tool_unavailable", f"required Apple tool missing: {bin_path.name}")

    vm_res = run_tool([str(ctx.sysctl_bin), "-n", "kern.hv_vmm_present"], ctx, tmpdir)
    if vm_res.returncode != 0 or vm_res.stdout.decode("utf-8", "replace").strip() != "0":
        raise ReleaseError("host_refused", "signing is permitted on a physical Mac host only, not a virtual machine")

    sc_res = run_tool([str(ctx.scutil_bin), "--get", "LocalHostName"], ctx, tmpdir)
    local_host = sc_res.stdout.decode("utf-8", "replace").strip() if sc_res.returncode == 0 else ""
    hn_res = run_tool([str(ctx.hostname_bin), "-s"], ctx, tmpdir)
    short_host = hn_res.stdout.decode("utf-8", "replace").strip() if hn_res.returncode == 0 else ""

    if not local_host or not short_host or local_host.lower() != short_host.lower():
        raise ReleaseError("host_refused", "physical signing host LocalHostName and short hostname must be non-empty and consistent")

    verify_no_symlink_components(ctx.login_keychain, ctx.uid, allowed_root_symlinks=ctx.allowed_root_symlinks)
    try:
        kst = os.lstat(ctx.login_keychain)
    except FileNotFoundError:
        raise ReleaseError("keychain_unavailable", "existing login keychain not found")
    if not stat.S_ISREG(kst.st_mode) or kst.st_uid != ctx.uid or (kst.st_mode & 0o022) != 0:
        raise ReleaseError("keychain_unavailable", "existing login keychain has unexpected type, owner, or permissions")
    return short_host


# ---- Minimal strict ASN.1 DER X.509 certificate parser ----------------------

def _read_der_tlv(buf: bytes, offset: int) -> tuple[int, bytes, int]:
    if offset >= len(buf):
        raise ReleaseError("certificate_invalid", "truncated DER structure")
    tag = buf[offset]
    offset += 1
    if offset >= len(buf):
        raise ReleaseError("certificate_invalid", "truncated DER length")
    first_len = buf[offset]
    offset += 1
    if first_len < 0x80:
        length = first_len
    else:
        num_bytes = first_len & 0x7F
        if num_bytes == 0 or num_bytes > 4 or offset + num_bytes > len(buf):
            raise ReleaseError("certificate_invalid", "invalid DER length encoding")
        length = int.from_bytes(buf[offset : offset + num_bytes], "big")
        offset += num_bytes
    end = offset + length
    if end > len(buf):
        raise ReleaseError("certificate_invalid", "DER element extends past buffer")
    return tag, buf[offset:end], end


def _decode_oid(raw: bytes) -> str:
    if not raw:
        raise ReleaseError("certificate_invalid", "empty OID")
    first = raw[0]
    arcs = [first // 40, first % 40]
    value = 0
    for byte in raw[1:]:
        value = (value << 7) | (byte & 0x7F)
        if not (byte & 0x80):
            arcs.append(value)
            value = 0
    return ".".join(str(a) for a in arcs)


def _decode_der_time(tag: int, raw: bytes) -> datetime:
    text = raw.decode("ascii", "strict")
    if tag == 0x17:
        if not re.match(r"^\d{12}Z$", text):
            raise ReleaseError("certificate_invalid", "malformed UTCTime in certificate")
        yy = int(text[0:2])
        year = 2000 + yy if yy < 50 else 1900 + yy
        return datetime(
            year, int(text[2:4]), int(text[4:6]),
            int(text[6:8]), int(text[8:10]), int(text[10:12]),
            tzinfo=timezone.utc,
        )
    if tag == 0x18:
        if not re.match(r"^\d{14}Z$", text):
            raise ReleaseError("certificate_invalid", "malformed GeneralizedTime in certificate")
        return datetime(
            int(text[0:4]), int(text[4:6]), int(text[6:8]),
            int(text[8:10]), int(text[10:12]), int(text[12:14]),
            tzinfo=timezone.utc,
        )
    raise ReleaseError("certificate_invalid", "unsupported ASN.1 time tag in certificate")


@dataclass(frozen=True)
class CertInfo:
    sha1: str
    cn: str
    ou: str
    not_before: datetime
    not_after: datetime


def parse_x509_der(der: bytes) -> CertInfo:
    """Parse CN, OU, validity window, and SHA-1 fingerprint from a DER X.509 certificate."""
    tag, cert_seq, end = _read_der_tlv(der, 0)
    if tag != 0x30 or end != len(der):
        raise ReleaseError("certificate_invalid", "certificate is not a single DER SEQUENCE")
    tbs_tag, tbs, _ = _read_der_tlv(cert_seq, 0)
    if tbs_tag != 0x30:
        raise ReleaseError("certificate_invalid", "missing TBSCertificate SEQUENCE")

    pos = 0
    t, _, next_pos = _read_der_tlv(tbs, pos)
    if t == 0xA0:
        pos = next_pos
    for _ in range(3):
        _, _, pos = _read_der_tlv(tbs, pos)
    val_tag, val_body, pos = _read_der_tlv(tbs, pos)
    if val_tag != 0x30:
        raise ReleaseError("certificate_invalid", "missing certificate Validity SEQUENCE")
    t1, v1, vp = _read_der_tlv(val_body, 0)
    t2, v2, vp_end = _read_der_tlv(val_body, vp)
    if vp_end != len(val_body):
        raise ReleaseError("certificate_invalid", "trailing data in certificate Validity")
    not_before = _decode_der_time(t1, v1)
    not_after = _decode_der_time(t2, v2)

    subj_tag, subj_body, _ = _read_der_tlv(tbs, pos)
    if subj_tag != 0x30:
        raise ReleaseError("certificate_invalid", "missing certificate Subject SEQUENCE")
    cn = ""
    ou = ""
    spos = 0
    while spos < len(subj_body):
        rdn_tag, rdn_body, spos = _read_der_tlv(subj_body, spos)
        if rdn_tag != 0x31:
            continue
        rpos = 0
        while rpos < len(rdn_body):
            ava_tag, ava_body, rpos = _read_der_tlv(rdn_body, rpos)
            if ava_tag != 0x30:
                continue
            oid_tag, oid_raw, apos = _read_der_tlv(ava_body, 0)
            val_t, val_raw, _ = _read_der_tlv(ava_body, apos)
            if oid_tag != 0x06 or val_t not in (0x0C, 0x13, 0x16, 0x14):
                continue
            oid = _decode_oid(oid_raw)
            text = val_raw.decode("utf-8", "replace")
            if oid == "2.5.4.3":
                cn = text
            elif oid == "2.5.4.11":
                ou = text

    sha1 = hashlib.sha1(der).hexdigest().upper()
    return CertInfo(sha1=sha1, cn=cn, ou=ou, not_before=not_before, not_after=not_after)


# ---- Version and build number parsing / comparison --------------------------

def parse_marketing_version(raw: Any) -> tuple[int, int, int]:
    if not isinstance(raw, str) or not VERSION_RE.match(raw):
        raise ReleaseError("invalid_version", "marketing version must be major.minor or major.minor.patch")
    parts = [int(p) for p in raw.split(".")]
    while len(parts) < 3:
        parts.append(0)
    return (parts[0], parts[1], parts[2])


def parse_build_number(raw: Any) -> int:
    if not isinstance(raw, str) or not BUILD_NUM_RE.match(raw):
        raise ReleaseError("invalid_build_number", "CFBundleVersion must be a positive base-10 integer")
    return int(raw)


def parse_utc_timestamp(raw: Any, field_name: str) -> datetime:
    if isinstance(raw, datetime):
        dt = raw
    elif isinstance(raw, str):
        text = raw.strip()
        if text.endswith("Z"):
            text = text[:-1] + "+00:00"
        try:
            dt = datetime.fromisoformat(text)
        except ValueError:
            raise ReleaseError("invalid_timestamp", f"invalid timestamp for {field_name}")
    else:
        raise ReleaseError("invalid_timestamp", f"missing or invalid timestamp for {field_name}")
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt.astimezone(timezone.utc)


def compare_version_build(
    cand_ver: str,
    cand_build: str,
    base_ver: str,
    base_build: str,
) -> str:
    cv = parse_marketing_version(cand_ver)
    cb = parse_build_number(cand_build)
    bv = parse_marketing_version(base_ver)
    bb = parse_build_number(base_build)
    if cv == bv and cb == bb:
        return "equal"
    if cv < bv or cb < bb:
        return "downgrade"
    if cb == bb:
        return "downgrade"
    return "newer"


# ---- Local signing material (device pin, profiles, xcents, keychain) --------

@dataclass(frozen=True)
class DevicePin:
    alias: str
    device_name: str
    udid: str
    core_device_identifier: str


@dataclass(frozen=True)
class TargetSigningMaterial:
    bundle_id: str
    profile_bytes: bytes
    profile_plist: dict[str, Any]
    profile_certs: dict[str, CertInfo]
    xcent_bytes: bytes
    xcent_entitlements: dict[str, Any]


@dataclass(frozen=True)
class SigningMaterial:
    device_pin: DevicePin
    identity_sha1: str
    app: TargetSigningMaterial
    extensions: dict[str, TargetSigningMaterial]  # keyed by extension bundle_name


def load_device_pin(ctx: RuntimeConfig, redactor: Redactor) -> DevicePin:
    dev = ctx.spec.device
    if dev.udid is not None and dev.coredevice_id is not None:
        redactor.register(dev.udid)
        redactor.register(dev.coredevice_id)
        return DevicePin(
            alias=dev.alias,
            device_name=dev.name,
            udid=dev.udid,
            core_device_identifier=dev.coredevice_id,
        )

    # Fallback: read private local device pin JSON under ~/.config/<config_dir>/devices/<alias>.json
    pin_candidates = [
        ctx.config_dir / "devices" / f"{dev.alias}.json",
        ctx.config_dir / f"{dev.alias}-device.json",
    ]
    pin_path = next((p for p in pin_candidates if p.exists()), None)
    if pin_path is None:
        raise ReleaseError(
            "device_config_invalid",
            "device udid and coredevice_id must be declared in ios-delivery.toml or local device pin JSON",
        )
    raw = read_safe_file(
        pin_path,
        ctx.uid,
        allowed_root_symlinks=ctx.allowed_root_symlinks,
        max_bytes=64 * 1024,
        strict_private_mode=True,
        label=pin_path.name,
    )
    try:
        data = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise ReleaseError("device_config_invalid", "device pin file is not valid JSON")
    if not isinstance(data, dict):
        raise ReleaseError("device_config_invalid", "device pin file must be a JSON object")
    allowed_keys = {"schema", "deviceName", "udid", "coreDeviceIdentifier", "platform", "deviceClass"}
    if set(data.keys()) - allowed_keys:
        raise ReleaseError("device_config_invalid", "device pin file contains unexpected fields")
    if data.get("schema") != SCHEMA_DEVICE_PIN:
        raise ReleaseError("device_config_invalid", "device pin file has unsupported schema")
    if data.get("deviceName") != dev.name:
        raise ReleaseError("device_config_invalid", "device pin deviceName does not match configured device")
    if data.get("platform") != "iOS":
        raise ReleaseError("device_config_invalid", "device pin must target iOS")
    udid = data.get("udid")
    if not isinstance(udid, str) or not UDID_RE.match(udid):
        raise ReleaseError("device_config_invalid", "device pin has invalid UDID")
    if dev.udid is not None and udid != dev.udid:
        raise ReleaseError("device_config_invalid", "device pin UDID disagrees with ios-delivery.toml")
    core_id = data.get("coreDeviceIdentifier")
    if not isinstance(core_id, str) or not UUID_RE.match(core_id):
        raise ReleaseError("device_config_invalid", "device pin requires valid coreDeviceIdentifier UUID")
    if dev.coredevice_id is not None and core_id != dev.coredevice_id:
        raise ReleaseError("device_config_invalid", "device pin coreDeviceIdentifier disagrees with ios-delivery.toml")
    redactor.register(udid)
    redactor.register(core_id)
    return DevicePin(alias=dev.alias, device_name=dev.name, udid=udid, core_device_identifier=core_id)


def _contains_bare_wildcard(value: Any) -> bool:
    if isinstance(value, str):
        return value.strip() == "*"
    if isinstance(value, list):
        return any(isinstance(item, str) and item.strip() == "*" for item in value)
    return False


def _profile_app_id_covers(
    profile_app_id: str,
    expected_app_id: str,
    team_id: str,
    allow_scoped_prefix_wildcard: bool,
) -> bool:
    """Return True if a provisioning profile's application-identifier covers expected_app_id.

    Exact match always succeeds. When allow_scoped_prefix_wildcard is True (only for
    entitlement-free targets without app groups or AutoFill), also accept a team-scoped
    reverse-DNS prefix wildcard such as `<TEAM>.<prefix>.*` while rejecting bare `*`,
    team-wide `<TEAM>.*`, foreign-team wildcards, and empty/wildcarded middle labels.
    """
    if profile_app_id == expected_app_id:
        return True
    if not allow_scoped_prefix_wildcard:
        return False
    team_prefix = f"{team_id}."
    if not profile_app_id.startswith(team_prefix) or not profile_app_id.endswith(".*"):
        return False
    mid = profile_app_id[len(team_prefix) : -2]
    if not mid or "*" in mid:
        return False
    if not all(label for label in mid.split(".")):
        return False
    prefix_with_dot = profile_app_id[:-1]
    return expected_app_id.startswith(prefix_with_dot) and len(expected_app_id) > len(prefix_with_dot)


def _normalize_kag_entry(entry: str, team_id: str) -> str:
    if entry.startswith("$(AppIdentifierPrefix)"):
        return f"{team_id}.{entry[len('$(AppIdentifierPrefix)'):]}"
    return entry


def _profile_associated_domains_cover(profile_val: Any, required: tuple[str, ...]) -> bool:
    if profile_val == "*":
        return True
    if not isinstance(profile_val, list) or not profile_val:
        return False
    if not all(isinstance(pat, str) and bool(pat) for pat in profile_val):
        return False
    if "*" in profile_val:
        return True
    for dom in required:
        if not any(fnmatch.fnmatchcase(dom, pat) for pat in profile_val):
            return False
    return True


def validate_target_entitlements(
    entitlements: Any,
    *,
    team_id: str,
    bundle_id: str,
    required_app_groups: tuple[str, ...],
    required_keychain_access_groups: tuple[str, ...],
    requires_autofill_credential_provider: bool,
    required_associated_domains: tuple[str, ...] = (),
    source: str,
) -> dict[str, Any]:
    """Fail-closed validation of release entitlements (.xcent and post-sign codesign output)."""
    if not isinstance(entitlements, dict):
        raise ReleaseError("entitlements_invalid", f"{source} entitlements must be a plist dictionary")

    # Unconditionally refuse get-task-allow=true (or non-bool) in release builds.
    if GET_TASK_ALLOW_KEY in entitlements:
        gta = entitlements[GET_TASK_ALLOW_KEY]
        if type(gta) is not bool or gta is not False:
            raise ReleaseError(
                "entitlements_refused",
                f"{source} disallows get-task-allow=true in release builds",
            )

    # Never permit bare "*" wildcards in any entitlement value.
    for key, val in entitlements.items():
        if _contains_bare_wildcard(val):
            raise ReleaseError(
                "entitlements_refused",
                f"{source} entitlement {key} contains forbidden bare wildcard '*'",
            )

    app_id = f"{team_id}.{bundle_id}"
    allowed_keys = {
        APP_ID_ENTITLEMENT_KEY,
        TEAM_ID_ENTITLEMENT_KEY,
        KEYCHAIN_GROUPS_ENTITLEMENT_KEY,
        GET_TASK_ALLOW_KEY,
    }
    if required_app_groups:
        allowed_keys.add(APP_GROUPS_ENTITLEMENT_KEY)
    if requires_autofill_credential_provider:
        allowed_keys.add(AUTOFILL_ENTITLEMENT_KEY)
    if required_associated_domains:
        allowed_keys.add(ASSOCIATED_DOMAINS_ENTITLEMENT_KEY)

    extra = sorted(set(entitlements.keys()) - allowed_keys)
    if extra:
        raise ReleaseError(
            "entitlements_refused",
            f"{source} contains disallowed entitlement key(s): {', '.join(extra)}",
        )

    if entitlements.get(APP_ID_ENTITLEMENT_KEY) != app_id:
        raise ReleaseError(
            "entitlements_refused",
            f"{source} application-identifier does not match {app_id}",
        )
    if entitlements.get(TEAM_ID_ENTITLEMENT_KEY) != team_id:
        raise ReleaseError(
            "entitlements_refused",
            f"{source} com.apple.developer.team-identifier does not match configured team",
        )

    # App groups
    if required_app_groups:
        actual_groups = entitlements.get(APP_GROUPS_ENTITLEMENT_KEY)
        if (
            not isinstance(actual_groups, list)
            or not all(isinstance(g, str) and "*" not in g for g in actual_groups)
            or set(actual_groups) != set(required_app_groups)
        ):
            raise ReleaseError(
                "entitlements_refused",
                f"{source} {APP_GROUPS_ENTITLEMENT_KEY} does not match required policy",
            )

    # Keychain access groups (no wildcards in release xcent/signed entitlements)
    raw_kag = entitlements.get(KEYCHAIN_GROUPS_ENTITLEMENT_KEY)
    if required_keychain_access_groups:
        if not isinstance(raw_kag, list) or not all(isinstance(g, str) for g in raw_kag):
            raise ReleaseError(
                "entitlements_refused",
                f"{source} is missing required {KEYCHAIN_GROUPS_ENTITLEMENT_KEY}",
            )
        normalized_kag = [_normalize_kag_entry(g, team_id) for g in raw_kag]
        if any("*" in g or not g.startswith(f"{team_id}.") for g in normalized_kag):
            raise ReleaseError(
                "entitlements_refused",
                f"{source} {KEYCHAIN_GROUPS_ENTITLEMENT_KEY} contains wildcard or invalid team prefix",
            )
        allowed_kags = set(required_keychain_access_groups) | {app_id}
        if not set(required_keychain_access_groups).issubset(set(normalized_kag)) or not set(
            normalized_kag
        ).issubset(allowed_kags):
            raise ReleaseError(
                "entitlements_refused",
                f"{source} {KEYCHAIN_GROUPS_ENTITLEMENT_KEY} does not match required policy",
            )
    elif raw_kag is not None:
        if not isinstance(raw_kag, list) or not all(isinstance(g, str) for g in raw_kag):
            raise ReleaseError("entitlements_refused", f"{source} {KEYCHAIN_GROUPS_ENTITLEMENT_KEY} must be a list of strings")
        normalized_kag = [_normalize_kag_entry(g, team_id) for g in raw_kag]
        if any("*" in g or g != app_id for g in normalized_kag):
            raise ReleaseError(
                "entitlements_refused",
                f"{source} {KEYCHAIN_GROUPS_ENTITLEMENT_KEY} grants unexpected keychain group",
            )

    # AutoFill Credential Provider
    if requires_autofill_credential_provider:
        if entitlements.get(AUTOFILL_ENTITLEMENT_KEY) is not True:
            raise ReleaseError(
                "entitlements_refused",
                f"{source} is missing required {AUTOFILL_ENTITLEMENT_KEY}=true",
            )
    elif AUTOFILL_ENTITLEMENT_KEY in entitlements:
        raise ReleaseError(
            "entitlements_refused",
            f"{source} unexpectedly declares {AUTOFILL_ENTITLEMENT_KEY}",
        )

    # Associated Domains
    if required_associated_domains:
        actual_domains = entitlements.get(ASSOCIATED_DOMAINS_ENTITLEMENT_KEY)
        if (
            not isinstance(actual_domains, list)
            or not all(isinstance(d, str) and _is_valid_associated_domain(d) for d in actual_domains)
            or len(actual_domains) != len(set(actual_domains))
            or set(actual_domains) != set(required_associated_domains)
        ):
            raise ReleaseError(
                "entitlements_refused",
                f"{source} {ASSOCIATED_DOMAINS_ENTITLEMENT_KEY} does not match required policy",
            )
    elif ASSOCIATED_DOMAINS_ENTITLEMENT_KEY in entitlements:
        raise ReleaseError(
            "entitlements_refused",
            f"{source} unexpectedly declares {ASSOCIATED_DOMAINS_ENTITLEMENT_KEY}",
        )

    return dict(entitlements)


_XML_ENTITY_DECL_RE = re.compile(r"<!\s*ENTITY\b", re.IGNORECASE)


def _validate_xml_plist_structure(raw: bytes, *, err_code: str, label: str) -> None:
    """Reject XML entity declarations, duplicate `<key>` entries in any `<dict>`, and misplaced `<key>`."""
    if raw.startswith(b"bplist00"):
        return
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        raise ReleaseError(err_code, f"{label} is not valid UTF-8 XML plist")
    if _XML_ENTITY_DECL_RE.search(text):
        raise ReleaseError(err_code, f"{label} contains forbidden XML ENTITY declaration")
    try:
        root = ET.fromstring(text)
    except ET.ParseError:
        raise ReleaseError(err_code, f"{label} is not well-formed XML plist")

    def walk(elem: ET.Element, parent_tag: str | None) -> None:
        if elem.tag.startswith("{"):
            raise ReleaseError(err_code, f"{label} contains unexpected XML namespace")
        if elem.tag == "key" and parent_tag != "dict":
            raise ReleaseError(err_code, f"{label} contains <key> outside <dict>")
        if elem.tag == "dict":
            children = list(elem)
            if len(children) % 2 != 0:
                raise ReleaseError(err_code, f"{label} has unbalanced <dict> key/value entries")
            seen_keys: set[str] = set()
            for idx in range(0, len(children), 2):
                key_elem = children[idx]
                val_elem = children[idx + 1]
                if key_elem.tag != "key":
                    raise ReleaseError(err_code, f"{label} has non-<key> entry where <dict> key expected")
                if val_elem.tag == "key":
                    raise ReleaseError(err_code, f"{label} has <key> where <dict> value expected")
                if len(key_elem) != 0:
                    raise ReleaseError(err_code, f"{label} has nested element inside <key>")
                key_name = key_elem.text or ""
                if key_name in seen_keys:
                    raise ReleaseError(err_code, f"{label} contains duplicate XML plist key")
                seen_keys.add(key_name)
                walk(val_elem, "dict")
            return
        for child in elem:
            walk(child, elem.tag)

    walk(root, None)


def safe_loads_plist(raw: bytes, *, err_code: str, label: str) -> Any:
    """Strictly validate XML plist structure (no <!ENTITY, no duplicate <key>) before `plistlib.loads`."""
    _validate_xml_plist_structure(raw, err_code=err_code, label=label)
    try:
        return plistlib.loads(raw)
    except Exception:
        raise ReleaseError(err_code, f"{label} is not a valid plist")


def decode_and_validate_profile(
    profile_bytes: bytes,
    device_pin: DevicePin,
    xcent_entitlements: dict[str, Any],
    *,
    bundle_id: str,
    required_app_groups: tuple[str, ...],
    required_keychain_access_groups: tuple[str, ...],
    requires_autofill_credential_provider: bool,
    required_associated_domains: tuple[str, ...] = (),
    ctx: RuntimeConfig,
    tmpdir: Path,
    redactor: Redactor,
) -> tuple[dict[str, Any], dict[str, CertInfo]]:
    """Decode CMS provisioning profile via Apple security tool and enforce all constraints."""
    staged_profile = tmpdir / f"profile-{os.urandom(4).hex()}.mobileprovision"
    atomic_write_private(staged_profile, profile_bytes)
    res = run_tool([str(ctx.security_bin), "cms", "-D", "-i", str(staged_profile)], ctx, tmpdir)
    if res.returncode != 0 or not res.stdout:
        raise ReleaseError("profile_invalid", "provisioning profile CMS verification failed")
    plist = safe_loads_plist(res.stdout, err_code="profile_invalid", label="provisioning profile payload")
    if not isinstance(plist, dict):
        raise ReleaseError("profile_invalid", "provisioning profile payload must be a dictionary")

    for sensitive_key in ("UUID", "Name", "AppIDName"):
        val = plist.get(sensitive_key)
        if isinstance(val, str):
            redactor.register(val)
    provisioned = plist.get("ProvisionedDevices")
    if isinstance(provisioned, list):
        for dev in provisioned:
            if isinstance(dev, str):
                redactor.register(dev)

    team_id = ctx.spec.team_id
    app_identifier = f"{team_id}.{bundle_id}"
    team_ids = plist.get("TeamIdentifier")
    if not isinstance(team_ids, list) or team_ids != [team_id]:
        raise ReleaseError("profile_refused", "provisioning profile team does not match required team")
    prefixes = plist.get("ApplicationIdentifierPrefix")
    if not isinstance(prefixes, list) or team_id not in prefixes:
        raise ReleaseError("profile_refused", "provisioning profile ApplicationIdentifierPrefix does not match team")

    if plist.get("ProvisionsAllDevices") is True:
        raise ReleaseError("profile_refused", "enterprise ProvisionsAllDevices profiles are not allowed")
    platforms = plist.get("Platform")
    if platforms is not None:
        if not isinstance(platforms, list) or "iOS" not in platforms:
            raise ReleaseError("profile_refused", "provisioning profile is not eligible for iOS")

    now = ctx.now()
    created = parse_utc_timestamp(plist.get("CreationDate"), "profile.CreationDate")
    expires = parse_utc_timestamp(plist.get("ExpirationDate"), "profile.ExpirationDate")
    if created > now + timedelta(seconds=MAX_CLOCK_SKEW_SECONDS):
        raise ReleaseError("profile_not_yet_valid", "provisioning profile creation date is in the future")
    if expires <= now + timedelta(seconds=MIN_VALIDITY_MARGIN_SECONDS):
        raise ReleaseError("profile_expired", "provisioning profile is expired or expiring imminently")

    if not isinstance(provisioned, list) or not provisioned or not all(isinstance(d, str) for d in provisioned):
        raise ReleaseError("profile_ineligible", "provisioning profile has no ProvisionedDevices list")
    if device_pin.udid not in provisioned:
        raise ReleaseError("profile_ineligible", "provisioning profile does not authorize pinned device")

    p_ent = plist.get("Entitlements")
    if not isinstance(p_ent, dict):
        raise ReleaseError("profile_entitlements_invalid", "provisioning profile has no Entitlements dictionary")
    if p_ent.get("beta-reports-active") is True:
        raise ReleaseError("profile_refused", "TestFlight/App Store beta-reports-active profiles are not allowed")

    # Never allow bare "*" wildcards in profile entitlements, except for
    # com.apple.developer.associated-domains when the policy explicitly opts in via
    # required_associated_domains (Apple iOS profiles grant "*" or ["*"] for Associated Domains,
    # while the app's .xcent must still list only the exact concrete required_associated_domains).
    for key, val in p_ent.items():
        if key == ASSOCIATED_DOMAINS_ENTITLEMENT_KEY and required_associated_domains:
            continue
        if _contains_bare_wildcard(val):
            raise ReleaseError(
                "profile_entitlements_refused",
                f"provisioning profile entitlement {key} contains forbidden bare wildcard '*'",
            )

    allow_scoped_prefix_wildcard = (
        not required_app_groups
        and not requires_autofill_credential_provider
        and not required_associated_domains
    )
    p_app_id = p_ent.get(APP_ID_ENTITLEMENT_KEY)
    if not isinstance(p_app_id, str) or not _profile_app_id_covers(
        p_app_id,
        app_identifier,
        team_id,
        allow_scoped_prefix_wildcard,
    ):
        raise ReleaseError("profile_entitlements_refused", "provisioning profile application-identifier mismatch")
    if p_ent.get(TEAM_ID_ENTITLEMENT_KEY) != team_id:
        raise ReleaseError("profile_entitlements_refused", "provisioning profile team-identifier mismatch")

    # App groups coverage
    if required_app_groups:
        p_groups = p_ent.get(APP_GROUPS_ENTITLEMENT_KEY)
        if (
            not isinstance(p_groups, list)
            or not all(isinstance(g, str) and "*" not in g for g in p_groups)
            or not set(required_app_groups).issubset(set(p_groups))
        ):
            raise ReleaseError(
                "profile_entitlements_refused",
                "provisioning profile does not cover all required application groups",
            )

    # Keychain access groups coverage (allows exact match or team-scoped `<TEAM>.*`, never bare `*`)
    xcent_kags_raw = xcent_entitlements.get(KEYCHAIN_GROUPS_ENTITLEMENT_KEY)
    needed_kags = set(required_keychain_access_groups)
    if isinstance(xcent_kags_raw, list):
        for g in xcent_kags_raw:
            needed_kags.add(_normalize_kag_entry(g, team_id))
    if needed_kags:
        p_kag = p_ent.get(KEYCHAIN_GROUPS_ENTITLEMENT_KEY)
        if (
            not isinstance(p_kag, list)
            or not p_kag
            or not all(
                isinstance(g, str)
                and g.strip() != "*"
                and (g.startswith(f"{team_id}.") or g in PROFILE_ONLY_KEYCHAIN_GROUPS)
                for g in p_kag
            )
        ):
            raise ReleaseError(
                "profile_entitlements_refused",
                "provisioning profile keychain-access-groups invalid or wildcarded",
            )
        has_team_wild = f"{team_id}.*" in p_kag
        if not has_team_wild and not needed_kags.issubset(set(p_kag)):
            raise ReleaseError(
                "profile_entitlements_refused",
                "provisioning profile keychain-access-groups does not cover required groups",
            )

    # AutoFill coverage
    if requires_autofill_credential_provider:
        if p_ent.get(AUTOFILL_ENTITLEMENT_KEY) is not True:
            raise ReleaseError(
                "profile_entitlements_refused",
                "provisioning profile does not grant autofill-credential-provider",
            )

    # Associated Domains coverage
    if required_associated_domains:
        p_domains = p_ent.get(ASSOCIATED_DOMAINS_ENTITLEMENT_KEY)
        if not _profile_associated_domains_cover(p_domains, required_associated_domains):
            raise ReleaseError(
                "profile_entitlements_refused",
                "provisioning profile does not authorize all required associated domains",
            )

    if GET_TASK_ALLOW_KEY in p_ent and type(p_ent[GET_TASK_ALLOW_KEY]) is not bool:
        raise ReleaseError("profile_entitlements_refused", "provisioning profile get-task-allow must be boolean")

    # DeveloperCertificates
    raw_certs = plist.get("DeveloperCertificates")
    if not isinstance(raw_certs, list) or not raw_certs:
        raise ReleaseError("profile_no_certificates", "provisioning profile lists no DeveloperCertificates")
    valid_certs: dict[str, CertInfo] = {}
    for blob in raw_certs:
        if not isinstance(blob, (bytes, bytearray)):
            raise ReleaseError("profile_invalid", "provisioning profile certificate entry is not DER bytes")
        info = parse_x509_der(bytes(blob))
        redactor.register(info.sha1)
        redactor.register(info.cn)
        if not info.cn.startswith(ALLOWED_IDENTITY_PREFIX):
            continue
        if info.ou != team_id:
            continue
        if info.not_before > now + timedelta(seconds=MAX_CLOCK_SKEW_SECONDS):
            continue
        if info.not_after <= now + timedelta(seconds=MIN_VALIDITY_MARGIN_SECONDS):
            continue
        valid_certs[info.sha1] = info
    if not valid_certs:
        raise ReleaseError(
            "profile_no_valid_certificate",
            "provisioning profile contains no active Apple Development certificate for required team",
        )
    return plist, valid_certs


def match_login_keychain_identity(
    profile_certs: dict[str, CertInfo],
    ctx: RuntimeConfig,
    tmpdir: Path,
    redactor: Redactor,
) -> str:
    """Find the single valid Apple Development identity in login keychain matching all profiles."""
    res = run_tool(
        [str(ctx.security_bin), "find-identity", "-v", "-p", "codesigning", str(ctx.login_keychain)],
        ctx,
        tmpdir,
        timeout=ctx.quick_timeout_seconds,
    )
    if res.returncode != 0:
        if _is_keychain_interaction_refused(res.stdout, res.stderr):
            raise ReleaseError("keychain_locked", "non-interactive login keychain access refused")
        raise ReleaseError("keychain_unavailable", "cannot query valid codesigning identities in login keychain")

    matched: list[str] = []
    seen_sha1: set[str] = set()
    for line in res.stdout.decode("utf-8", "replace").splitlines():
        m = IDENTITY_LINE_RE.match(line)
        if not m:
            continue
        sha1 = m.group(1).upper()
        label = m.group(2)
        redactor.register(sha1)
        redactor.register(label)
        if not label.startswith(ALLOWED_IDENTITY_PREFIX):
            continue
        cert = profile_certs.get(sha1)
        if cert is None or cert.cn != label:
            continue
        if sha1 not in seen_sha1:
            seen_sha1.add(sha1)
            matched.append(sha1)

    if len(matched) == 0:
        raise ReleaseError(
            "identity_unavailable",
            "no valid Apple Development signing identity in login keychain matches provisioning profiles",
        )
    if len(matched) > 1:
        raise ReleaseError(
            "identity_unavailable",
            "multiple Apple Development signing identities in login keychain match provisioning profiles; refusing ambiguity",
        )
    return matched[0]


def _load_target_material(
    *,
    bundle_id: str,
    profile_rel: str,
    xcent_rel: str,
    required_app_groups: tuple[str, ...],
    required_keychain_access_groups: tuple[str, ...],
    requires_autofill_credential_provider: bool,
    required_associated_domains: tuple[str, ...] = (),
    device_pin: DevicePin,
    ctx: RuntimeConfig,
    tmpdir: Path,
    redactor: Redactor,
) -> TargetSigningMaterial:
    xcent_path = resolve_config_subpath(ctx.config_dir, xcent_rel, ctx, xcent_rel)
    xcent_bytes = read_safe_file(
        xcent_path,
        ctx.uid,
        allowed_root_symlinks=ctx.allowed_root_symlinks,
        max_bytes=MAX_CONFIG_BYTES,
        strict_private_mode=True,
        label=xcent_rel,
    )
    xcent_raw = safe_loads_plist(xcent_bytes, err_code="entitlements_invalid", label=xcent_rel)
    xcent_entitlements = validate_target_entitlements(
        xcent_raw,
        team_id=ctx.spec.team_id,
        bundle_id=bundle_id,
        required_app_groups=required_app_groups,
        required_keychain_access_groups=required_keychain_access_groups,
        requires_autofill_credential_provider=requires_autofill_credential_provider,
        required_associated_domains=required_associated_domains,
        source=xcent_rel,
    )

    profile_path = resolve_config_subpath(ctx.config_dir, profile_rel, ctx, profile_rel)
    profile_bytes = read_safe_file(
        profile_path,
        ctx.uid,
        allowed_root_symlinks=ctx.allowed_root_symlinks,
        max_bytes=MAX_CONFIG_BYTES,
        strict_private_mode=True,
        label=profile_rel,
    )
    profile_plist, profile_certs = decode_and_validate_profile(
        profile_bytes,
        device_pin,
        xcent_entitlements,
        bundle_id=bundle_id,
        required_app_groups=required_app_groups,
        required_keychain_access_groups=required_keychain_access_groups,
        requires_autofill_credential_provider=requires_autofill_credential_provider,
        required_associated_domains=required_associated_domains,
        ctx=ctx,
        tmpdir=tmpdir,
        redactor=redactor,
    )
    return TargetSigningMaterial(
        bundle_id=bundle_id,
        profile_bytes=profile_bytes,
        profile_plist=profile_plist,
        profile_certs=profile_certs,
        xcent_bytes=xcent_bytes,
        xcent_entitlements=xcent_entitlements,
    )


def load_signing_material(ctx: RuntimeConfig, tmpdir: Path, redactor: Redactor) -> SigningMaterial:
    verify_private_dir(ctx.config_dir, ctx, create=False)
    device_pin = load_device_pin(ctx, redactor)
    app = ctx.spec.app

    app_mat = _load_target_material(
        bundle_id=app.bundle_id,
        profile_rel=app.profile_path,
        xcent_rel=app.xcent_path,
        required_app_groups=app.required_app_groups,
        required_keychain_access_groups=app.required_keychain_access_groups,
        requires_autofill_credential_provider=app.requires_autofill_credential_provider,
        required_associated_domains=app.required_associated_domains,
        device_pin=device_pin,
        ctx=ctx,
        tmpdir=tmpdir,
        redactor=redactor,
    )

    common_certs: dict[str, CertInfo] = dict(app_mat.profile_certs)
    ext_materials: dict[str, TargetSigningMaterial] = {}
    for ext in app.extensions:
        ext_mat = _load_target_material(
            bundle_id=ext.bundle_id,
            profile_rel=ext.profile_path,
            xcent_rel=ext.xcent_path,
            required_app_groups=ext.required_app_groups,
            required_keychain_access_groups=ext.required_keychain_access_groups,
            requires_autofill_credential_provider=ext.requires_autofill_credential_provider,
            device_pin=device_pin,
            ctx=ctx,
            tmpdir=tmpdir,
            redactor=redactor,
        )
        ext_materials[ext.bundle_name] = ext_mat
        common_certs = {sha: info for sha, info in common_certs.items() if sha in ext_mat.profile_certs}

    if not common_certs:
        raise ReleaseError(
            "profile_no_valid_certificate",
            "app and extension provisioning profiles share no common active Apple Development certificate",
        )
    identity_sha1 = match_login_keychain_identity(common_certs, ctx, tmpdir, redactor)
    return SigningMaterial(
        device_pin=device_pin,
        identity_sha1=identity_sha1,
        app=app_mat,
        extensions=ext_materials,
    )


# ---- Immutable release evidence validation ----------------------------------

@dataclass(frozen=True)
class EvidenceFileEntry:
    path: str
    sha256: str
    size_bytes: int
    mode: int


@dataclass(frozen=True)
class ReleaseEvidence:
    target_id: str
    device_alias: str
    release_id: str
    created_at: datetime
    repository: str
    commit: str
    ci_artifact_id: int
    ci_unsigned_sha256: str
    build_host: str
    ci_run_id: int
    ci_run_attempt: int
    filename: str
    marketing_version: str
    build_number: str
    artifact_sha256: str
    artifact_size_bytes: int
    files: dict[str, EvidenceFileEntry]


def load_and_validate_evidence(
    evidence_path: Path,
    expected_sha256: str,
    expected_evidence_sha256: str | None,
    ctx: RuntimeConfig,
    *,
    signing_host: str,
) -> ReleaseEvidence:
    if not HEX64_RE.match(expected_sha256):
        raise ReleaseError("invalid_arguments", "--expected-sha256 must be a 64-character lowercase hex SHA-256")
    if expected_evidence_sha256 is not None and not HEX64_RE.match(expected_evidence_sha256):
        raise ReleaseError("invalid_arguments", "--expected-evidence-sha256 must be a 64-character lowercase hex SHA-256")

    raw = read_safe_file(
        evidence_path,
        ctx.uid,
        allowed_root_symlinks=ctx.allowed_root_symlinks,
        max_bytes=MAX_EVIDENCE_BYTES,
        strict_private_mode=False,
        label="release evidence",
    )
    if expected_evidence_sha256 is not None:
        actual_ev_sha = hashlib.sha256(raw).hexdigest()
        if actual_ev_sha != expected_evidence_sha256:
            raise ReleaseError("evidence_digest_mismatch", "release evidence SHA-256 does not match pinned digest")

    try:
        data = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise ReleaseError("evidence_invalid", "release evidence is not valid JSON")
    if not isinstance(data, dict):
        raise ReleaseError("evidence_invalid", "release evidence must be a JSON object")

    expected_top_keys = {
        "schema",
        "target_id",
        "device_alias",
        "release_id",
        "created_at",
        "source",
        "checks",
        "artifact",
    }
    if set(data.keys()) != expected_top_keys:
        raise ReleaseError("evidence_invalid", "release evidence has missing or unexpected top-level fields")
    if data.get("schema") != SCHEMA_EVIDENCE:
        raise ReleaseError("evidence_invalid", "release evidence schema is unsupported")

    app = ctx.spec.app
    if data.get("target_id") != app.target_id:
        raise ReleaseError("evidence_invalid", "release evidence target_id does not match app spec")
    if data.get("device_alias") != ctx.spec.device.alias:
        raise ReleaseError("evidence_invalid", "release evidence device_alias does not match app spec")

    release_id = data.get("release_id")
    if not isinstance(release_id, str) or not RELEASE_ID_RE.match(release_id):
        raise ReleaseError("evidence_invalid", "release evidence release_id is invalid")

    created_at = parse_utc_timestamp(data.get("created_at"), "evidence.created_at")
    now = ctx.now()
    if created_at > now + timedelta(seconds=MAX_CLOCK_SKEW_SECONDS):
        raise ReleaseError("evidence_future", "release evidence created_at is in the future")
    if now - created_at > timedelta(seconds=MAX_EVIDENCE_AGE_SECONDS):
        raise ReleaseError("evidence_stale", "release evidence is older than allowed freshness window")

    source = data.get("source")
    if not isinstance(source, dict):
        raise ReleaseError("evidence_invalid", "release evidence source must be an object")
    repository = source.get("repository")
    if not isinstance(repository, str) or repository not in app.allowed_repositories:
        raise ReleaseError("source_refused", "release evidence repository is not authorized by local policy")
    commit = source.get("commit")
    if not isinstance(commit, str) or not HEX40_RE.match(commit):
        raise ReleaseError("source_refused", "release evidence commit must be a 40-char lowercase hex SHA")
    if release_id != f"{app.target_id}-{commit}":
        raise ReleaseError("evidence_invalid", "release evidence release_id does not match target_id and commit")
    ci_artifact_id = source.get("ci_artifact_id")
    if type(ci_artifact_id) is not int or ci_artifact_id <= 0:
        raise ReleaseError("source_refused", "release evidence ci_artifact_id must be a positive integer")
    ci_unsigned_sha256 = source.get("ci_unsigned_sha256")
    if not isinstance(ci_unsigned_sha256, str) or not HEX64_RE.match(ci_unsigned_sha256):
        raise ReleaseError("source_refused", "release evidence ci_unsigned_sha256 must be a 64-char lowercase hex SHA-256")
    build_host = source.get("build_host")
    if not isinstance(build_host, str) or not BUILD_HOST_RE.match(build_host):
        raise ReleaseError("source_refused", "release evidence build_host is invalid")
    if build_host.lower() == signing_host.lower():
        raise ReleaseError("source_refused", "unsigned build evidence must not claim the local signing host")

    checks = data.get("checks")
    if not isinstance(checks, dict):
        raise ReleaseError("checks_refused", "release evidence checks must be an object")
    if checks.get("ci_verified") is not True:
        raise ReleaseError("checks_refused", "release evidence does not certify ci_verified=true")
    if checks.get("ci_head_sha") != commit:
        raise ReleaseError("checks_refused", "release evidence ci_head_sha does not match source.commit")
    ci_run_id = checks.get("ci_run_id")
    if type(ci_run_id) is not int or ci_run_id <= 0:
        raise ReleaseError("checks_refused", "release evidence ci_run_id must be a positive integer")
    ci_run_attempt = checks.get("ci_run_attempt")
    if type(ci_run_attempt) is not int or ci_run_attempt <= 0:
        raise ReleaseError("checks_refused", "release evidence ci_run_attempt must be a positive integer")

    artifact = data.get("artifact")
    if not isinstance(artifact, dict):
        raise ReleaseError("evidence_invalid", "release evidence artifact must be an object")
    if artifact.get("bundle_name") != app.bundle_name:
        raise ReleaseError("artifact_refused", "release evidence bundle_name does not match policy")
    if artifact.get("bundle_id") != app.bundle_id:
        raise ReleaseError("artifact_refused", "release evidence bundle_id does not match policy")
    if artifact.get("signed") is not False:
        raise ReleaseError("artifact_refused", "release evidence must declare unsigned input (signed=false)")

    filename = artifact.get("filename")
    if not isinstance(filename, str) or "/" in filename or "\\" in filename or not filename.endswith(".zip"):
        raise ReleaseError("artifact_refused", "release evidence artifact filename is invalid")

    marketing_version = artifact.get("marketing_version")
    parse_marketing_version(marketing_version)
    build_number = artifact.get("build_number")
    parsed_build = parse_build_number(build_number)
    if parsed_build <= app.baseline_build_number:
        raise ReleaseError(
            "downgrade_refused",
            f"candidate build {parsed_build} must exceed baseline {app.baseline_build_number}",
            exit_code=EXIT_DOWNGRADE,
        )

    art_sha = artifact.get("sha256")
    if not isinstance(art_sha, str) or not HEX64_RE.match(art_sha):
        raise ReleaseError("artifact_refused", "release evidence artifact sha256 is invalid")
    if art_sha != expected_sha256:
        raise ReleaseError("digest_mismatch", "release evidence artifact sha256 does not match --expected-sha256")

    art_size = artifact.get("size_bytes")
    if type(art_size) is not int or art_size <= 0 or art_size > MAX_ARCHIVE_BYTES:
        raise ReleaseError("artifact_refused", "release evidence artifact size_bytes is out of bounds")

    raw_files = artifact.get("files")
    if not isinstance(raw_files, list) or not raw_files or len(raw_files) > MAX_ARCHIVE_ENTRIES:
        raise ReleaseError("artifact_refused", "release evidence must include a non-empty artifact.files inventory")
    file_map: dict[str, EvidenceFileEntry] = {}
    for entry in raw_files:
        if not isinstance(entry, dict):
            raise ReleaseError("artifact_refused", "evidence file entry must be an object")
        fpath = entry.get("path")
        fsha = entry.get("sha256")
        fsize = entry.get("size_bytes")
        fmode_raw = entry.get("mode")
        if not isinstance(fpath, str) or not fpath or fpath in file_map:
            raise ReleaseError("artifact_refused", "duplicate or invalid file path in evidence")
        if not isinstance(fsha, str) or not HEX64_RE.match(fsha):
            raise ReleaseError("artifact_refused", f"invalid file sha256 in evidence for {fpath}")
        if type(fsize) is not int or fsize < 0:
            raise ReleaseError("artifact_refused", f"invalid file size_bytes in evidence for {fpath}")
        if isinstance(fmode_raw, str) and re.match(r"^0?[0-7]{3,4}$", fmode_raw):
            fmode = int(fmode_raw, 8)
        elif type(fmode_raw) is int and 0 <= fmode_raw <= 0o7777:
            fmode = fmode_raw
        else:
            raise ReleaseError("artifact_refused", f"invalid file mode in evidence for {fpath}")
        file_map[fpath] = EvidenceFileEntry(path=fpath, sha256=fsha, size_bytes=fsize, mode=fmode)

    return ReleaseEvidence(
        target_id=app.target_id,
        device_alias=ctx.spec.device.alias,
        release_id=release_id,
        created_at=created_at,
        repository=repository,
        commit=commit,
        ci_artifact_id=ci_artifact_id,
        ci_unsigned_sha256=ci_unsigned_sha256,
        build_host=build_host,
        ci_run_id=ci_run_id,
        ci_run_attempt=ci_run_attempt,
        filename=filename,
        marketing_version=marketing_version,
        build_number=build_number,
        artifact_sha256=art_sha,
        artifact_size_bytes=art_size,
        files=file_map,
    )


# ---- Strict raw-ZIP parser & generic 0..N .appex content validator ----------

@dataclass(frozen=True)
class ZipMember:
    path: str
    kind: str  # "file" | "dir"
    mode: int
    size: int
    data: bytes | None = None


def parse_and_validate_zip(
    zip_bytes: bytes,
    app: AppSpec,
    *,
    allow_signed_artifacts: bool,
) -> list[ZipMember]:
    """Inspect raw ZIP bytes directly before extraction; reject unsafe structures."""
    if len(zip_bytes) < 22 or len(zip_bytes) > MAX_ARCHIVE_BYTES:
        raise ReleaseError("archive_unsafe", "ZIP archive size is out of bounds")

    eocd = -1
    search_start = max(0, len(zip_bytes) - 22 - 65535)
    for i in range(len(zip_bytes) - 22, search_start - 1, -1):
        if zip_bytes[i : i + 4] == b"PK\x05\x06":
            comment_len = struct.unpack_from("<H", zip_bytes, i + 20)[0]
            if i + 22 + comment_len == len(zip_bytes):
                eocd = i
                break
    if eocd == -1:
        raise ReleaseError("archive_unsafe", "not a valid ZIP archive (no EOCD)")

    disk_no, cd_disk, entries_disk, total_entries, cd_size, cd_offset = struct.unpack_from(
        "<HHHHII", zip_bytes, eocd + 4
    )
    if disk_no != 0 or cd_disk != 0 or entries_disk != total_entries:
        raise ReleaseError("archive_unsafe", "multi-disk ZIP archives are not accepted")
    if total_entries == 0xFFFF or cd_offset == 0xFFFFFFFF or cd_size == 0xFFFFFFFF:
        raise ReleaseError("archive_unsafe", "ZIP64 archives are not accepted")
    if total_entries == 0 or total_entries > MAX_ARCHIVE_ENTRIES:
        raise ReleaseError("archive_unsafe", "ZIP entry count is out of bounds")
    if cd_offset + cd_size != eocd:
        raise ReleaseError("archive_unsafe", "ZIP central directory bounds do not match EOCD")

    ext_by_name = {ext.bundle_name: ext for ext in app.extensions}
    members: list[ZipMember] = []
    seen_exact: set[str] = set()
    seen_folded: set[str] = set()
    total_extracted = 0
    at = cd_offset

    for _ in range(total_entries):
        if at + 46 > eocd or zip_bytes[at : at + 4] != b"PK\x01\x02":
            raise ReleaseError("archive_unsafe", "corrupt ZIP central directory header")
        (
            made_by,
            _ver_needed,
            flags,
            method,
            _mod_time,
            _mod_date,
            crc,
            comp_size,
            uncomp_size,
            name_len,
            extra_len,
            comment_len,
            _disk_start,
            _int_attr,
            ext_attr,
            local_off,
        ) = struct.unpack_from("<HHHHHHIIIHHHHHII", zip_bytes, at + 4)

        name_start = at + 46
        name_end = name_start + name_len
        if name_end + extra_len + comment_len > eocd:
            raise ReleaseError("archive_unsafe", "ZIP central directory entry truncated")
        raw_name = zip_bytes[name_start:name_end]
        at = name_end + extra_len + comment_len

        if flags & 0x1:
            raise ReleaseError("archive_unsafe", "encrypted ZIP entries are not accepted")
        if (made_by >> 8) != 3:
            raise ReleaseError("archive_unsafe", "ZIP entry lacks Unix creator/mode metadata")

        try:
            raw_path = raw_name.decode("utf-8", "strict")
        except UnicodeDecodeError:
            raise ReleaseError("archive_unsafe", "ZIP entry path is not valid UTF-8")
        if "\x00" in raw_path or "\\" in raw_path or any(ord(c) < 32 for c in raw_path):
            raise ReleaseError("archive_unsafe", "ZIP entry path contains forbidden characters")

        unix_mode = ext_attr >> 16
        file_type = unix_mode & 0o170000
        perm_mode = unix_mode & 0o7777
        if file_type == 0o120000:
            raise ReleaseError("archive_unsafe", f"symlink member refused in archive: {raw_path}")
        if file_type == 0o100000:
            kind = "file"
        elif file_type == 0o040000:
            kind = "dir"
        else:
            raise ReleaseError("archive_unsafe", f"unsupported archive member type: {raw_path}")

        if (perm_mode & 0o7000) != 0:
            raise ReleaseError("archive_unsafe", f"setuid/setgid/sticky mode refused: {raw_path}")
        if (perm_mode & 0o022) != 0:
            raise ReleaseError("archive_unsafe", f"group/world writable mode refused: {raw_path}")

        if raw_path.startswith("/"):
            raise ReleaseError("archive_unsafe", f"absolute path refused in archive: {raw_path}")
        norm_path = raw_path[:-1] if (kind == "dir" and raw_path.endswith("/")) else raw_path
        if kind == "file" and raw_path.endswith("/"):
            raise ReleaseError("archive_unsafe", f"regular file path ends with slash: {raw_path}")
        segments = norm_path.split("/")
        if any(seg in ("", ".", "..") for seg in segments):
            raise ReleaseError("archive_unsafe", f"unsafe path segment refused: {raw_path}")
        if segments[0] != app.bundle_name:
            raise ReleaseError("archive_unsafe", f"archive entry outside {app.bundle_name}: {norm_path}")
        for seg in segments:
            if seg.startswith("._") or seg in ("__MACOSX", ".DS_Store", ".git", ".svn"):
                raise ReleaseError("archive_unsafe", f"forbidden metadata entry in archive: {norm_path}")

        if norm_path in seen_exact:
            raise ReleaseError("archive_unsafe", f"duplicate archive entry: {norm_path}")
        folded = norm_path.lower()
        if folded in seen_folded:
            raise ReleaseError("archive_unsafe", f"case-insensitive path collision in archive: {norm_path}")
        seen_exact.add(norm_path)
        seen_folded.add(folded)

        if local_off + 30 > cd_offset or zip_bytes[local_off : local_off + 4] != b"PK\x03\x04":
            raise ReleaseError("archive_unsafe", f"bad local ZIP header for {norm_path}")
        (
            _lver,
            lflags,
            lmethod,
            _lmtime,
            _lmdate,
            lcrc,
            lcomp,
            luncomp,
            lname_len,
            lextra_len,
        ) = struct.unpack_from("<HHHHHIIIHH", zip_bytes, local_off + 4)
        lname_start = local_off + 30
        lname_end = lname_start + lname_len
        if lname_end + lextra_len > cd_offset:
            raise ReleaseError("archive_unsafe", f"truncated local ZIP header for {norm_path}")
        if zip_bytes[lname_start:lname_end] != raw_name:
            raise ReleaseError("archive_unsafe", f"local header name mismatch for {norm_path}")
        if lmethod != method:
            raise ReleaseError("archive_unsafe", f"local header compression mismatch for {norm_path}")
        if (lflags & 0x8) == 0:
            if lcomp != comp_size or luncomp != uncomp_size or lcrc != crc:
                raise ReleaseError("archive_unsafe", f"local header metadata mismatch for {norm_path}")

        data_start = lname_end + lextra_len
        data_end = data_start + comp_size
        if data_end > cd_offset:
            raise ReleaseError("archive_unsafe", f"compressed payload extends past central directory for {norm_path}")

        data: bytes | None = None
        if kind == "file":
            total_extracted += uncomp_size
            if total_extracted > MAX_EXTRACTED_BYTES:
                raise ReleaseError("archive_unsafe", "archive extracted size exceeds limit")
            if uncomp_size >= COMPRESSION_RATIO_MIN_BYTES and comp_size > 0:
                if uncomp_size // comp_size > MAX_COMPRESSION_RATIO:
                    raise ReleaseError("archive_unsafe", "suspicious compression ratio (zip bomb guard)")
            payload = zip_bytes[data_start:data_end]
            if method == 0:
                data = bytes(payload)
            elif method == 8:
                try:
                    decomp = zlib.decompressobj(-zlib.MAX_WBITS)
                    data = decomp.decompress(payload, MAX_EXTRACTED_BYTES + 1) + decomp.flush()
                    if not decomp.eof:
                        raise ReleaseError("archive_unsafe", f"truncated deflate stream for {norm_path}")
                except zlib.error:
                    raise ReleaseError("archive_unsafe", f"corrupt deflate payload for {norm_path}")
            else:
                raise ReleaseError("archive_unsafe", f"unsupported ZIP compression method {method}")
            if len(data) != uncomp_size:
                raise ReleaseError("archive_unsafe", f"inflated size mismatch for {norm_path}")
            if (zlib.crc32(data) & 0xFFFFFFFF) != crc:
                raise ReleaseError("archive_unsafe", f"CRC32 mismatch for {norm_path}")
        else:
            if uncomp_size != 0 or comp_size != 0:
                raise ReleaseError("archive_unsafe", f"directory entry carries unexpected data: {norm_path}")

        _validate_bundle_member_policy(
            norm_path,
            kind,
            perm_mode,
            data,
            app=app,
            ext_by_name=ext_by_name,
            allow_signed_artifacts=allow_signed_artifacts,
        )
        members.append(ZipMember(path=norm_path, kind=kind, mode=perm_mode, size=uncomp_size, data=data))

    if at != eocd:
        raise ReleaseError("archive_unsafe", "unexpected bytes between central directory and EOCD")
    return members


def _validate_data_file_payload(path: str, mode: int, data: bytes | None) -> None:
    if (mode & 0o111) != 0:
        raise ReleaseError("nested_code_refused", f"unexpected executable file: {path}")
    if data is not None:
        for magic in FORBIDDEN_MAGIC_PREFIXES:
            if data.startswith(magic):
                raise ReleaseError("nested_code_refused", f"unexpected executable/binary content at {path}")


def _validate_extension_member(
    path: str,
    ext_parts: tuple[str, ...],
    kind: str,
    mode: int,
    data: bytes | None,
    *,
    ext: ExtensionSpec,
    allow_signed_artifacts: bool,
) -> None:
    if not ext_parts:
        if kind != "dir":
            raise ReleaseError("nested_code_refused", f"extension {ext.bundle_name} must be a directory")
        return

    if any(seg.lower() == "_codesignature" for seg in ext_parts):
        if not allow_signed_artifacts:
            raise ReleaseError("archive_unsafe", "unsigned input must not contain _CodeSignature")
        if ext_parts not in (("_CodeSignature",), ("_CodeSignature", "CodeResources")):
            raise ReleaseError("archive_unsafe", f"unexpected _CodeSignature path inside extension: {path}")
        return
    top = ext_parts[0].lower()
    if top == "plugins" or top in FORBIDDEN_TOP_DIRS_ALWAYS:
        raise ReleaseError("nested_code_refused", f"disallowed directory inside {ext.bundle_name}: {ext_parts[0]}")

    for idx, seg in enumerate(ext_parts):
        low = seg.lower()
        for suffix in FORBIDDEN_CODE_BUNDLE_SUFFIXES:
            if low.endswith(suffix):
                raise ReleaseError("nested_code_refused", f"unexpected nested code bundle inside {ext.bundle_name}: {path}")
        if low.endswith(".bundle"):
            if idx != 0 or seg not in ext.allowed_resource_bundles:
                raise ReleaseError("nested_code_refused", f"undeclared resource bundle inside {ext.bundle_name}: {path}")

    if kind == "dir":
        return

    low_name = ext_parts[-1].lower()
    if ext_parts == ("embedded.mobileprovision",):
        if not allow_signed_artifacts:
            raise ReleaseError("archive_unsafe", "unsigned extension must not contain embedded.mobileprovision")
        if (mode & 0o111) != 0:
            raise ReleaseError("archive_unsafe", "extension embedded.mobileprovision must not be executable")
        return

    if ext_parts == (ext.executable_name,):
        if (mode & 0o111) == 0:
            raise ReleaseError("archive_unsafe", f"extension executable lacks execute permission: {path}")
        return

    # Safari web extension top-level *.js allowlist
    if (
        len(ext_parts) == 1
        and low_name.endswith(".js")
        and ext.extension_point == SAFARI_WEB_EXTENSION_POINT
        and ext_parts[0] in ext.allowed_safari_js
    ):
        _validate_data_file_payload(path, mode, data)
        return

    for suffix in FORBIDDEN_FILE_SUFFIXES:
        if low_name.endswith(suffix):
            raise ReleaseError("nested_code_refused", f"forbidden file type inside {ext.bundle_name}: {path}")

    _validate_data_file_payload(path, mode, data)


def _validate_framework_member(
    path: str,
    fw_parts: tuple[str, ...],
    kind: str,
    mode: int,
    data: bytes | None,
    *,
    fw_name: str,
    allow_signed_artifacts: bool,
) -> None:
    if not fw_parts:
        if kind != "dir":
            raise ReleaseError("nested_code_refused", f"framework {fw_name} must be a directory")
        return

    if any(seg.lower() == "_codesignature" for seg in fw_parts):
        if not allow_signed_artifacts:
            raise ReleaseError("archive_unsafe", "unsigned framework must not contain _CodeSignature")
        if fw_parts not in (("_CodeSignature",), ("_CodeSignature", "CodeResources")):
            raise ReleaseError("archive_unsafe", f"unexpected _CodeSignature path inside framework: {path}")
        if kind == "file" and (mode & 0o111) != 0:
            raise ReleaseError("archive_unsafe", f"framework CodeResources must not be executable: {path}")
        return

    top = fw_parts[0].lower()
    if top == "plugins" or top in FORBIDDEN_TOP_DIRS_ALWAYS:
        raise ReleaseError("nested_code_refused", f"disallowed directory inside {fw_name}: {fw_parts[0]}")

    for seg in fw_parts:
        low = seg.lower()
        for suffix in FORBIDDEN_CODE_BUNDLE_SUFFIXES:
            if low.endswith(suffix):
                raise ReleaseError("nested_code_refused", f"unexpected nested code bundle inside {fw_name}: {path}")

    if kind == "dir":
        return

    low_name = fw_parts[-1].lower()
    for suffix in FORBIDDEN_FILE_SUFFIXES:
        if low_name.endswith(suffix):
            raise ReleaseError("nested_code_refused", f"forbidden file type inside {fw_name}: {path}")

    fw_stem = fw_name[: -len(".framework")]
    if fw_parts == (fw_stem,):
        if (mode & 0o111) == 0:
            raise ReleaseError("archive_unsafe", f"framework dylib lacks execute permission: {path}")
        return

    _validate_data_file_payload(path, mode, data)


def _validate_bundle_member_policy(
    path: str,
    kind: str,
    mode: int,
    data: bytes | None,
    *,
    app: AppSpec,
    ext_by_name: dict[str, ExtensionSpec],
    allow_signed_artifacts: bool,
) -> None:
    parts = PurePosixPath(path).parts
    if len(parts) == 1:
        if path != app.bundle_name or kind != "dir":
            raise ReleaseError("archive_unsafe", f"archive root must be {app.bundle_name} directory")
        return

    top = parts[1].lower()
    if top == "plugins":
        if not app.extensions:
            raise ReleaseError("nested_code_refused", "PlugIns directory refused when policy declares zero extensions")
        if parts[1] != "PlugIns":
            raise ReleaseError("nested_code_refused", f"unexpected PlugIns casing: {path}")
        if len(parts) == 2:
            if kind != "dir":
                raise ReleaseError("nested_code_refused", "PlugIns must be a directory")
            return
        ext_name = parts[2]
        ext = ext_by_name.get(ext_name)
        if ext is None:
            raise ReleaseError("nested_code_refused", f"undeclared extension inside PlugIns: {ext_name}")
        _validate_extension_member(
            path,
            parts[3:],
            kind,
            mode,
            data,
            ext=ext,
            allow_signed_artifacts=allow_signed_artifacts,
        )
        return

    if top == "frameworks":
        if not app.allowed_embedded_frameworks:
            raise ReleaseError(
                "nested_code_refused",
                "Frameworks directory refused when policy declares zero allowed_embedded_frameworks",
            )
        if parts[1] != "Frameworks":
            raise ReleaseError("nested_code_refused", f"unexpected Frameworks casing: {path}")
        if len(parts) == 2:
            if kind != "dir":
                raise ReleaseError("nested_code_refused", "Frameworks must be a directory")
            return
        fw_name = parts[2]
        if fw_name not in app.allowed_embedded_frameworks:
            raise ReleaseError("nested_code_refused", f"undeclared framework inside Frameworks: {fw_name}")
        _validate_framework_member(
            path,
            parts[3:],
            kind,
            mode,
            data,
            fw_name=fw_name,
            allow_signed_artifacts=allow_signed_artifacts,
        )
        return

    if any(seg.lower() == "_codesignature" for seg in parts[1:]):
        if not allow_signed_artifacts:
            raise ReleaseError("archive_unsafe", "unsigned input must not contain _CodeSignature")
        if parts[1:] not in (("_CodeSignature",), ("_CodeSignature", "CodeResources")):
            raise ReleaseError("archive_unsafe", f"unexpected _CodeSignature path: {path}")
        return

    if top in FORBIDDEN_TOP_DIRS_ALWAYS:
        raise ReleaseError("nested_code_refused", f"disallowed bundle directory inside {app.bundle_name}: {parts[1]}")

    for seg in parts[1:]:
        low = seg.lower()
        for suffix in FORBIDDEN_CODE_BUNDLE_SUFFIXES:
            if low.endswith(suffix):
                raise ReleaseError("nested_code_refused", f"unexpected nested code bundle inside {app.bundle_name}: {path}")

    if kind == "dir":
        return

    low_name = parts[-1].lower()
    if path == app.embedded_profile_path:
        if not allow_signed_artifacts:
            raise ReleaseError("archive_unsafe", "unsigned input must not contain embedded.mobileprovision")
        if (mode & 0o111) != 0:
            raise ReleaseError("archive_unsafe", "embedded.mobileprovision must not be executable")
        return

    for suffix in FORBIDDEN_FILE_SUFFIXES:
        if low_name.endswith(suffix):
            raise ReleaseError("nested_code_refused", f"forbidden file type inside {app.bundle_name}: {path}")

    if path == app.executable_path:
        if (mode & 0o111) == 0:
            raise ReleaseError("archive_unsafe", f"{app.executable_path} executable lacks execute permission")
        return

    _validate_data_file_payload(path, mode, data)


# ---- Mach-O validation & stripped-signature comparison ----------------------

@dataclass(frozen=True)
class MachOLayout:
    linkedit_cmd_offset: int
    linkedit_vmaddr: int
    linkedit_vmsize: int
    linkedit_fileoff: int
    linkedit_filesize: int
    sig_cmd_offset: int | None
    sig_dataoff: int | None
    sig_datasize: int | None
    ncmds: int
    sizeofcmds: int
    has_ios_platform: bool


def inspect_ios_arm64_macho(
    data: bytes,
    *,
    require_ios_platform: bool = True,
    expected_filetype: int = MH_EXECUTE,
) -> MachOLayout:
    """Validate thin arm64 iOS Mach-O header and load commands (MH_EXECUTE or MH_DYLIB)."""
    if len(data) < 32:
        raise ReleaseError("macho_invalid", "executable is too small to be a Mach-O binary")
    magic, cputype, cpusubtype, filetype, ncmds, sizeofcmds, _flags, _reserved = struct.unpack_from("<IIIIIIII", data, 0)
    if magic != MH_MAGIC_64:
        raise ReleaseError("macho_invalid", "executable must be a thin 64-bit little-endian Mach-O")
    if cputype != CPU_TYPE_ARM64:
        raise ReleaseError("macho_invalid", "executable must target arm64")
    if (cpusubtype & 0x00FFFFFF) != CPU_SUBTYPE_ARM64_ALL:
        raise ReleaseError("macho_invalid", "executable must use standard arm64 subtype")
    if filetype != expected_filetype:
        expected_name = "MH_DYLIB" if expected_filetype == MH_DYLIB else "MH_EXECUTE"
        raise ReleaseError("macho_invalid", f"binary must be {expected_name}")
    if sizeofcmds > len(data) - 32 or ncmds == 0:
        raise ReleaseError("macho_invalid", "Mach-O load commands exceed file bounds")

    pos = 32
    end_cmds = 32 + sizeofcmds
    linkedit: tuple[int, int, int, int, int] | None = None
    sig_cmd: tuple[int, int, int] | None = None
    has_ios_platform = False
    segments: list[tuple[str, int, int, int, int, int]] = []

    for idx in range(ncmds):
        if pos + 8 > end_cmds:
            raise ReleaseError("macho_invalid", "truncated Mach-O load command")
        cmd, cmdsize = struct.unpack_from("<II", data, pos)
        if cmdsize < 8 or pos + cmdsize > end_cmds:
            raise ReleaseError("macho_invalid", "invalid Mach-O load command size")

        if cmd == LC_SEGMENT_64:
            if cmdsize < 72:
                raise ReleaseError("macho_invalid", "truncated LC_SEGMENT_64 command")
            raw_segname = data[pos + 8 : pos + 24]
            nul = raw_segname.find(b"\x00")
            segname = raw_segname[:nul] if nul != -1 else raw_segname
            if b"\x00" in raw_segname and any(b != 0 for b in raw_segname[nul:]):
                raise ReleaseError("macho_invalid", "malformed Mach-O segment name padding")
            try:
                seg_str = segname.decode("ascii")
            except UnicodeDecodeError:
                raise ReleaseError("macho_invalid", "non-ASCII Mach-O segment name")
            vmaddr, vmsize, fileoff, filesize = struct.unpack_from("<QQQQ", data, pos + 24)
            maxprot, initprot, nsects, _sflags = struct.unpack_from("<IIII", data, pos + 56)
            if 72 + nsects * 80 != cmdsize:
                raise ReleaseError("macho_invalid", "Mach-O section count does not match segment command size")
            if fileoff > len(data) or filesize > len(data) - fileoff:
                raise ReleaseError("macho_invalid", "Mach-O segment extends past EOF")
            segments.append((seg_str, vmaddr, vmsize, fileoff, filesize, maxprot | initprot))
            if seg_str == "__LINKEDIT":
                if linkedit is not None:
                    raise ReleaseError("macho_invalid", "duplicate __LINKEDIT segment")
                if nsects != 0 or (maxprot & 4) != 0 or (initprot & 4) != 0:
                    raise ReleaseError("macho_invalid", "invalid __LINKEDIT segment attributes")
                linkedit = (pos, vmaddr, vmsize, fileoff, filesize)

        elif cmd == LC_CODE_SIGNATURE:
            if cmdsize != 16:
                raise ReleaseError("macho_invalid", "invalid LC_CODE_SIGNATURE command size")
            if sig_cmd is not None:
                raise ReleaseError("macho_invalid", "duplicate LC_CODE_SIGNATURE command")
            if idx != ncmds - 1:
                raise ReleaseError("macho_invalid", "LC_CODE_SIGNATURE must be the terminal load command")
            dataoff, datasize = struct.unpack_from("<II", data, pos + 8)
            if dataoff + datasize > len(data):
                raise ReleaseError("macho_invalid", "LC_CODE_SIGNATURE extends past EOF")
            sig_cmd = (pos, dataoff, datasize)

        elif cmd == LC_BUILD_VERSION:
            if cmdsize < 24:
                raise ReleaseError("macho_invalid", "truncated LC_BUILD_VERSION command")
            platform = struct.unpack_from("<I", data, pos + 8)[0]
            if platform in (PLATFORM_IOSSIMULATOR, PLATFORM_MACOS):
                raise ReleaseError("macho_wrong_platform", "executable targets simulator or macOS instead of iOS device")
            if platform == PLATFORM_IOS:
                has_ios_platform = True

        elif cmd == LC_VERSION_MIN_IPHONEOS:
            has_ios_platform = True

        pos += cmdsize

    if pos != end_cmds:
        raise ReleaseError("macho_invalid", "Mach-O sizeofcmds mismatch")
    if require_ios_platform and not has_ios_platform:
        raise ReleaseError("macho_wrong_platform", "executable lacks iOS device platform load command")
    if linkedit is None:
        raise ReleaseError("macho_invalid", "executable lacks __LINKEDIT segment")

    le_pos, le_vmaddr, le_vmsize, le_fileoff, le_filesize = linkedit
    if le_fileoff + le_filesize != len(data):
        raise ReleaseError("macho_invalid", "__LINKEDIT segment does not end at EOF")
    for seg_str, vmaddr, vmsize, _fo, _fs, _prot in segments:
        if seg_str == "__LINKEDIT":
            continue
        if vmsize > 0 and not (vmaddr + vmsize <= le_vmaddr or le_vmaddr + le_vmsize <= vmaddr):
            raise ReleaseError("macho_invalid", "overlapping Mach-O VM segment ranges")

    return MachOLayout(
        linkedit_cmd_offset=le_pos,
        linkedit_vmaddr=le_vmaddr,
        linkedit_vmsize=le_vmsize,
        linkedit_fileoff=le_fileoff,
        linkedit_filesize=le_filesize,
        sig_cmd_offset=sig_cmd[0] if sig_cmd else None,
        sig_dataoff=sig_cmd[1] if sig_cmd else None,
        sig_datasize=sig_cmd[2] if sig_cmd else None,
        ncmds=ncmds,
        sizeofcmds=sizeofcmds,
        has_ios_platform=has_ios_platform,
    )


def _round_up_arm64_page(size: int) -> int:
    return ((size + ARM64_PAGE_SIZE - 1) // ARM64_PAGE_SIZE) * ARM64_PAGE_SIZE


def verify_signed_executable_matches_unsigned(
    unsigned_orig: bytes,
    signed_orig: bytes,
    unsigned_stripped: bytes,
    signed_stripped: bytes,
    *,
    expected_filetype: int = MH_EXECUTE,
) -> None:
    """Prove the signed binary differs from unsigned ONLY in its code signature
    (plus Apple's proven 16 KiB __LINKEDIT.vmsize rounding when crossing a page boundary)."""
    if unsigned_stripped == signed_stripped:
        return

    u_layout = inspect_ios_arm64_macho(
        unsigned_orig,
        require_ios_platform=True,
        expected_filetype=expected_filetype,
    )
    s_layout = inspect_ios_arm64_macho(
        signed_orig,
        require_ios_platform=True,
        expected_filetype=expected_filetype,
    )
    if len(unsigned_stripped) != len(signed_stripped):
        raise ReleaseError("signed_diff_refused", "signed executable differs beyond its signature (length)")
    if u_layout.linkedit_cmd_offset != s_layout.linkedit_cmd_offset:
        raise ReleaseError("signed_diff_refused", "signed executable differs beyond its signature (layout)")

    for label, raw, layout in (("unsigned", unsigned_orig, u_layout), ("signed", signed_orig, s_layout)):
        if layout.linkedit_vmsize != _round_up_arm64_page(layout.linkedit_filesize):
            raise ReleaseError("signed_diff_refused", f"{label} __LINKEDIT.vmsize is not 16 KiB page-rounded")
        if layout.sig_dataoff is not None and layout.sig_datasize is not None:
            if layout.sig_dataoff + layout.sig_datasize != len(raw):
                raise ReleaseError("signed_diff_refused", f"{label} signature slot does not end at EOF")
            if layout.sig_datasize >= 8:
                smagic, slen = struct.unpack_from(">II", raw, layout.sig_dataoff)
                if smagic != CSMAGIC_EMBEDDED_SIGNATURE or slen > layout.sig_datasize:
                    raise ReleaseError("signed_diff_refused", f"{label} signature SuperBlob bounds invalid")

    vmsize_off = u_layout.linkedit_cmd_offset + 32
    if (
        unsigned_stripped[:vmsize_off] != signed_stripped[:vmsize_off]
        or unsigned_stripped[vmsize_off + 8 :] != signed_stripped[vmsize_off + 8 :]
    ):
        raise ReleaseError("signed_diff_refused", "signed executable differs beyond its signature")

    u_str_vm = struct.unpack_from("<Q", unsigned_stripped, vmsize_off)[0]
    s_str_vm = struct.unpack_from("<Q", signed_stripped, vmsize_off)[0]
    if u_str_vm != u_layout.linkedit_vmsize or s_str_vm != s_layout.linkedit_vmsize:
        raise ReleaseError("signed_diff_refused", "stripped __LINKEDIT.vmsize does not match retained rounding")


# ---- Info.plist validation (outer app + extensions) -------------------------

def validate_outer_info_plist(
    plist_bytes: bytes,
    app: AppSpec,
    expected_version: str,
    expected_build: str,
    expected_commit: str,
) -> dict[str, Any]:
    info = safe_loads_plist(
        plist_bytes,
        err_code="info_plist_invalid",
        label=f"{app.bundle_name}/Info.plist",
    )
    if not isinstance(info, dict):
        raise ReleaseError("info_plist_invalid", f"{app.bundle_name}/Info.plist must be a dictionary")
    if "NSExtension" in info:
        raise ReleaseError("nested_code_refused", "outer app Info.plist must not declare NSExtension")
    if info.get("CFBundleIdentifier") != app.bundle_id:
        raise ReleaseError("info_plist_mismatch", "outer Info.plist CFBundleIdentifier mismatch")
    if info.get("CFBundleExecutable") != app.executable_name:
        raise ReleaseError("info_plist_mismatch", "outer Info.plist CFBundleExecutable mismatch")
    if info.get("CFBundlePackageType") != "APPL":
        raise ReleaseError("info_plist_mismatch", "outer Info.plist CFBundlePackageType must be APPL")
    if info.get("CFBundleShortVersionString") != expected_version:
        raise ReleaseError("info_plist_mismatch", "outer Info.plist CFBundleShortVersionString mismatch")
    if info.get("CFBundleVersion") != expected_build:
        raise ReleaseError("info_plist_mismatch", "outer Info.plist CFBundleVersion mismatch")
    if info.get(app.commit_plist_key) != expected_commit:
        raise ReleaseError("info_plist_mismatch", f"outer Info.plist {app.commit_plist_key} mismatch")
    for k, want in app.extra_required_plist_values.items():
        if info.get(k) != want:
            raise ReleaseError("info_plist_mismatch", f"outer Info.plist {k} mismatch")

    platforms = info.get("CFBundleSupportedPlatforms")
    if platforms is not None and platforms != ["iPhoneOS"]:
        raise ReleaseError("info_plist_wrong_platform", "outer Info.plist CFBundleSupportedPlatforms must be ['iPhoneOS']")
    dt_platform = info.get("DTPlatformName")
    if dt_platform is not None and dt_platform != "iphoneos":
        raise ReleaseError("info_plist_wrong_platform", "outer Info.plist DTPlatformName must be iphoneos")
    return info


def validate_extension_info_plist(
    plist_bytes: bytes,
    ext: ExtensionSpec,
    expected_build: str,
) -> dict[str, Any]:
    info = safe_loads_plist(
        plist_bytes,
        err_code="info_plist_invalid",
        label=f"{ext.bundle_name}/Info.plist",
    )
    if not isinstance(info, dict):
        raise ReleaseError("info_plist_invalid", f"{ext.bundle_name}/Info.plist must be a dictionary")
    if info.get("CFBundleIdentifier") != ext.bundle_id:
        raise ReleaseError("info_plist_mismatch", f"{ext.bundle_name} CFBundleIdentifier mismatch")
    if info.get("CFBundleExecutable") != ext.executable_name:
        raise ReleaseError("info_plist_mismatch", f"{ext.bundle_name} CFBundleExecutable mismatch")
    if info.get("CFBundlePackageType") != "XPC!":
        raise ReleaseError("info_plist_mismatch", f"{ext.bundle_name} CFBundlePackageType must be XPC!")
    if info.get("CFBundleVersion") != expected_build:
        raise ReleaseError("info_plist_mismatch", f"{ext.bundle_name} CFBundleVersion mismatch")
    ns_ext = info.get("NSExtension")
    if not isinstance(ns_ext, dict) or ns_ext.get("NSExtensionPointIdentifier") != ext.extension_point:
        raise ReleaseError("info_plist_mismatch", f"{ext.bundle_name} NSExtensionPointIdentifier mismatch")
    return info


def validate_framework_info_plist(
    plist_bytes: bytes,
    fw_name: str,
) -> dict[str, Any]:
    fw_stem = fw_name[: -len(".framework")]
    info = safe_loads_plist(
        plist_bytes,
        err_code="info_plist_invalid",
        label=f"Frameworks/{fw_name}/Info.plist",
    )
    if not isinstance(info, dict):
        raise ReleaseError("info_plist_invalid", f"Frameworks/{fw_name}/Info.plist must be a dictionary")
    if "NSExtension" in info:
        raise ReleaseError("nested_code_refused", f"embedded framework {fw_name} Info.plist must not declare NSExtension")
    if info.get("CFBundlePackageType") != "FMWK":
        raise ReleaseError("info_plist_mismatch", f"embedded framework {fw_name} CFBundlePackageType must be FMWK")
    if info.get("CFBundleExecutable") != fw_stem:
        raise ReleaseError("info_plist_mismatch", f"embedded framework {fw_name} CFBundleExecutable mismatch")
    bundle_id = info.get("CFBundleIdentifier")
    if (
        not isinstance(bundle_id, str)
        or len(bundle_id) > 255
        or not FRAMEWORK_BUNDLE_ID_RE.match(bundle_id)
    ):
        raise ReleaseError("info_plist_mismatch", f"embedded framework {fw_name} CFBundleIdentifier is missing or invalid")
    platforms = info.get("CFBundleSupportedPlatforms")
    if platforms is not None and platforms != ["iPhoneOS"]:
        raise ReleaseError(
            "info_plist_wrong_platform",
            f"embedded framework {fw_name} CFBundleSupportedPlatforms must be ['iPhoneOS']",
        )
    dt_platform = info.get("DTPlatformName")
    if dt_platform is not None and dt_platform != "iphoneos":
        raise ReleaseError(
            "info_plist_wrong_platform",
            f"embedded framework {fw_name} DTPlatformName must be iphoneos",
        )
    return info


# ---- Extracted tree inspection (lstat, never follow symlinks) ---------------

def walk_extracted_tree(bundle_dir: Path) -> dict[str, tuple[int, str]]:
    """Return {rel_posix_path: (mode, sha256)} for every regular file; refuse symlinks/specials."""
    base = bundle_dir.parent
    files: dict[str, tuple[int, str]] = {}

    def walk(cur: Path) -> None:
        st = os.lstat(cur)
        if stat.S_ISLNK(st.st_mode):
            raise ReleaseError("symlink_rejected", f"symlink found in extracted bundle: {cur.name}")
        rel = cur.relative_to(base).as_posix()
        mode = st.st_mode & 0o7777
        if (mode & 0o7000) != 0 or (mode & 0o022) != 0:
            raise ReleaseError("unsafe_permissions", f"unsafe mode in extracted bundle: {rel}")
        if stat.S_ISDIR(st.st_mode):
            for name in sorted(os.listdir(cur)):
                walk(cur / name)
            return
        if not stat.S_ISREG(st.st_mode):
            raise ReleaseError("unsafe_file", f"special file found in extracted bundle: {rel}")
        raw = cur.read_bytes()
        files[rel] = (mode, hashlib.sha256(raw).hexdigest())

    walk(bundle_dir)
    return files


# ---- Device devicectl JSON checks & in-place install ------------------------

@dataclass(frozen=True)
class MatchedDevice:
    target_id: str  # CoreDevice UUID passed to devicectl --device, never printed
    device_name: str


@dataclass(frozen=True)
class InstalledAppInfo:
    bundle_id: str
    version: str
    build_number: str


def _parse_devicectl_json(json_path: Path, operation: str) -> dict[str, Any]:
    if not json_path.is_file():
        raise ReleaseError("devicectl_failed", f"devicectl produced no JSON output for {operation}")
    try:
        payload = json.loads(json_path.read_text(encoding="utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise ReleaseError("devicectl_failed", f"devicectl returned malformed JSON for {operation}")
    if not isinstance(payload, dict):
        raise ReleaseError("devicectl_failed", f"devicectl JSON root is not an object for {operation}")
    info = payload.get("info")
    if not isinstance(info, dict) or info.get("outcome") != "success":
        raise ReleaseError("devicectl_failed", f"devicectl {operation} did not succeed")
    result = payload.get("result")
    if not isinstance(result, dict):
        raise ReleaseError("devicectl_failed", f"devicectl {operation} returned no result object")
    return result


def discover_target_device(
    device_pin: DevicePin,
    ctx: RuntimeConfig,
    tmpdir: Path,
    redactor: Redactor,
) -> MatchedDevice:
    out_json = tmpdir / f"devices-{os.urandom(4).hex()}.json"
    try:
        res = run_tool(
            [
                str(ctx.xcrun_bin),
                "devicectl",
                "list",
                "devices",
                "--json-output",
                str(out_json),
                "--omit-deprecated-fields-in-json",
                "--quiet",
            ],
            ctx,
            tmpdir,
            timeout=ctx.quick_timeout_seconds,
        )
    except ReleaseError as exc:
        if exc.code == "tool_timeout":
            raise ReleaseError("devicectl_list_failed", "devicectl list devices timed out")
        raise
    if res.returncode != 0:
        raise ReleaseError("devicectl_list_failed", "devicectl list devices failed")
    try:
        result = _parse_devicectl_json(out_json, "list devices")
    except ReleaseError as exc:
        raise ReleaseError("devicectl_list_failed", exc.message)
    devices = result.get("devices")
    if not isinstance(devices, list):
        raise ReleaseError("devicectl_list_failed", "devicectl list devices returned invalid devices list")

    udid_matches: list[dict[str, Any]] = []
    name_matches: list[dict[str, Any]] = []
    core_id_matches: list[dict[str, Any]] = []

    for dev in devices:
        if not isinstance(dev, dict):
            continue
        props = dev.get("properties")
        if not isinstance(props, dict):
            continue
        hw = props.get("hardware")
        st = props.get("state")
        ident = dev.get("identifier")
        udid = hw.get("udid") if isinstance(hw, dict) else None
        name = st.get("name") if isinstance(st, dict) else None
        if isinstance(ident, str):
            redactor.register(ident)
        if isinstance(udid, str):
            redactor.register(udid)
        if udid == device_pin.udid:
            udid_matches.append(dev)
        if isinstance(name, str) and name.lower() == device_pin.device_name.lower():
            name_matches.append(dev)
        if ident == device_pin.core_device_identifier:
            core_id_matches.append(dev)

    if len(udid_matches) == 0:
        raise ReleaseError("device_not_found", "pinned iOS device is not present in devicectl device list")
    if len(udid_matches) > 1:
        raise ReleaseError("device_ambiguous", "multiple devices match pinned device ID")
    if len(name_matches) > 1:
        raise ReleaseError("device_ambiguous", "multiple devices match configured device name; refusing ambiguity")
    if len(core_id_matches) != 1:
        raise ReleaseError("device_ambiguous", "pinned CoreDevice identifier did not uniquely match target device")

    dev = udid_matches[0]
    props = dev.get("properties") or {}
    hw = props.get("hardware") or {}
    st = props.get("state") or {}
    conn = props.get("connection") or {}

    if dev.get("identifier") != device_pin.core_device_identifier:
        raise ReleaseError("device_mismatch", "pinned CoreDevice identifier does not match target device")
    if st.get("name") != device_pin.device_name:
        raise ReleaseError("device_mismatch", "pinned device ID does not match expected device name")
    if st.get("bootState") != "booted":
        raise ReleaseError("device_unavailable", "target device is not booted")
    dev_mode = st.get("developerModeStatus")
    if dev_mode is not None:
        enabled = dev_mode.get("enabled") if isinstance(dev_mode, dict) else None
        if not isinstance(enabled, dict) or enabled.get("mode") != 1:
            raise ReleaseError("device_unavailable", "target device Developer Mode is not enabled")

    if hw.get("udid") != device_pin.udid:
        raise ReleaseError("device_mismatch", "pinned device UDID does not match target device")
    if hw.get("fidelity") != "physical":
        raise ReleaseError("device_mismatch", "pinned device fidelity is not physical")
    if hw.get("osPlatform") != "iOS":
        raise ReleaseError("device_mismatch", "pinned device osPlatform is not iOS")
    if "reality" in hw and hw.get("reality") != "physical":
        raise ReleaseError("device_mismatch", "pinned device has conflicting reality")
    if "platform" in hw and hw.get("platform") != "iOS":
        raise ReleaseError("device_mismatch", "pinned device has conflicting platform")

    if conn.get("pairingState") != "paired":
        raise ReleaseError("device_unpaired", "target device is not paired; refusing to pair or prompt")
    conn_state = conn.get("state")
    if conn_state is None and "tunnelState" in conn:
        conn_state = conn.get("tunnelState")
    if conn_state is not None and conn_state not in ("connected", "available", "disconnected", "connecting"):
        raise ReleaseError("device_unavailable", "target device connection state is not usable")

    target_id = device_pin.core_device_identifier
    redactor.register(target_id)
    return MatchedDevice(target_id=target_id, device_name=device_pin.device_name)


def read_installed_app_on_device(
    device: MatchedDevice,
    bundle_id: str,
    ctx: RuntimeConfig,
    tmpdir: Path,
    *,
    phase: str,
    allow_not_installed: bool = False,
    redactor: Redactor | None = None,
) -> InstalledAppInfo | None:
    is_post = phase == "after"
    out_json = tmpdir / f"apps-{phase}-{os.urandom(4).hex()}.json"
    try:
        res = run_tool(
            [
                str(ctx.xcrun_bin),
                "devicectl",
                "device",
                "info",
                "apps",
                "--device",
                device.target_id,
                "--bundle-id",
                bundle_id,
                "--json-output",
                str(out_json),
                "--omit-deprecated-fields-in-json",
                "--quiet",
            ],
            ctx,
            tmpdir,
            timeout=ctx.quick_timeout_seconds,
        )
    except ReleaseError as exc:
        if exc.code == "tool_timeout":
            raise ReleaseError(
                "post_install_verification_failed" if is_post else "devicectl_info_failed",
                f"timed out reading installed app state on target device ({phase})",
            )
        raise
    if res.returncode != 0:
        raise ReleaseError(
            "post_install_verification_failed" if is_post else "devicectl_info_failed",
            f"failed to read installed app state on target device ({phase})",
        )
    try:
        result = _parse_devicectl_json(out_json, f"device info apps ({phase})")
    except ReleaseError as exc:
        if is_post:
            raise ReleaseError("post_install_verification_failed", exc.message)
        raise ReleaseError("devicectl_info_failed", exc.message)

    resp_device_id = result.get("deviceIdentifier")
    if isinstance(resp_device_id, str) and redactor is not None:
        redactor.register(resp_device_id)
    if resp_device_id != device.target_id:
        raise ReleaseError(
            "post_install_verification_failed" if is_post else "device_mismatch",
            f"devicectl apps response deviceIdentifier does not match pinned device ({phase})",
        )
    matching_bid = result.get("matchingBundleIdentifier")
    if matching_bid is not None and matching_bid != bundle_id:
        raise ReleaseError(
            "post_install_verification_failed" if is_post else "installed_app_ambiguous",
            f"devicectl apps response matchingBundleIdentifier mismatch ({phase})",
        )

    apps = result.get("apps")
    if not isinstance(apps, list):
        raise ReleaseError(
            "post_install_verification_failed" if is_post else "devicectl_info_failed",
            f"devicectl returned invalid apps list ({phase})",
        )

    matches = [a for a in apps if isinstance(a, dict) and a.get("bundleIdentifier") == bundle_id]
    unexpected = [a for a in apps if not isinstance(a, dict) or a.get("bundleIdentifier") != bundle_id]
    if unexpected:
        raise ReleaseError(
            "post_install_verification_failed" if is_post else "installed_app_ambiguous",
            f"devicectl returned unexpected app entries ({phase})",
        )
    if len(matches) == 0:
        if allow_not_installed and not is_post:
            return None
        raise ReleaseError(
            "post_install_verification_failed" if is_post else "app_not_installed",
            f"{bundle_id} is not installed on target device ({phase})",
        )
    if len(matches) > 1:
        raise ReleaseError(
            "post_install_verification_failed" if is_post else "installed_app_ambiguous",
            f"multiple entries for {bundle_id} on target device ({phase})",
        )

    entry = matches[0]
    if entry.get("builtByDeveloper") is not True:
        raise ReleaseError(
            "post_install_verification_failed" if is_post else "installed_app_invalid",
            f"installed {bundle_id} on target device does not report builtByDeveloper=true ({phase})",
        )
    ver = entry.get("version")
    build = entry.get("bundleVersion")
    parse_marketing_version(ver)
    parse_build_number(build)
    return InstalledAppInfo(bundle_id=bundle_id, version=ver, build_number=build)


def install_app_in_place_on_device(
    device: MatchedDevice,
    verified_app: Path,
    ctx: RuntimeConfig,
    tmpdir: Path,
) -> None:
    """In-place install only; never uninstalls, never launches, never alters settings."""
    out_json = tmpdir / f"install-{os.urandom(4).hex()}.json"
    res = run_tool(
        [
            str(ctx.xcrun_bin),
            "devicectl",
            "device",
            "install",
            "app",
            "--device",
            device.target_id,
            "--json-output",
            str(out_json),
            "--omit-deprecated-fields-in-json",
            "--quiet",
            str(verified_app),
        ],
        ctx,
        tmpdir,
        timeout=TOOL_TIMEOUT_INSTALL,
    )
    if res.returncode != 0:
        raise ReleaseError("device_install_failed", "devicectl device install app failed on target device")
    _parse_devicectl_json(out_json, "device install app")


# ---- Inside-out signing & strict post-signing verification ------------------

def _sign_single_target(
    *,
    target_path: Path,
    target_mat: TargetSigningMaterial,
    identity_sha1: str,
    xcent_stage_name: str,
    ctx: RuntimeConfig,
    stage: Path,
) -> None:
    atomic_write_private(target_path / "embedded.mobileprovision", target_mat.profile_bytes)
    os.chmod(target_path / "embedded.mobileprovision", 0o644)
    staged_xcent = stage / xcent_stage_name
    atomic_write_private(staged_xcent, target_mat.xcent_bytes)

    sign_res = run_tool(
        [
            str(ctx.codesign_bin),
            "--force",
            "--sign",
            identity_sha1,
            "--keychain",
            str(ctx.login_keychain),
            "--entitlements",
            str(staged_xcent),
            "--timestamp=none",
            "--generate-entitlement-der",
            str(target_path),
        ],
        ctx,
        stage,
        timeout=TOOL_TIMEOUT_SIGN,
    )
    if sign_res.returncode != 0:
        if _is_keychain_interaction_refused(sign_res.stdout, sign_res.stderr):
            raise ReleaseError(
                "keychain_locked",
                "non-interactive login keychain access refused during codesign",
            )
        raise ReleaseError("codesign_failed", f"codesign failed on {target_path.name}")


def _sign_single_framework(
    *,
    target_path: Path,
    identity_sha1: str,
    ctx: RuntimeConfig,
    stage: Path,
) -> None:
    """Sign an embedded .framework bundle inside-out WITHOUT entitlements or provisioning profile."""
    sign_res = run_tool(
        [
            str(ctx.codesign_bin),
            "--force",
            "--sign",
            identity_sha1,
            "--keychain",
            str(ctx.login_keychain),
            "--timestamp=none",
            "--generate-entitlement-der",
            str(target_path),
        ],
        ctx,
        stage,
        timeout=TOOL_TIMEOUT_SIGN,
    )
    if sign_res.returncode != 0:
        if _is_keychain_interaction_refused(sign_res.stdout, sign_res.stderr):
            raise ReleaseError(
                "keychain_locked",
                "non-interactive login keychain access refused during codesign",
            )
        raise ReleaseError("codesign_failed", f"codesign failed on {target_path.name}")


def _verify_single_signed_framework(
    *,
    unsigned_fw_dir: Path,
    verified_fw_dir: Path,
    fw_name: str,
    ctx: RuntimeConfig,
    stage: Path,
    redactor: Redactor,
    strip_prefix: str,
) -> None:
    fw_stem = fw_name[: -len(".framework")]
    fw_info = validate_framework_info_plist((verified_fw_dir / "Info.plist").read_bytes(), fw_name)
    fw_bundle_id = fw_info["CFBundleIdentifier"]

    v_res = run_tool(
        [
            str(ctx.codesign_bin),
            "--verify",
            "--strict",
            "--verbose=2",
            "--test-requirement",
            f"={apple_development_requirement(ctx.spec.team_id, fw_bundle_id)}",
            str(verified_fw_dir),
        ],
        ctx,
        stage,
    )
    if v_res.returncode != 0:
        raise ReleaseError(
            "signature_verify_failed",
            f"codesign strict verification failed on {verified_fw_dir.name}",
        )

    d_res = run_tool([str(ctx.codesign_bin), "-dvv", str(verified_fw_dir)], ctx, stage)
    if d_res.returncode != 0:
        raise ReleaseError("signature_inspect_failed", f"codesign -dvv failed on {verified_fw_dir.name}")
    details = (d_res.stderr + d_res.stdout).decode("utf-8", "replace")
    authorities: list[str] = []
    identifier = ""
    team = ""
    sig_kind = ""
    for line in details.splitlines():
        if line.startswith("Authority="):
            auth = line[len("Authority=") :].strip()
            redactor.register(auth)
            authorities.append(auth)
        elif line.startswith("Identifier="):
            identifier = line[len("Identifier=") :].strip()
        elif line.startswith("TeamIdentifier="):
            team = line[len("TeamIdentifier=") :].strip()
        elif line.startswith("Signature="):
            sig_kind = line[len("Signature=") :].strip()
    if sig_kind.lower() == "adhoc":
        raise ReleaseError("signature_refused", "ad-hoc signatures are forbidden")
    if identifier != fw_bundle_id:
        raise ReleaseError("signature_refused", f"signed framework identifier mismatch on {verified_fw_dir.name}")
    if team != ctx.spec.team_id:
        raise ReleaseError("signature_refused", f"signed framework TeamIdentifier mismatch on {verified_fw_dir.name}")
    if (
        len(authorities) < 3
        or not authorities[0].startswith(ALLOWED_IDENTITY_PREFIX)
        or "Apple Worldwide Developer Relations" not in authorities[1]
        or authorities[-1] != "Apple Root CA"
    ):
        raise ReleaseError(
            "signature_refused",
            f"signed framework {verified_fw_dir.name} does not chain to Apple Development / WWDR / Apple Root CA",
        )

    if (verified_fw_dir / "embedded.mobileprovision").exists():
        raise ReleaseError(
            "archive_unsafe",
            f"signed framework {verified_fw_dir.name} must not contain embedded.mobileprovision",
        )

    u_dylib = unsigned_fw_dir / fw_stem
    s_dylib = verified_fw_dir / fw_stem
    u_orig = u_dylib.read_bytes()
    s_orig = s_dylib.read_bytes()
    inspect_ios_arm64_macho(s_orig, require_ios_platform=True, expected_filetype=MH_DYLIB)

    u_strip_path = stage / f"{strip_prefix}-unsigned-strip"
    s_strip_path = stage / f"{strip_prefix}-signed-strip"
    atomic_write_private(u_strip_path, u_orig)
    atomic_write_private(s_strip_path, s_orig)
    for label, p in (("unsigned", u_strip_path), ("signed", s_strip_path)):
        r = run_tool([str(ctx.codesign_bin), "--remove-signature", str(p)], ctx, stage)
        if r.returncode != 0:
            raise ReleaseError(
                "signature_strip_failed",
                f"codesign --remove-signature failed on {label} framework dylib {fw_stem}",
            )
    verify_signed_executable_matches_unsigned(
        u_orig,
        s_orig,
        u_strip_path.read_bytes(),
        s_strip_path.read_bytes(),
        expected_filetype=MH_DYLIB,
    )


def _verify_single_signed_target(
    *,
    unsigned_target_dir: Path,
    verified_target_dir: Path,
    executable_name: str,
    target_mat: TargetSigningMaterial,
    required_app_groups: tuple[str, ...],
    required_keychain_access_groups: tuple[str, ...],
    requires_autofill_credential_provider: bool,
    required_associated_domains: tuple[str, ...] = (),
    deep: bool,
    device_pin: DevicePin,
    ctx: RuntimeConfig,
    stage: Path,
    redactor: Redactor,
    strip_prefix: str,
) -> None:
    verify_cmd = [
        str(ctx.codesign_bin),
        "--verify",
        "--strict",
    ]
    if deep:
        verify_cmd.append("--deep")
    verify_cmd.extend([
        "--verbose=2",
        "--test-requirement",
        f"={apple_development_requirement(ctx.spec.team_id, target_mat.bundle_id)}",
        str(verified_target_dir),
    ])
    v_res = run_tool(verify_cmd, ctx, stage)
    if v_res.returncode != 0:
        raise ReleaseError(
            "signature_verify_failed",
            f"codesign strict verification failed on {verified_target_dir.name}",
        )

    d_res = run_tool([str(ctx.codesign_bin), "-dvv", str(verified_target_dir)], ctx, stage)
    if d_res.returncode != 0:
        raise ReleaseError("signature_inspect_failed", f"codesign -dvv failed on {verified_target_dir.name}")
    details = (d_res.stderr + d_res.stdout).decode("utf-8", "replace")
    authorities: list[str] = []
    identifier = ""
    team = ""
    sig_kind = ""
    for line in details.splitlines():
        if line.startswith("Authority="):
            auth = line[len("Authority=") :].strip()
            redactor.register(auth)
            authorities.append(auth)
        elif line.startswith("Identifier="):
            identifier = line[len("Identifier=") :].strip()
        elif line.startswith("TeamIdentifier="):
            team = line[len("TeamIdentifier=") :].strip()
        elif line.startswith("Signature="):
            sig_kind = line[len("Signature=") :].strip()
    if sig_kind.lower() == "adhoc":
        raise ReleaseError("signature_refused", "ad-hoc signatures are forbidden")
    if identifier != target_mat.bundle_id:
        raise ReleaseError("signature_refused", f"signed bundle identifier mismatch on {verified_target_dir.name}")
    if team != ctx.spec.team_id:
        raise ReleaseError("signature_refused", f"signed bundle TeamIdentifier mismatch on {verified_target_dir.name}")
    if (
        len(authorities) < 3
        or not authorities[0].startswith(ALLOWED_IDENTITY_PREFIX)
        or "Apple Worldwide Developer Relations" not in authorities[1]
        or authorities[-1] != "Apple Root CA"
    ):
        raise ReleaseError(
            "signature_refused",
            f"signed bundle {verified_target_dir.name} does not chain to Apple Development / WWDR / Apple Root CA",
        )

    e_res = run_tool(
        [str(ctx.codesign_bin), "-d", "--entitlements", "-", "--xml", str(verified_target_dir)],
        ctx,
        stage,
    )
    if e_res.returncode != 0 or not e_res.stdout:
        raise ReleaseError(
            "entitlements_verify_failed",
            f"failed to extract entitlements from signed {verified_target_dir.name}",
        )
    xml_start = e_res.stdout.find(b"<?xml")
    if xml_start == -1:
        raise ReleaseError(
            "entitlements_verify_failed",
            f"signed {verified_target_dir.name} produced no XML entitlements plist",
        )
    signed_ent_raw = safe_loads_plist(
        e_res.stdout[xml_start:],
        err_code="entitlements_verify_failed",
        label=f"signed {verified_target_dir.name} entitlements",
    )
    signed_ent = validate_target_entitlements(
        signed_ent_raw,
        team_id=ctx.spec.team_id,
        bundle_id=target_mat.bundle_id,
        required_app_groups=required_app_groups,
        required_keychain_access_groups=required_keychain_access_groups,
        requires_autofill_credential_provider=requires_autofill_credential_provider,
        required_associated_domains=required_associated_domains,
        source=f"signed {verified_target_dir.name}",
    )
    if signed_ent != target_mat.xcent_entitlements:
        raise ReleaseError(
            "entitlements_mismatch",
            f"signed {verified_target_dir.name} entitlements differ from verified local xcent",
        )

    embedded_path = verified_target_dir / "embedded.mobileprovision"
    if not embedded_path.is_file() or os.path.islink(embedded_path):
        raise ReleaseError(
            "profile_missing_post_sign",
            f"signed {verified_target_dir.name} lacks embedded.mobileprovision",
        )
    embedded_bytes = embedded_path.read_bytes()
    if embedded_bytes != target_mat.profile_bytes:
        raise ReleaseError(
            "profile_mismatch_post_sign",
            f"{verified_target_dir.name} embedded.mobileprovision differs from verified local profile",
        )
    decode_and_validate_profile(
        embedded_bytes,
        device_pin,
        signed_ent,
        bundle_id=target_mat.bundle_id,
        required_app_groups=required_app_groups,
        required_keychain_access_groups=required_keychain_access_groups,
        requires_autofill_credential_provider=requires_autofill_credential_provider,
        required_associated_domains=required_associated_domains,
        ctx=ctx,
        tmpdir=stage,
        redactor=redactor,
    )

    u_exe = unsigned_target_dir / executable_name
    s_exe = verified_target_dir / executable_name
    u_orig = u_exe.read_bytes()
    s_orig = s_exe.read_bytes()
    inspect_ios_arm64_macho(s_orig, require_ios_platform=True)

    u_strip_path = stage / f"{strip_prefix}-unsigned-strip"
    s_strip_path = stage / f"{strip_prefix}-signed-strip"
    atomic_write_private(u_strip_path, u_orig)
    atomic_write_private(s_strip_path, s_orig)
    for label, p in (("unsigned", u_strip_path), ("signed", s_strip_path)):
        r = run_tool([str(ctx.codesign_bin), "--remove-signature", str(p)], ctx, stage)
        if r.returncode != 0:
            raise ReleaseError(
                "signature_strip_failed",
                f"codesign --remove-signature failed on {label} executable {executable_name}",
            )
    verify_signed_executable_matches_unsigned(u_orig, s_orig, u_strip_path.read_bytes(), s_strip_path.read_bytes())


def sign_and_verify_bundle(
    unsigned_zip: Path,
    evidence: ReleaseEvidence,
    material: SigningMaterial,
    ctx: RuntimeConfig,
    stage: Path,
    redactor: Redactor,
    *,
    present_frameworks: tuple[str, ...] = (),
) -> tuple[Path, Path, str]:
    """Extract, sign inside-out (.framework -> .appex -> .app), package, re-extract, and strictly verify."""
    app = ctx.spec.app
    unsigned_dir = stage / "unsigned"
    signing_dir = stage / "signing"
    verified_dir = stage / "verified"
    for d in (unsigned_dir, signing_dir, verified_dir):
        d.mkdir(mode=0o700)

    ex_res = run_tool(
        [str(ctx.ditto_bin), "-x", "-k", "--norsrc", "--noextattr", "--noacl", str(unsigned_zip), str(unsigned_dir)],
        ctx,
        stage,
    )
    if ex_res.returncode != 0:
        raise ReleaseError("extract_failed", f"failed to extract unsigned {app.bundle_name} archive")
    unsigned_app = unsigned_dir / app.bundle_name
    if not unsigned_app.is_dir() or os.path.islink(unsigned_app):
        raise ReleaseError("extract_failed", f"extracted unsigned archive lacks {app.bundle_name} directory")

    extracted_unsigned = walk_extracted_tree(unsigned_app)
    if set(extracted_unsigned.keys()) != set(evidence.files.keys()):
        raise ReleaseError("extract_mismatch", "extracted unsigned tree does not match release evidence file list")
    for rel, (mode, digest) in extracted_unsigned.items():
        ev_file = evidence.files[rel]
        if digest != ev_file.sha256 or mode != ev_file.mode:
            raise ReleaseError("extract_mismatch", f"extracted unsigned file differs from evidence: {rel}")

    signing_app = signing_dir / app.bundle_name
    cp_res = run_tool(
        [str(ctx.ditto_bin), "--norsrc", "--noextattr", "--noacl", str(unsigned_app), str(signing_app)],
        ctx,
        stage,
    )
    if cp_res.returncode != 0:
        raise ReleaseError("stage_failed", f"failed to copy {app.bundle_name} into signing staging")

    # Inside-out signing: sign every present allowlisted .framework first (no entitlements),
    # then every declared .appex, then the outer .app last.
    frameworks_dir = signing_app / "Frameworks"
    if frameworks_dir.exists():
        if os.path.islink(frameworks_dir) or not frameworks_dir.is_dir():
            raise ReleaseError("stage_failed", "Frameworks path in signing tree must be a real directory")
        actual_fw_entries = sorted(os.listdir(frameworks_dir))
        if actual_fw_entries != sorted(present_frameworks):
            raise ReleaseError("stage_failed", "Frameworks directory contents disagree with verified archive")
    elif present_frameworks:
        raise ReleaseError("stage_failed", "expected Frameworks directory missing in signing tree")

    for fw_name in sorted(present_frameworks):
        fw_dir = frameworks_dir / fw_name
        if not fw_dir.is_dir() or os.path.islink(fw_dir):
            raise ReleaseError("stage_failed", f"missing allowlisted framework {fw_name} in signing tree")
        _sign_single_framework(
            target_path=fw_dir,
            identity_sha1=material.identity_sha1,
            ctx=ctx,
            stage=stage,
        )

    for idx, ext in enumerate(sorted(app.extensions, key=lambda e: e.bundle_name)):
        ext_dir = signing_app / "PlugIns" / ext.bundle_name
        if not ext_dir.is_dir() or os.path.islink(ext_dir):
            raise ReleaseError("stage_failed", f"missing declared extension {ext.bundle_name} in signing tree")
        _sign_single_target(
            target_path=ext_dir,
            target_mat=material.extensions[ext.bundle_name],
            identity_sha1=material.identity_sha1,
            xcent_stage_name=f"ext-{idx}.xcent",
            ctx=ctx,
            stage=stage,
        )

    # Sign the outer .app last.
    _sign_single_target(
        target_path=signing_app,
        target_mat=material.app,
        identity_sha1=material.identity_sha1,
        xcent_stage_name="app.xcent",
        ctx=ctx,
        stage=stage,
    )

    # Package signed .app into ZIP
    signed_zip = stage / f"{app.target_id}-{evidence.marketing_version}-b{evidence.build_number}-{evidence.commit[:8]}-signed.zip"
    zip_res = run_tool(
        [
            str(ctx.ditto_bin),
            "-c",
            "-k",
            "--keepParent",
            "--norsrc",
            "--noextattr",
            "--noacl",
            str(signing_app),
            str(signed_zip),
        ],
        ctx,
        stage,
        timeout=TOOL_TIMEOUT_SIGN,
    )
    if zip_res.returncode != 0 or not signed_zip.is_file():
        raise ReleaseError("package_failed", f"failed to package signed {app.bundle_name} archive")
    signed_zip_bytes = signed_zip.read_bytes()
    signed_zip_sha256 = hashlib.sha256(signed_zip_bytes).hexdigest()

    parse_and_validate_zip(signed_zip_bytes, app, allow_signed_artifacts=True)

    reex_res = run_tool(
        [str(ctx.ditto_bin), "-x", "-k", "--norsrc", "--noextattr", "--noacl", str(signed_zip), str(verified_dir)],
        ctx,
        stage,
    )
    if reex_res.returncode != 0:
        raise ReleaseError("verify_extract_failed", "failed to re-extract signed archive for verification")
    verified_app = verified_dir / app.bundle_name
    if not verified_app.is_dir() or os.path.islink(verified_app):
        raise ReleaseError("verify_extract_failed", f"re-extracted signed archive lacks {app.bundle_name}")

    # Post-sign verification of every present .framework, every .appex, AND outer .app
    for idx, fw_name in enumerate(sorted(present_frameworks)):
        u_fw = unsigned_app / "Frameworks" / fw_name
        v_fw = verified_app / "Frameworks" / fw_name
        _verify_single_signed_framework(
            unsigned_fw_dir=u_fw,
            verified_fw_dir=v_fw,
            fw_name=fw_name,
            ctx=ctx,
            stage=stage,
            redactor=redactor,
            strip_prefix=f"fw-{idx}",
        )

    for idx, ext in enumerate(sorted(app.extensions, key=lambda e: e.bundle_name)):
        u_ext = unsigned_app / "PlugIns" / ext.bundle_name
        v_ext = verified_app / "PlugIns" / ext.bundle_name
        _verify_single_signed_target(
            unsigned_target_dir=u_ext,
            verified_target_dir=v_ext,
            executable_name=ext.executable_name,
            target_mat=material.extensions[ext.bundle_name],
            required_app_groups=ext.required_app_groups,
            required_keychain_access_groups=ext.required_keychain_access_groups,
            requires_autofill_credential_provider=ext.requires_autofill_credential_provider,
            deep=False,
            device_pin=material.device_pin,
            ctx=ctx,
            stage=stage,
            redactor=redactor,
            strip_prefix=f"ext-{idx}",
        )
        validate_extension_info_plist((v_ext / "Info.plist").read_bytes(), ext, evidence.build_number)

    _verify_single_signed_target(
        unsigned_target_dir=unsigned_app,
        verified_target_dir=verified_app,
        executable_name=app.executable_name,
        target_mat=material.app,
        required_app_groups=app.required_app_groups,
        required_keychain_access_groups=app.required_keychain_access_groups,
        requires_autofill_credential_provider=app.requires_autofill_credential_provider,
        required_associated_domains=app.required_associated_domains,
        deep=True,
        device_pin=material.device_pin,
        ctx=ctx,
        stage=stage,
        redactor=redactor,
        strip_prefix="app",
    )
    validate_outer_info_plist(
        (verified_app / "Info.plist").read_bytes(),
        app,
        evidence.marketing_version,
        evidence.build_number,
        evidence.commit,
    )

    # Exact tree diff between unsigned and signed bundles
    signed_tree = walk_extracted_tree(verified_app)
    expected_added = {app.embedded_profile_path, app.code_resources_path}
    executable_paths = {app.executable_path}
    for fw_name in present_frameworks:
        fw_stem = fw_name[: -len(".framework")]
        expected_added.add(f"{app.bundle_name}/Frameworks/{fw_name}/_CodeSignature/CodeResources")
        executable_paths.add(f"{app.bundle_name}/Frameworks/{fw_name}/{fw_stem}")
    for ext in app.extensions:
        expected_added.add(f"{app.bundle_name}/{ext.embedded_profile_rel_path}")
        expected_added.add(f"{app.bundle_name}/{ext.code_resources_rel_path}")
        executable_paths.add(f"{app.bundle_name}/{ext.executable_rel_path}")

    unsigned_keys = set(extracted_unsigned.keys())
    signed_keys = set(signed_tree.keys())
    if unsigned_keys - signed_keys:
        raise ReleaseError("signed_diff_refused", "signed bundle dropped files from unsigned bundle")
    if (signed_keys - unsigned_keys) != expected_added:
        raise ReleaseError("signed_diff_refused", "signed bundle contains unexpected added files")
    for rel in unsigned_keys:
        if rel in executable_paths:
            continue
        if signed_tree[rel] != extracted_unsigned[rel]:
            raise ReleaseError("signed_diff_refused", f"signed bundle modified non-executable file: {rel}")

    return verified_app, signed_zip, signed_zip_sha256


# ---- Private state ledger & archive retention -------------------------------

def load_state(ctx: RuntimeConfig) -> dict[str, Any]:
    state_path = ctx.state_dir / "state.json"
    if not state_path.exists():
        return {
            "schema": SCHEMA_STATE,
            "last_good_signed": None,
            "last_verified_install": None,
            "pending_install": None,
            "operations": {},
        }
    raw = read_safe_file(
        state_path,
        ctx.uid,
        allowed_root_symlinks=ctx.allowed_root_symlinks,
        max_bytes=MAX_CONFIG_BYTES,
        strict_private_mode=True,
        label="state.json",
    )
    try:
        state = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise ReleaseError("state_corrupt", "private delivery state.json is corrupt; refusing to overwrite")
    if not isinstance(state, dict) or state.get("schema") != SCHEMA_STATE:
        raise ReleaseError("state_corrupt", "private delivery state.json has unexpected schema")
    state.setdefault("last_good_signed", None)
    state.setdefault("last_verified_install", None)
    state.setdefault("pending_install", None)
    if not isinstance(state.get("operations"), dict):
        state["operations"] = {}
    return state


def save_state(ctx: RuntimeConfig, state: dict[str, Any], redactor: Redactor) -> None:
    ops = state.get("operations")
    if isinstance(ops, dict) and len(ops) > MAX_STORED_OPERATIONS:
        state["operations"] = dict(list(ops.items())[-MAX_STORED_OPERATIONS:])
    safe_state = redactor.scrub_obj(state)
    payload = (json.dumps(safe_state, indent=2, sort_keys=True) + "\n").encode("utf-8")
    atomic_write_private(ctx.state_dir / "state.json", payload)


def retain_signed_archive(
    signed_zip_stage: Path,
    signed_zip_sha256: str,
    evidence: ReleaseEvidence,
    ctx: RuntimeConfig,
) -> Path:
    archives_dir = ctx.state_dir / "archives"
    verify_private_dir(archives_dir, ctx, create=True)
    archive_name = (
        f"{ctx.spec.app.target_id}-{evidence.marketing_version}-b{evidence.build_number}"
        f"-{evidence.commit[:8]}-{signed_zip_sha256[:12]}-signed.zip"
    )
    dst_zip = archives_dir / archive_name
    dst_sha = archives_dir / f"{archive_name}.sha256"
    zip_bytes = signed_zip_stage.read_bytes()
    if hashlib.sha256(zip_bytes).hexdigest() != signed_zip_sha256:
        raise ReleaseError("archive_retention_failed", "staged signed archive digest drifted before retention")
    atomic_write_private(dst_zip, zip_bytes)
    atomic_write_private(dst_sha, f"{signed_zip_sha256}  {archive_name}\n".encode("utf-8"))
    return dst_zip


def verify_retained_archive_intact(record: dict[str, Any] | None, ctx: RuntimeConfig) -> bool:
    if not isinstance(record, dict):
        return False
    path_str = record.get("signed_archive_path")
    expected = record.get("signed_archive_sha256")
    if not isinstance(path_str, str) or not isinstance(expected, str) or not HEX64_RE.match(expected):
        return False
    try:
        data = read_safe_file(
            Path(path_str),
            ctx.uid,
            allowed_root_symlinks=ctx.allowed_root_symlinks,
            max_bytes=MAX_ARCHIVE_BYTES,
            strict_private_mode=True,
            label="retained archive",
        )
    except ReleaseError:
        return False
    return hashlib.sha256(data).hexdigest() == expected


def _compute_ledger_high_water(state: dict[str, Any]) -> str | None:
    best: int | None = None
    best_str: str | None = None
    for key in ("last_verified_install", "last_good_signed", "pending_install"):
        rec = state.get(key)
        if not isinstance(rec, dict):
            continue
        b = rec.get("build_number")
        if not isinstance(b, str) or not BUILD_NUM_RE.match(b):
            continue
        parsed = parse_build_number(b)
        if best is None or parsed > best:
            best = parsed
            best_str = b
    return best_str


def _redact_state_record_for_status(record: Any) -> dict[str, Any] | None:
    if not isinstance(record, dict):
        return None
    out: dict[str, Any] = {}
    for field_name in (
        "version",
        "build_number",
        "commit",
        "ci_artifact_id",
        "ci_unsigned_sha256",
        "release_id",
        "unsigned_archive_sha256",
        "signed_archive_sha256",
        "installed_at",
        "signed_at",
    ):
        if field_name in record:
            out[field_name] = record[field_name]
    return out


# ---- Main release & status entrypoints --------------------------------------

def execute_release(
    *,
    spec_path: Path | None = None,
    artifact_path: Path,
    evidence_path: Path,
    expected_sha256: str,
    expected_evidence_sha256: str | None = None,
    ctx: RuntimeConfig | None = None,
) -> tuple[int, dict[str, Any]]:
    redactor = Redactor()
    old_umask = os.umask(0o077)
    try:
        if ctx is not None:
            runtime = ctx
            if runtime.spec.device.udid:
                redactor.register(runtime.spec.device.udid)
            if runtime.spec.device.coredevice_id:
                redactor.register(runtime.spec.device.coredevice_id)
        else:
            if spec_path is None:
                raise ReleaseError("invalid_arguments", "--spec-json is required")
            spec = load_spec_file(spec_path, redactor)
            runtime = RuntimeConfig.production(spec)
        return _execute_release_locked(
            artifact_path=artifact_path,
            evidence_path=evidence_path,
            expected_sha256=expected_sha256,
            expected_evidence_sha256=expected_evidence_sha256,
            ctx=runtime,
            redactor=redactor,
        )
    except ReleaseError as err:
        return err.exit_code, redactor.scrub_obj({
            "schema": SCHEMA_RESULT,
            "status": "refused_downgrade" if err.exit_code == EXIT_DOWNGRADE else (
                "lock_busy" if err.exit_code == EXIT_LOCK_BUSY else "refused"
            ),
            "error_code": err.code,
            "message": redactor.scrub(err.message),
            "installed": False,
            "app_launched": False,
            "last_good_preserved": True,
        })
    finally:
        os.umask(old_umask)


def _execute_release_locked(
    *,
    artifact_path: Path,
    evidence_path: Path,
    expected_sha256: str,
    expected_evidence_sha256: str | None,
    ctx: RuntimeConfig,
    redactor: Redactor,
) -> tuple[int, dict[str, Any]]:
    verify_private_dir(ctx.state_dir, ctx, create=True)
    lock_path = ctx.state_dir / "lock"
    verify_no_symlink_components(
        lock_path,
        ctx.uid,
        allowed_root_symlinks=ctx.allowed_root_symlinks,
        allow_missing_leaf=True,
    )
    lock_fd = os.open(
        lock_path,
        os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0),
        0o600,
    )
    try:
        try:
            fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise ReleaseError(
                "lock_busy",
                "another iOS delivery invocation is currently in progress",
                exit_code=EXIT_LOCK_BUSY,
            )

        verify_no_symlink_components(ctx.temp_parent, ctx.uid, allowed_root_symlinks=ctx.allowed_root_symlinks)
        stage = Path(tempfile.mkdtemp(prefix="orbit-ios-delivery.", dir=str(ctx.temp_parent)))
        os.chmod(stage, 0o700)
        try:
            return _execute_release_staged(
                artifact_path=artifact_path,
                evidence_path=evidence_path,
                expected_sha256=expected_sha256,
                expected_evidence_sha256=expected_evidence_sha256,
                ctx=ctx,
                stage=stage,
                redactor=redactor,
            )
        finally:
            shutil.rmtree(stage, ignore_errors=True)
    finally:
        try:
            fcntl.flock(lock_fd, fcntl.LOCK_UN)
        except OSError:
            pass
        os.close(lock_fd)


def _execute_release_staged(
    *,
    artifact_path: Path,
    evidence_path: Path,
    expected_sha256: str,
    expected_evidence_sha256: str | None,
    ctx: RuntimeConfig,
    stage: Path,
    redactor: Redactor,
) -> tuple[int, dict[str, Any]]:
    app = ctx.spec.app
    signing_host = verify_signing_host(ctx, stage)
    material = load_signing_material(ctx, stage, redactor)
    evidence = load_and_validate_evidence(
        evidence_path=evidence_path,
        expected_sha256=expected_sha256,
        expected_evidence_sha256=expected_evidence_sha256,
        ctx=ctx,
        signing_host=signing_host,
    )

    staged_unsigned_zip = stage / "input-unsigned.zip"
    actual_sha, actual_size = copy_staged_file_with_sha256(
        artifact_path,
        staged_unsigned_zip,
        ctx,
        max_bytes=MAX_ARCHIVE_BYTES,
        label="unsigned artifact",
    )
    if actual_sha != expected_sha256 or actual_sha != evidence.artifact_sha256:
        raise ReleaseError("digest_mismatch", "staged unsigned artifact SHA-256 does not match pinned digest")
    if actual_size != evidence.artifact_size_bytes:
        raise ReleaseError("size_mismatch", "staged unsigned artifact size does not match release evidence")

    zip_members = parse_and_validate_zip(staged_unsigned_zip.read_bytes(), app, allow_signed_artifacts=False)
    zip_files: dict[str, ZipMember] = {m.path: m for m in zip_members if m.kind == "file"}
    if app.info_plist_path not in zip_files:
        raise ReleaseError("archive_incomplete", f"unsigned archive lacks {app.info_plist_path}")
    if app.executable_path not in zip_files:
        raise ReleaseError("archive_incomplete", f"unsigned archive lacks {app.executable_path}")

    validate_outer_info_plist(
        zip_files[app.info_plist_path].data or b"",
        app,
        evidence.marketing_version,
        evidence.build_number,
        evidence.commit,
    )
    inspect_ios_arm64_macho(zip_files[app.executable_path].data or b"", require_ios_platform=True)

    for ext in app.extensions:
        ext_plist_path = f"{app.bundle_name}/{ext.info_plist_rel_path}"
        ext_exec_path = f"{app.bundle_name}/{ext.executable_rel_path}"
        if ext_plist_path not in zip_files:
            raise ReleaseError("archive_incomplete", f"unsigned archive lacks {ext_plist_path}")
        if ext_exec_path not in zip_files:
            raise ReleaseError("archive_incomplete", f"unsigned archive lacks {ext_exec_path}")
        validate_extension_info_plist(zip_files[ext_plist_path].data or b"", ext, evidence.build_number)
        inspect_ios_arm64_macho(zip_files[ext_exec_path].data or b"", require_ios_platform=True)

    present_frameworks_set: set[str] = set()
    for member in zip_members:
        m_parts = PurePosixPath(member.path).parts
        if len(m_parts) >= 3 and m_parts[1] == "Frameworks":
            present_frameworks_set.add(m_parts[2])
    present_frameworks = tuple(sorted(present_frameworks_set))
    for fw_name in present_frameworks:
        fw_stem = fw_name[: -len(".framework")]
        fw_plist_path = f"{app.bundle_name}/Frameworks/{fw_name}/Info.plist"
        fw_dylib_path = f"{app.bundle_name}/Frameworks/{fw_name}/{fw_stem}"
        if fw_plist_path not in zip_files:
            raise ReleaseError("archive_incomplete", f"unsigned archive lacks {fw_plist_path}")
        if fw_dylib_path not in zip_files:
            raise ReleaseError("archive_incomplete", f"unsigned archive lacks {fw_dylib_path}")
        validate_framework_info_plist(zip_files[fw_plist_path].data or b"", fw_name)
        inspect_ios_arm64_macho(
            zip_files[fw_dylib_path].data or b"",
            require_ios_platform=True,
            expected_filetype=MH_DYLIB,
        )

    if set(zip_files.keys()) != set(evidence.files.keys()):
        raise ReleaseError("evidence_file_mismatch", "unsigned archive file list differs from release evidence")
    for fpath, member in zip_files.items():
        ev_entry = evidence.files[fpath]
        file_bytes = member.data or b""
        if len(file_bytes) != ev_entry.size_bytes:
            raise ReleaseError("evidence_file_mismatch", f"archive file size mismatch for {fpath}")
        if member.mode != ev_entry.mode:
            raise ReleaseError("evidence_file_mismatch", f"archive file mode mismatch for {fpath}")
        if hashlib.sha256(file_bytes).hexdigest() != ev_entry.sha256:
            raise ReleaseError("evidence_file_mismatch", f"archive file digest mismatch for {fpath}")

    state = load_state(ctx)
    device = discover_target_device(material.device_pin, ctx, stage, redactor)
    installed_before = read_installed_app_on_device(
        device,
        app.bundle_id,
        ctx,
        stage,
        phase="before",
        allow_not_installed=True,
        redactor=redactor,
    )

    last_install = state.get("last_verified_install")
    last_signed = state.get("last_good_signed")
    pending_install = state.get("pending_install")

    if installed_before is not None:
        dev_cmp = compare_version_build(
            evidence.marketing_version,
            evidence.build_number,
            installed_before.version,
            installed_before.build_number,
        )
        if dev_cmp == "downgrade":
            raise ReleaseError(
                "downgrade_refused",
                f"candidate {evidence.marketing_version} ({evidence.build_number}) is not newer than "
                f"device installed {installed_before.version} ({installed_before.build_number})",
                exit_code=EXIT_DOWNGRADE,
            )
        if dev_cmp == "equal":
            if (
                isinstance(last_install, dict)
                and last_install.get("unsigned_archive_sha256") == actual_sha
                and last_install.get("version") == evidence.marketing_version
                and last_install.get("build_number") == evidence.build_number
                and verify_retained_archive_intact(last_install, ctx)
            ):
                return EXIT_OK, redactor.scrub_obj({
                    "schema": SCHEMA_RESULT,
                    "status": "already_installed",
                    "reason": "equal_build_same_artifact",
                    "installed": False,
                    "skipped": True,
                    "idempotent_replay": True,
                    "app_launched": False,
                    "target_id": app.target_id,
                    "device_alias": ctx.spec.device.alias,
                    "bundle_id": app.bundle_id,
                    "version": evidence.marketing_version,
                    "build_number": evidence.build_number,
                    "release_id": evidence.release_id,
                    "commit": evidence.commit,
                    "unsigned_archive_sha256": actual_sha,
                    "signed_archive_sha256": last_install["signed_archive_sha256"],
                })

            recovery_source = pending_install if (
                isinstance(pending_install, dict)
                and pending_install.get("unsigned_archive_sha256") == actual_sha
            ) else last_signed
            if (
                isinstance(recovery_source, dict)
                and recovery_source.get("unsigned_archive_sha256") == actual_sha
                and recovery_source.get("version") == evidence.marketing_version
                and recovery_source.get("build_number") == evidence.build_number
                and verify_retained_archive_intact(recovery_source, ctx)
            ):
                recovered_record = {
                    "version": evidence.marketing_version,
                    "build_number": evidence.build_number,
                    "commit": evidence.commit,
                    "ci_artifact_id": evidence.ci_artifact_id,
                    "ci_unsigned_sha256": evidence.ci_unsigned_sha256,
                    "release_id": evidence.release_id,
                    "unsigned_archive_sha256": actual_sha,
                    "signed_archive_sha256": recovery_source["signed_archive_sha256"],
                    "signed_archive_path": recovery_source["signed_archive_path"],
                    "installed_at": ctx.now().isoformat(),
                }
                state["last_good_signed"] = {
                    **{k: v for k, v in recovered_record.items() if k != "installed_at"},
                    "signed_at": recovery_source.get("signed_at", ctx.now().isoformat()),
                }
                state["last_verified_install"] = recovered_record
                state["pending_install"] = None
                state["operations"][evidence.release_id] = {
                    "status": "already_installed",
                    "unsigned_archive_sha256": actual_sha,
                    "signed_archive_sha256": recovery_source["signed_archive_sha256"],
                    "version": evidence.marketing_version,
                    "build_number": evidence.build_number,
                    "recorded_at": ctx.now().isoformat(),
                }
                save_state(ctx, state, redactor)
                return EXIT_OK, redactor.scrub_obj({
                    "schema": SCHEMA_RESULT,
                    "status": "already_installed",
                    "reason": "recovered_verified_install",
                    "installed": False,
                    "skipped": True,
                    "idempotent_replay": True,
                    "app_launched": False,
                    "target_id": app.target_id,
                    "device_alias": ctx.spec.device.alias,
                    "bundle_id": app.bundle_id,
                    "version": evidence.marketing_version,
                    "build_number": evidence.build_number,
                    "release_id": evidence.release_id,
                    "commit": evidence.commit,
                    "unsigned_archive_sha256": actual_sha,
                    "signed_archive_sha256": recovery_source["signed_archive_sha256"],
                })

            return EXIT_OK, redactor.scrub_obj({
                "schema": SCHEMA_RESULT,
                "status": "skipped_equal",
                "reason": "equal_build_already_installed",
                "installed": False,
                "skipped": True,
                "idempotent_replay": False,
                "app_launched": False,
                "target_id": app.target_id,
                "device_alias": ctx.spec.device.alias,
                "bundle_id": app.bundle_id,
                "version": evidence.marketing_version,
                "build_number": evidence.build_number,
                "release_id": evidence.release_id,
                "commit": evidence.commit,
                "unsigned_archive_sha256": actual_sha,
            })

    if isinstance(last_install, dict) and last_install.get("version") and last_install.get("build_number"):
        ledger_cmp = compare_version_build(
            evidence.marketing_version,
            evidence.build_number,
            last_install["version"],
            last_install["build_number"],
        )
        if ledger_cmp != "newer":
            raise ReleaseError(
                "ledger_monotonicity_refused",
                f"candidate {evidence.marketing_version} ({evidence.build_number}) is not strictly newer than "
                f"recorded last verified install {last_install['version']} ({last_install['build_number']})",
                exit_code=EXIT_DOWNGRADE,
            )

    verified_app, signed_zip_stage, signed_zip_sha256 = sign_and_verify_bundle(
        unsigned_zip=staged_unsigned_zip,
        evidence=evidence,
        material=material,
        ctx=ctx,
        stage=stage,
        redactor=redactor,
        present_frameworks=present_frameworks,
    )

    retained_archive_path = retain_signed_archive(signed_zip_stage, signed_zip_sha256, evidence, ctx)
    signed_record = {
        "version": evidence.marketing_version,
        "build_number": evidence.build_number,
        "commit": evidence.commit,
        "ci_artifact_id": evidence.ci_artifact_id,
        "ci_unsigned_sha256": evidence.ci_unsigned_sha256,
        "release_id": evidence.release_id,
        "unsigned_archive_sha256": actual_sha,
        "signed_archive_sha256": signed_zip_sha256,
        "signed_archive_path": str(retained_archive_path),
        "signed_at": ctx.now().isoformat(),
    }
    state["last_good_signed"] = signed_record
    state["pending_install"] = signed_record
    save_state(ctx, state, redactor)

    install_app_in_place_on_device(device, verified_app, ctx, stage)

    installed_after = read_installed_app_on_device(
        device,
        app.bundle_id,
        ctx,
        stage,
        phase="after",
        allow_not_installed=False,
        redactor=redactor,
    )
    if (
        installed_after is None
        or installed_after.bundle_id != app.bundle_id
        or installed_after.version != evidence.marketing_version
        or installed_after.build_number != evidence.build_number
    ):
        raise ReleaseError(
            "post_install_verification_failed",
            "target device did not report the expected installed version and build after install",
        )

    state["last_verified_install"] = {
        "version": evidence.marketing_version,
        "build_number": evidence.build_number,
        "commit": evidence.commit,
        "ci_artifact_id": evidence.ci_artifact_id,
        "ci_unsigned_sha256": evidence.ci_unsigned_sha256,
        "release_id": evidence.release_id,
        "unsigned_archive_sha256": actual_sha,
        "signed_archive_sha256": signed_zip_sha256,
        "signed_archive_path": str(retained_archive_path),
        "installed_at": ctx.now().isoformat(),
    }
    state["pending_install"] = None
    state["operations"][evidence.release_id] = {
        "status": "installed",
        "unsigned_archive_sha256": actual_sha,
        "signed_archive_sha256": signed_zip_sha256,
        "version": evidence.marketing_version,
        "build_number": evidence.build_number,
        "recorded_at": ctx.now().isoformat(),
    }
    save_state(ctx, state, redactor)

    return EXIT_OK, redactor.scrub_obj({
        "schema": SCHEMA_RESULT,
        "status": "installed",
        "installed": True,
        "skipped": False,
        "idempotent_replay": False,
        "app_launched": False,
        "target_id": app.target_id,
        "device_alias": ctx.spec.device.alias,
        "bundle_id": app.bundle_id,
        "version": evidence.marketing_version,
        "build_number": evidence.build_number,
        "release_id": evidence.release_id,
        "commit": evidence.commit,
        "unsigned_archive_sha256": actual_sha,
        "signed_archive_sha256": signed_zip_sha256,
    })


def execute_status(
    *,
    spec_path: Path | None = None,
    ctx: RuntimeConfig | None = None,
) -> tuple[int, dict[str, Any]]:
    redactor = Redactor()
    old_umask = os.umask(0o077)
    try:
        if ctx is not None:
            runtime = ctx
            if runtime.spec.device.udid:
                redactor.register(runtime.spec.device.udid)
            if runtime.spec.device.coredevice_id:
                redactor.register(runtime.spec.device.coredevice_id)
        else:
            if spec_path is None:
                raise ReleaseError("invalid_arguments", "--spec-json is required")
            spec = load_spec_file(spec_path, redactor)
            runtime = RuntimeConfig.production(spec)
        verify_no_symlink_components(runtime.temp_parent, runtime.uid, allowed_root_symlinks=runtime.allowed_root_symlinks)
        stage = Path(tempfile.mkdtemp(prefix="orbit-ios-status.", dir=str(runtime.temp_parent)))
        os.chmod(stage, 0o700)
        try:
            signing_host = verify_signing_host(runtime, stage)
            material = load_signing_material(runtime, stage, redactor)
            device = discover_target_device(material.device_pin, runtime, stage, redactor)
            installed = read_installed_app_on_device(
                device,
                runtime.spec.app.bundle_id,
                runtime,
                stage,
                phase="status",
                allow_not_installed=True,
                redactor=redactor,
            )
            state = load_state(runtime) if (runtime.state_dir / "state.json").exists() else {}
            return EXIT_OK, redactor.scrub_obj({
                "schema": SCHEMA_RESULT,
                "status": "ok",
                "host": signing_host,
                "target_id": runtime.spec.app.target_id,
                "device_alias": runtime.spec.device.alias,
                "bundle_id": runtime.spec.app.bundle_id,
                "app_installed": installed is not None,
                "installed_version": installed.version if installed else None,
                "installed_build": installed.build_number if installed else None,
                "ledger_high_water_build": _compute_ledger_high_water(state),
                "last_verified_install": _redact_state_record_for_status(state.get("last_verified_install")),
                "last_good_signed": _redact_state_record_for_status(state.get("last_good_signed")),
                "pending_install": _redact_state_record_for_status(state.get("pending_install")),
            })
        finally:
            shutil.rmtree(stage, ignore_errors=True)
    except ReleaseError as err:
        return err.exit_code, redactor.scrub_obj({
            "schema": SCHEMA_RESULT,
            "status": "refused",
            "error_code": err.code,
            "message": redactor.scrub(err.message),
        })
    finally:
        os.umask(old_umask)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="ios_release.py",
        description="Generic Orbit iOS signer and pinned-device in-place installer (physical macOS host only).",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    rel = sub.add_parser("release", help="Verify, sign inside-out, retain, and install a newer iOS app build.")
    rel.add_argument("--spec-json", required=True, help="Absolute path to root-owned app-spec.json")
    rel.add_argument("--artifact", required=True, help="Absolute path to privately staged unsigned .app ZIP")
    rel.add_argument("--evidence", required=True, help="Absolute path to immutable release evidence JSON")
    rel.add_argument("--expected-sha256", required=True, help="Pinned 64-char lowercase hex SHA-256 of artifact")
    rel.add_argument("--expected-evidence-sha256", default=None, help="Optional pinned SHA-256 of evidence JSON")

    st = sub.add_parser("status", help="Read-only redacted check of host, signing material, device, and ledger.")
    st.add_argument("--spec-json", required=True, help="Absolute path to root-owned app-spec.json")
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    try:
        args = parser.parse_args(argv)
    except SystemExit as exc:
        code = exc.code if isinstance(exc.code, int) else EXIT_ERROR
        return EXIT_OK if code == 0 else EXIT_ERROR

    if args.command == "release":
        exit_code, result = execute_release(
            spec_path=Path(args.spec_json),
            artifact_path=Path(args.artifact),
            evidence_path=Path(args.evidence),
            expected_sha256=args.expected_sha256,
            expected_evidence_sha256=args.expected_evidence_sha256,
        )
    elif args.command == "status":
        exit_code, result = execute_status(spec_path=Path(args.spec_json))
    else:
        return EXIT_ERROR

    print(json.dumps(result, indent=2, sort_keys=True))
    return exit_code


if __name__ == "__main__":
    sys.exit(main())

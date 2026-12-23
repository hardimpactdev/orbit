#!/usr/bin/env python3
"""Production macOS signing and Polar in-place install tool for Conn iOS.

Runs only on the physical signing Mac (`nick`) with standard Apple tools
(`/usr/bin/codesign`, `/usr/bin/security`, `/usr/bin/ditto`, `/usr/bin/xcrun`,
`/usr/sbin/scutil`, `/usr/sbin/sysctl`, `/bin/hostname`). Never executes
submitted code, never uploads, never launches the app, never uninstalls, never
alters phone settings or prompts, and never prints certificate labels,
certificates, profiles, private IDs, UDIDs, or keys.

Caller interface (trusted orchestrator only, after CI and unsigned Release
build verification):

    /usr/local/bin/python3 -I conn/apps/ios/scripts/ios_release.py release \\
        --artifact /abs/path/to/Conn-<ver>-<build>-unsigned.zip \\
        --evidence /abs/path/to/evidence.json \\
        --expected-sha256 <64-char-lowercase-hex-sha256> \\
        [--expected-evidence-sha256 <64-char-lowercase-hex-sha256>]

    /usr/local/bin/python3 -I conn/apps/ios/scripts/ios_release.py status

Exit codes:
    0  Installed new build, replayed already-installed build, or skipped equal
    1  Refused (validation, trust, host, config, signing, or install failure)
    3  Refused downgrade (candidate older than installed or recorded build)
    4  Refused because another release invocation holds the state lock
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
import fcntl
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
import zlib
from typing import Any

# ---- Fixed release & trust constants (never caller-overridable in prod) -----

SCHEMA_EVIDENCE = "conn-ios-unsigned-release-evidence/2"
SCHEMA_RESULT = "conn-ios-polar-release-result/1"
SCHEMA_STATE = "conn-ios-polar-release-state/1"
SCHEMA_POLAR_CONFIG = 1

REPOSITORY = "hardimpactdev/orbit"
ALLOWED_REF = "refs/heads/main"
ALLOWED_SCHEME = "Conn"
ALLOWED_CONFIGURATION = "Release"
ALLOWED_PROJECT_PATH = "conn/apps/ios/Conn.xcodeproj"
ALLOWED_CI_WORKFLOW = ".github/workflows/ci.yml"
# Dedicated release entitlements file on nick (omits get-task-allow; preserves legacy Conn.xcent).
RELEASE_XCENT_FILENAME = "Conn-Release.xcent"
# Apple provisioning profiles may include literal com.apple.token alongside TEAM.* grants;
# permitted in the profile only (never in the signed app's own entitlements).
PROFILE_ONLY_KEYCHAIN_GROUPS = frozenset({"com.apple.token"})
AUTOFILL_CREDENTIAL_PROVIDER_ENTITLEMENT = (
    "com.apple.developer.authentication-services.autofill-credential-provider"
)

TEAM_ID = "9SVJ4SYB9B"
ALLOWED_HOST = "nick"
ALLOWED_DEVICE_NAME = "Polar"
ALLOWED_IDENTITY_PREFIX = "Apple Development:"

# Conn / Commander defaults (preserved as module-level constants for existing callers/tests)
BUNDLE_NAME = "Conn.app"
BUNDLE_ID = "com.nckrtl.conn.ios"
EXECUTABLE_NAME = "Conn"
# The name the Home Screen shows; the executable, bundle and module are Conn too.
DISPLAY_NAME = "Commander"
EXECUTABLE_PATH = f"{BUNDLE_NAME}/{EXECUTABLE_NAME}"
INFO_PLIST_PATH = f"{BUNDLE_NAME}/Info.plist"
EMBEDDED_PROFILE_PATH = f"{BUNDLE_NAME}/embedded.mobileprovision"
CODE_SIGNATURE_DIR = f"{BUNDLE_NAME}/_CodeSignature"
CODE_RESOURCES_PATH = f"{CODE_SIGNATURE_DIR}/CodeResources"

APP_IDENTIFIER = f"{TEAM_ID}.{BUNDLE_ID}"


def designated_requirement_for(bundle_id: str) -> str:
    """Apple Code Signing Requirement Language: Apple Root CA -> WWDR CA (6.2.1) ->
    Apple Development leaf (6.1.2) -> team 9SVJ4SYB9B -> exact bundle identifier."""
    return (
        f'anchor apple generic and identifier "{bundle_id}" '
        "and certificate 1[field.1.2.840.113635.100.6.2.1] exists "
        "and certificate leaf[field.1.2.840.113635.100.6.1.2] exists "
        f'and certificate leaf[subject.OU] = "{TEAM_ID}"'
    )


APPLE_DEVELOPMENT_REQUIREMENT = designated_requirement_for(BUNDLE_ID)

REQUIRED_APP_ENTITLEMENTS: dict[str, Any] = {
    "application-identifier": APP_IDENTIFIER,
    "com.apple.developer.team-identifier": TEAM_ID,
    "keychain-access-groups": [APP_IDENTIFIER],
}
# Conn registers for no remote notifications, so the signed app carries no aps-environment.
# An Apple-managed profile may still grant it; the profile may carry it, the app may not.
ALLOWED_PROFILE_ENTITLEMENT_KEYS = frozenset({
    "application-identifier",
    "com.apple.developer.team-identifier",
    "aps-environment",
    "keychain-access-groups",
    "get-task-allow",
})


@dataclass(frozen=True)
class ExtensionProfile:
    """Closed static policy for one declared nested `.appex` extension."""

    bundle_name: str
    bundle_rel_path: str
    bundle_id: str
    executable_name: str
    extension_point_id: str
    profile_filename: str
    xcent_filename: str
    required_app_groups: tuple[str, ...] = ()
    required_keychain_access_groups: tuple[str, ...] = ()
    requires_autofill_credential_provider: bool = False
    allowed_resource_bundles: tuple[str, ...] = ()
    allowed_top_level_js: tuple[str, ...] = ()

    @property
    def app_identifier(self) -> str:
        return f"{TEAM_ID}.{self.bundle_id}"

    @property
    def designated_requirement(self) -> str:
        return designated_requirement_for(self.bundle_id)

    def effective_keychain_access_groups(self) -> tuple[str, ...]:
        return self.required_keychain_access_groups or (self.app_identifier,)

    def required_entitlements(self) -> dict[str, Any]:
        ent: dict[str, Any] = {
            "application-identifier": self.app_identifier,
            "com.apple.developer.team-identifier": TEAM_ID,
            "keychain-access-groups": list(self.effective_keychain_access_groups()),
        }
        if self.required_app_groups:
            ent["com.apple.security.application-groups"] = list(self.required_app_groups)
        if self.requires_autofill_credential_provider:
            ent[AUTOFILL_CREDENTIAL_PROVIDER_ENTITLEMENT] = True
        return ent


@dataclass(frozen=True)
class AppProfile:
    """Closed static policy for one approved Polar iOS app."""

    slug: str
    repository: str
    scheme: str
    project_path: str
    bundle_name: str
    bundle_id: str
    executable_name: str
    display_name: str
    archive_prefix: str
    signing_config_dir: str
    state_dir_name: str
    outer_profile_filename: str
    outer_xcent_filename: str
    required_app_groups: tuple[str, ...] = ()
    required_keychain_access_groups: tuple[str, ...] = ()
    requires_autofill_credential_provider: bool = False
    required_vault_keychain_group_plist: str | None = None
    extensions: tuple[ExtensionProfile, ...] = ()
    allow_false_get_task_allow: bool = False

    @property
    def app_identifier(self) -> str:
        return f"{TEAM_ID}.{self.bundle_id}"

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
    def code_signature_dir(self) -> str:
        return f"{self.bundle_name}/_CodeSignature"

    @property
    def code_resources_path(self) -> str:
        return f"{self.code_signature_dir}/CodeResources"

    @property
    def designated_requirement(self) -> str:
        return designated_requirement_for(self.bundle_id)

    def effective_keychain_access_groups(self) -> tuple[str, ...]:
        return self.required_keychain_access_groups or (self.app_identifier,)

    def required_entitlements(self) -> dict[str, Any]:
        ent: dict[str, Any] = {
            "application-identifier": self.app_identifier,
            "com.apple.developer.team-identifier": TEAM_ID,
            "keychain-access-groups": list(self.effective_keychain_access_groups()),
        }
        if self.required_app_groups:
            ent["com.apple.security.application-groups"] = list(self.required_app_groups)
        if self.requires_autofill_credential_provider:
            ent[AUTOFILL_CREDENTIAL_PROVIDER_ENTITLEMENT] = True
        return ent

    def extension_by_name(self, name: str) -> ExtensionProfile | None:
        for ext in self.extensions:
            if ext.bundle_name == name:
                return ext
        return None


OPERATOR_KEYBOARD_EXT = ExtensionProfile(
    bundle_name="OperatorKeyboard.appex",
    bundle_rel_path="PlugIns/OperatorKeyboard.appex",
    bundle_id="com.nckrtl.operator.ios.keyboard",
    executable_name="OperatorKeyboard",
    extension_point_id="com.apple.keyboard-service",
    profile_filename="operator-keyboard.mobileprovision",
    xcent_filename="OperatorKeyboard-Release.xcent",
    required_app_groups=("group.com.nckrtl.operator",),
)

OPERATOR_RECORDING_EXT = ExtensionProfile(
    bundle_name="OperatorRecording.appex",
    bundle_rel_path="PlugIns/OperatorRecording.appex",
    bundle_id="com.nckrtl.operator.ios.recording",
    executable_name="OperatorRecording",
    extension_point_id="com.apple.widgetkit-extension",
    profile_filename="operator-recording.mobileprovision",
    xcent_filename="OperatorRecording-Release.xcent",
    required_app_groups=(),
)

VAULT_AUTOFILL_EXT = ExtensionProfile(
    bundle_name="VaultAutoFill.appex",
    bundle_rel_path="PlugIns/VaultAutoFill.appex",
    bundle_id="com.nckrtl.vault.autofill",
    executable_name="VaultAutoFill",
    extension_point_id="com.apple.authentication-services-credential-provider-ui",
    profile_filename="vault-autofill.mobileprovision",
    xcent_filename="VaultAutoFill-Release.xcent",
    required_app_groups=("group.com.nckrtl.vault",),
    required_keychain_access_groups=("9SVJ4SYB9B.com.nckrtl.vault.shared",),
    requires_autofill_credential_provider=True,
    allowed_resource_bundles=("DesignKit_DesignKit.bundle",),
    allowed_top_level_js=(),
)

VAULT_SAFARI_EXT = ExtensionProfile(
    bundle_name="VaultSafari.appex",
    bundle_rel_path="PlugIns/VaultSafari.appex",
    bundle_id="com.nckrtl.vault.safari",
    executable_name="VaultSafari",
    extension_point_id="com.apple.Safari.web-extension",
    profile_filename="vault-safari.mobileprovision",
    xcent_filename="VaultSafari-Release.xcent",
    required_app_groups=("group.com.nckrtl.vault",),
    required_keychain_access_groups=("9SVJ4SYB9B.com.nckrtl.vault.shared",),
    requires_autofill_credential_provider=False,
    allowed_resource_bundles=("DesignKit_DesignKit.bundle",),
    allowed_top_level_js=("background.js", "content.js", "inline.js", "picker.js", "setup.js"),
)

COMMANDER_PROFILE = AppProfile(
    slug="commander",
    repository=REPOSITORY,
    scheme=ALLOWED_SCHEME,
    project_path=ALLOWED_PROJECT_PATH,
    bundle_name=BUNDLE_NAME,
    bundle_id=BUNDLE_ID,
    executable_name=EXECUTABLE_NAME,
    display_name=DISPLAY_NAME,
    archive_prefix="Conn",
    signing_config_dir="conn-ios-signing",
    state_dir_name="conn-ios-signing",
    outer_profile_filename="conn.mobileprovision",
    outer_xcent_filename=RELEASE_XCENT_FILENAME,
    required_app_groups=(),
    extensions=(),
    allow_false_get_task_allow=True,
)

OPERATOR_PROFILE = AppProfile(
    slug="operator",
    repository="hardimpactdev/operator",
    scheme="Operator",
    project_path="ios/Operator.xcodeproj",
    bundle_name="Operator.app",
    bundle_id="com.nckrtl.operator.ios",
    executable_name="Operator",
    display_name="Operator",
    archive_prefix="Operator",
    signing_config_dir="operator-ios-signing",
    state_dir_name="operator-ios-signing",
    outer_profile_filename="operator.mobileprovision",
    outer_xcent_filename="Operator-Release.xcent",
    required_app_groups=("group.com.nckrtl.operator",),
    extensions=(OPERATOR_KEYBOARD_EXT, OPERATOR_RECORDING_EXT),
    allow_false_get_task_allow=False,
)

VAULT_PROFILE = AppProfile(
    slug="vault",
    repository="hardimpactdev/vault",
    scheme="Vault",
    project_path="Vault.xcodeproj",
    bundle_name="Vault.app",
    bundle_id="com.nckrtl.vault",
    executable_name="Vault",
    display_name="Vault",
    archive_prefix="Vault",
    signing_config_dir="vault-ios-signing",
    state_dir_name="vault-ios-signing",
    outer_profile_filename="vault.mobileprovision",
    outer_xcent_filename="Vault-Release.xcent",
    required_app_groups=("group.com.nckrtl.vault",),
    required_keychain_access_groups=("9SVJ4SYB9B.com.nckrtl.vault.shared",),
    requires_autofill_credential_provider=True,
    required_vault_keychain_group_plist="9SVJ4SYB9B.com.nckrtl.vault.shared",
    extensions=(VAULT_AUTOFILL_EXT, VAULT_SAFARI_EXT),
    allow_false_get_task_allow=False,
)

APP_PROFILES: dict[str, AppProfile] = {
    COMMANDER_PROFILE.slug: COMMANDER_PROFILE,
    OPERATOR_PROFILE.slug: OPERATOR_PROFILE,
    VAULT_PROFILE.slug: VAULT_PROFILE,
}


def get_app_profile(app_slug: str) -> AppProfile:
    profile = APP_PROFILES.get(app_slug)
    if profile is None:
        raise ReleaseError("invalid_arguments", f"unsupported Polar app profile: {app_slug}")
    return profile

# Security bounds
MAX_ARCHIVE_BYTES = 256 * 1024 * 1024
MAX_EXTRACTED_BYTES = 512 * 1024 * 1024
MAX_ARCHIVE_ENTRIES = 4096
MAX_COMPRESSION_RATIO = 100
COMPRESSION_RATIO_MIN_BYTES = 10 * 1024 * 1024
MAX_EVIDENCE_BYTES = 8 * 1024 * 1024
MAX_CONFIG_BYTES = 2 * 1024 * 1024
# Covers ~72h offline-Polar retry windows while exact artifact & evidence bytes remain pinned
# by SHA-256 and Hub revalidates exact CI before dispatch.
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

HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
HEX40_RE = re.compile(r"^[0-9a-f]{40}$")
RELEASE_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")
BUILD_HOST_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")
VERSION_RE = re.compile(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:\.(0|[1-9][0-9]*))?$")
BUILD_NUM_RE = re.compile(r"^[1-9][0-9]*(?:\.(?:0|[1-9][0-9]*)){0,2}$")
UDID_RE = re.compile(r"^(?:[0-9A-Fa-f]{8}-[0-9A-Fa-f]{16}|[0-9A-Fa-f]{40})$")
UUID_RE = re.compile(r"^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}$")
IDENTITY_LINE_RE = re.compile(r'^\s*\d+\)\s+([0-9A-Fa-f]{40})\s+"([^"]+)"\s*$')

# Nested code / unexpected bundle rejections inside Conn.app/
FORBIDDEN_TOP_DIRS = frozenset({
    "plugins",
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

# Mach-O constants (arm64 iOS thin executable)
MH_MAGIC_64 = 0xFEEDFACF
CPU_TYPE_ARM64 = 0x0100000C
CPU_SUBTYPE_ARM64_ALL = 0
MH_EXECUTE = 2
LC_SEGMENT_64 = 0x19
LC_CODE_SIGNATURE = 0x1D
LC_VERSION_MIN_IPHONEOS = 0x25
LC_BUILD_VERSION = 0x32
PLATFORM_MACOS = 1
PLATFORM_IOS = 2
PLATFORM_IOSSIMULATOR = 7
ARM64_PAGE_SIZE = 0x4000
CSMAGIC_EMBEDDED_SIGNATURE = 0xFADE0CC0

# Fallback patterns scrubbed by Redactor even if not registered by value
REDACT_PATTERNS = (
    re.compile(r"-----BEGIN [A-Z0-9 ]+-----[\s\S]*?-----END [A-Z0-9 ]+-----"),
    re.compile(r"Apple Development:[^\"\n\r]+"),
    re.compile(r"Developer ID [^\"\n\r]+"),
    re.compile(r"\b[0-9A-Fa-f]{8}-[0-9A-Fa-f]{16}\b"),
    re.compile(r"\b[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}\b"),
)


class ReleaseError(Exception):
    """Fail-closed release refusal with a stable error code and redacted message."""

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


@dataclass(frozen=True)
class RuntimeConfig:
    """Host paths and fixed Apple tool binaries.

    Production CLI calls always construct `RuntimeConfig.production()`. Offline
    tests pass an explicit instance in-process; no CLI flag or environment
    variable can alter these paths.
    """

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
    now_utc: datetime | None = None
    quick_timeout_seconds: int = TOOL_TIMEOUT_QUICK
    allowed_root_symlinks: frozenset[tuple[str, str]] = frozenset({
        ("/var", "private/var"),
        ("/tmp", "private/tmp"),
        ("/etc", "private/etc"),
    })
    extra_subprocess_env: dict[str, str] = field(default_factory=dict)
    polar_pin_path: Path | None = None
    lock_path: Path | None = None

    def effective_polar_pin_path(self) -> Path:
        return self.polar_pin_path if self.polar_pin_path is not None else (self.config_dir / "polar-device.json")

    def effective_lock_path(self) -> Path:
        return self.lock_path if self.lock_path is not None else (self.state_dir / "lock")

    @classmethod
    def production(cls, app_slug: str = "commander") -> RuntimeConfig:
        profile = get_app_profile(app_slug)
        home_raw = os.environ.get("HOME", "")
        if not home_raw or not home_raw.startswith("/"):
            raise ReleaseError("invalid_environment", "HOME must be an absolute path")
        home = Path(home_raw)
        return cls(
            platform=sys.platform,
            uid=os.getuid(),
            home=home,
            config_dir=home / ".config" / profile.signing_config_dir,
            state_dir=home / ".local" / "state" / profile.state_dir_name,
            polar_pin_path=home / ".config" / "conn-ios-signing" / "polar-device.json",
            lock_path=home / ".local" / "state" / "conn-ios-signing" / "lock",
            login_keychain=home / "Library" / "Keychains" / "login.keychain-db",
            temp_parent=Path("/private/tmp") if sys.platform == "darwin" else Path(tempfile.gettempdir()),
            codesign_bin=Path("/usr/bin/codesign"),
            security_bin=Path("/usr/bin/security"),
            ditto_bin=Path("/usr/bin/ditto"),
            xcrun_bin=Path("/usr/bin/xcrun"),
            scutil_bin=Path("/usr/sbin/scutil"),
            sysctl_bin=Path("/usr/sbin/sysctl"),
            hostname_bin=Path("/bin/hostname"),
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
        # Only populated in-process by offline tests; always empty in production.
        if self.extra_subprocess_env:
            env.update(self.extra_subprocess_env)
        return env


# ---- Safe filesystem & symlink-redirection guards ---------------------------

def _is_allowed_root_symlink(prefix: Path, target: str, ctx: RuntimeConfig) -> bool:
    return (str(prefix), target) in ctx.allowed_root_symlinks


def verify_no_symlink_components(
    path: Path,
    ctx: RuntimeConfig,
    *,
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
            if not _is_allowed_root_symlink(cur, target, ctx):
                raise ReleaseError("symlink_rejected", f"refusing symlinked path component at {cur.name}")
            continue
        if not is_leaf:
            if not stat.S_ISDIR(st.st_mode):
                raise ReleaseError("unsafe_path", f"expected directory component at {cur.name}")
            # System shared parents (/tmp, /private/tmp) have sticky bit 01777;
            # user-owned ancestors must never be group- or world-writable.
            is_sticky_tmp = (st.st_mode & stat.S_ISVTX) != 0 and st.st_uid == 0
            if not is_sticky_tmp and (st.st_mode & 0o022) != 0:
                raise ReleaseError("unsafe_permissions", f"ancestor directory is writable by group or others: {cur.name}")
            if st.st_uid not in (0, ctx.uid):
                raise ReleaseError("unsafe_ownership", f"ancestor directory has unexpected owner: {cur.name}")


def verify_private_dir(path: Path, ctx: RuntimeConfig, *, create: bool = False) -> None:
    """Ensure `path` is a real directory owned by `ctx.uid` with mode 0700 (no group/other)."""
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
                if not _is_allowed_root_symlink(cur, target, ctx):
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
        verify_no_symlink_components(path, ctx, allow_missing_leaf=False)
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
    ctx: RuntimeConfig,
    *,
    max_bytes: int,
    strict_private_mode: bool,
    label: str,
) -> bytes:
    """Open `path` with O_NOFOLLOW, verify ownership/permissions, and return exact bytes."""
    verify_no_symlink_components(path, ctx)
    flags = os.O_RDONLY | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0)
    try:
        fd = os.open(path, flags)
    except OSError as exc:
        raise ReleaseError("file_open_failed", f"cannot safely open {label}: {exc.strerror or 'error'}")
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise ReleaseError("unsafe_file", f"{label} must be a regular file")
        if st.st_uid != ctx.uid:
            raise ReleaseError("unsafe_ownership", f"{label} is not owned by current user")
        if (st.st_mode & 0o022) != 0:
            raise ReleaseError("unsafe_permissions", f"{label} must not be writable by group or others")
        if strict_private_mode:
            if (st.st_mode & 0o077) != 0:
                raise ReleaseError("unsafe_permissions", f"{label} must have private permissions (0600/0400)")
        else:
            # Privately staged orchestrator inputs must either be 0600/0400 themselves
            # or live inside a 0700 directory owned by current user.
            if (st.st_mode & 0o077) != 0:
                parent_st = os.lstat(path.parent)
                if parent_st.st_uid != ctx.uid or (parent_st.st_mode & 0o077) != 0:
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


def copy_staged_file_with_sha256(
    src: Path,
    dst: Path,
    ctx: RuntimeConfig,
    *,
    max_bytes: int,
    label: str,
) -> tuple[str, int]:
    """Copy a privately staged input file into isolated staging via O_NOFOLLOW and hash it."""
    verify_no_symlink_components(src, ctx)
    flags_in = os.O_RDONLY | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0)
    try:
        fd_in = os.open(src, flags_in)
    except OSError as exc:
        raise ReleaseError("file_open_failed", f"cannot safely open {label}: {exc.strerror or 'error'}")
    try:
        st = os.fstat(fd_in)
        if not stat.S_ISREG(st.st_mode):
            raise ReleaseError("unsafe_file", f"{label} must be a regular file")
        if st.st_uid != ctx.uid:
            raise ReleaseError("unsafe_ownership", f"{label} is not owned by current user")
        if (st.st_mode & 0o022) != 0:
            raise ReleaseError("unsafe_permissions", f"{label} must not be writable by group or others")
        if (st.st_mode & 0o077) != 0:
            parent_st = os.lstat(src.parent)
            if parent_st.st_uid != ctx.uid or (parent_st.st_mode & 0o077) != 0:
                raise ReleaseError(
                    "unsafe_permissions",
                    f"{label} must be privately staged (file or parent directory must deny group/other access)",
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
    """Return True only when Apple explicitly reports non-interactive keychain lock/ACL refusal."""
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


# ---- Host validation (nick physical signing Mac only) -----------------------

def verify_nick_host(ctx: RuntimeConfig, tmpdir: Path) -> None:
    if ctx.platform != "darwin":
        raise ReleaseError("host_refused", "Conn iOS signing runs on macOS signing host nick only")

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

    # Enforce physical Mac host (refuse VMs such as nick-vm / orbit-mini-vm)
    vm_res = run_tool([str(ctx.sysctl_bin), "-n", "kern.hv_vmm_present"], ctx, tmpdir)
    if vm_res.returncode != 0 or vm_res.stdout.decode("utf-8", "replace").strip() != "0":
        raise ReleaseError("host_refused", "signing is permitted on physical host nick only, not a virtual machine")

    sc_res = run_tool([str(ctx.scutil_bin), "--get", "LocalHostName"], ctx, tmpdir)
    local_host = sc_res.stdout.decode("utf-8", "replace").strip() if sc_res.returncode == 0 else ""
    hn_res = run_tool([str(ctx.hostname_bin), "-s"], ctx, tmpdir)
    short_host = hn_res.stdout.decode("utf-8", "replace").strip() if hn_res.returncode == 0 else ""

    if local_host.lower() != ALLOWED_HOST or short_host.lower() != ALLOWED_HOST:
        raise ReleaseError("host_refused", "signing is restricted to physical signing host nick")

    # Verify existing login keychain file is present and not a symlink
    verify_no_symlink_components(ctx.login_keychain, ctx)
    try:
        kst = os.lstat(ctx.login_keychain)
    except FileNotFoundError:
        raise ReleaseError("keychain_unavailable", "existing login keychain not found")
    if not stat.S_ISREG(kst.st_mode) or kst.st_uid != ctx.uid or (kst.st_mode & 0o022) != 0:
        raise ReleaseError("keychain_unavailable", "existing login keychain has unexpected type, owner, or permissions")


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
    if tag == 0x17:  # UTCTime YYMMDDHHMMSSZ
        if not re.match(r"^\d{12}Z$", text):
            raise ReleaseError("certificate_invalid", "malformed UTCTime in certificate")
        yy = int(text[0:2])
        year = 2000 + yy if yy < 50 else 1900 + yy
        return datetime(
            year, int(text[2:4]), int(text[4:6]),
            int(text[6:8]), int(text[8:10]), int(text[10:12]),
            tzinfo=timezone.utc,
        )
    if tag == 0x18:  # GeneralizedTime YYYYMMDDHHMMSSZ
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
    # Optional [0] version
    t, _, next_pos = _read_der_tlv(tbs, pos)
    if t == 0xA0:
        pos = next_pos
    # serialNumber, signature, issuer
    for _ in range(3):
        _, _, pos = _read_der_tlv(tbs, pos)
    # validity SEQUENCE { notBefore, notAfter }
    val_tag, val_body, pos = _read_der_tlv(tbs, pos)
    if val_tag != 0x30:
        raise ReleaseError("certificate_invalid", "missing certificate Validity SEQUENCE")
    t1, v1, vp = _read_der_tlv(val_body, 0)
    t2, v2, vp_end = _read_der_tlv(val_body, vp)
    if vp_end != len(val_body):
        raise ReleaseError("certificate_invalid", "trailing data in certificate Validity")
    not_before = _decode_der_time(t1, v1)
    not_after = _decode_der_time(t2, v2)

    # subject Name ::= SEQUENCE OF SET OF SEQUENCE { OID, value }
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


def parse_build_number(raw: Any) -> tuple[int, int, int]:
    if not isinstance(raw, str) or not BUILD_NUM_RE.match(raw):
        raise ReleaseError("invalid_build_number", "CFBundleVersion must be a positive integer or dot-separated integers")
    parts = [int(p) for p in raw.split(".")]
    while len(parts) < 3:
        parts.append(0)
    return (parts[0], parts[1], parts[2])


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
    """Compare candidate (version, build) against baseline.

    Returns:
      - "newer"     if cand_ver >= base_ver and cand_build > base_build
      - "equal"     if cand_ver == base_ver and cand_build == base_build
      - "downgrade" otherwise (older version, older build, or version bump without increasing build)
    """
    cv = parse_marketing_version(cand_ver)
    cb = parse_build_number(cand_build)
    bv = parse_marketing_version(base_ver)
    bb = parse_build_number(base_build)
    if cv == bv and cb == bb:
        return "equal"
    if cv < bv or cb < bb:
        return "downgrade"
    if cb == bb:
        # Version changed without increasing build number: not a fresh increasing build.
        return "downgrade"
    return "newer"


# ---- Local signing config (profile, entitlements, Polar pin, keychain) ------

@dataclass(frozen=True)
class PolarPin:
    device_name: str
    udid: str
    core_device_identifier: str


@dataclass(frozen=True)
class TargetSigningMaterial:
    bundle_id: str
    profile_filename: str
    xcent_filename: str
    profile_bytes: bytes
    profile_plist: dict[str, Any]
    profile_certs: dict[str, CertInfo]
    xcent_bytes: bytes
    xcent_entitlements: dict[str, Any]


@dataclass(frozen=True)
class SigningMaterial:
    profile_bytes: bytes
    profile_plist: dict[str, Any]
    profile_certs: dict[str, CertInfo]
    xcent_bytes: bytes
    xcent_entitlements: dict[str, Any]
    polar_pin: PolarPin
    identity_sha1: str
    extensions: dict[str, TargetSigningMaterial] = field(default_factory=dict)


def load_polar_pin(ctx: RuntimeConfig, redactor: Redactor) -> PolarPin:
    pin_path = ctx.effective_polar_pin_path()
    raw = read_safe_file(
        pin_path,
        ctx,
        max_bytes=64 * 1024,
        strict_private_mode=True,
        label="polar-device.json",
    )
    try:
        data = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise ReleaseError("polar_config_invalid", "polar-device.json is not valid JSON")
    if not isinstance(data, dict):
        raise ReleaseError("polar_config_invalid", "polar-device.json must be a JSON object")
    allowed_keys = {"schema", "deviceName", "udid", "coreDeviceIdentifier", "platform", "deviceClass"}
    unknown = set(data.keys()) - allowed_keys
    if unknown:
        raise ReleaseError("polar_config_invalid", "polar-device.json contains unexpected fields")
    if data.get("schema") != SCHEMA_POLAR_CONFIG:
        raise ReleaseError("polar_config_invalid", "polar-device.json has unsupported schema")
    if data.get("deviceName") != ALLOWED_DEVICE_NAME:
        raise ReleaseError("polar_config_invalid", "polar-device.json must pin Polar only")
    if data.get("platform") != "iOS" or data.get("deviceClass") != "iPhone":
        raise ReleaseError("polar_config_invalid", "polar-device.json must pin an iOS iPhone")
    udid = data.get("udid")
    if not isinstance(udid, str) or not UDID_RE.match(udid):
        raise ReleaseError("polar_config_invalid", "polar-device.json has missing or invalid pinned device ID")
    redactor.register(udid)
    core_id = data.get("coreDeviceIdentifier")
    if not isinstance(core_id, str) or not UUID_RE.match(core_id):
        raise ReleaseError(
            "polar_config_invalid",
            "polar-device.json requires a valid pinned coreDeviceIdentifier UUID",
        )
    redactor.register(core_id)
    return PolarPin(device_name=ALLOWED_DEVICE_NAME, udid=udid, core_device_identifier=core_id)


def validate_app_entitlements(
    entitlements: Any,
    *,
    source: str,
    target_bundle_id: str = BUNDLE_ID,
    required_app_groups: tuple[str, ...] = (),
    required_keychain_access_groups: tuple[str, ...] = (),
    requires_autofill_credential_provider: bool = False,
    allow_false_get_task_allow: bool = True,
) -> dict[str, Any]:
    """Enforce exact allowed entitlements for an approved iOS app or `.appex` extension."""
    if not isinstance(entitlements, dict):
        raise ReleaseError("entitlements_invalid", f"{source} entitlements must be a plist dictionary")
    app_identifier = f"{TEAM_ID}.{target_bundle_id}"
    effective_kag = list(required_keychain_access_groups) if required_keychain_access_groups else [app_identifier]
    required: dict[str, Any] = {
        "application-identifier": app_identifier,
        "com.apple.developer.team-identifier": TEAM_ID,
        "keychain-access-groups": effective_kag,
    }
    if required_app_groups:
        required["com.apple.security.application-groups"] = list(required_app_groups)
    if requires_autofill_credential_provider:
        required[AUTOFILL_CREDENTIAL_PROVIDER_ENTITLEMENT] = True
    allowed_keys = set(required.keys())
    if allow_false_get_task_allow:
        allowed_keys.add("get-task-allow")
    extra = sorted(set(entitlements.keys()) - allowed_keys)
    if extra:
        raise ReleaseError("entitlements_refused", f"{source} contains disallowed entitlement key(s): {', '.join(extra)}")
    for key, expected in required.items():
        if key not in entitlements:
            raise ReleaseError("entitlements_refused", f"{source} is missing required entitlement: {key}")
        actual = entitlements[key]
        if actual != expected or type(actual) is not type(expected):
            raise ReleaseError("entitlements_refused", f"{source} entitlement {key} does not match required policy")
    if "get-task-allow" in entitlements:
        gta = entitlements["get-task-allow"]
        if type(gta) is not bool or gta is not False:
            raise ReleaseError(
                "entitlements_refused",
                f"{source} disallows get-task-allow=true in production Release builds",
            )
    return dict(entitlements)


def decode_and_validate_profile(
    profile_bytes: bytes,
    polar_pin: PolarPin,
    xcent_entitlements: dict[str, Any],
    ctx: RuntimeConfig,
    tmpdir: Path,
    redactor: Redactor,
    *,
    target_bundle_id: str = BUNDLE_ID,
    required_app_groups: tuple[str, ...] = (),
    required_keychain_access_groups: tuple[str, ...] = (),
    requires_autofill_credential_provider: bool = False,
) -> tuple[dict[str, Any], dict[str, CertInfo]]:
    """Decode CMS provisioning profile via Apple security tool and enforce all constraints."""
    app_identifier = f"{TEAM_ID}.{target_bundle_id}"
    effective_kag = required_keychain_access_groups or (app_identifier,)
    staged_profile = tmpdir / f"profile-{os.urandom(4).hex()}.mobileprovision"
    atomic_write_private(staged_profile, profile_bytes)
    res = run_tool([str(ctx.security_bin), "cms", "-D", "-i", str(staged_profile)], ctx, tmpdir)
    if res.returncode != 0 or not res.stdout:
        raise ReleaseError("profile_invalid", "provisioning profile CMS verification failed")
    try:
        plist = plistlib.loads(res.stdout)
    except Exception:
        raise ReleaseError("profile_invalid", "provisioning profile payload is not a valid plist")
    if not isinstance(plist, dict):
        raise ReleaseError("profile_invalid", "provisioning profile payload must be a dictionary")

    # Register sensitive profile metadata with redactor immediately
    for sensitive_key in ("UUID", "Name", "AppIDName"):
        val = plist.get(sensitive_key)
        if isinstance(val, str):
            redactor.register(val)
    provisioned = plist.get("ProvisionedDevices")
    if isinstance(provisioned, list):
        for dev in provisioned:
            if isinstance(dev, str):
                redactor.register(dev)

    # Team & App ID prefix
    team_ids = plist.get("TeamIdentifier")
    if not isinstance(team_ids, list) or team_ids != [TEAM_ID]:
        raise ReleaseError("profile_refused", "provisioning profile team does not match required team")
    prefixes = plist.get("ApplicationIdentifierPrefix")
    if not isinstance(prefixes, list) or TEAM_ID not in prefixes:
        raise ReleaseError("profile_refused", "provisioning profile ApplicationIdentifierPrefix does not match team")

    # Never Enterprise / In-House / macOS-only
    if plist.get("ProvisionsAllDevices") is True:
        raise ReleaseError("profile_refused", "enterprise ProvisionsAllDevices profiles are not allowed")
    platforms = plist.get("Platform")
    if platforms is not None:
        if not isinstance(platforms, list) or "iOS" not in platforms:
            raise ReleaseError("profile_refused", "provisioning profile is not eligible for iOS")

    # Validity dates
    now = ctx.now()
    created = parse_utc_timestamp(plist.get("CreationDate"), "profile.CreationDate")
    expires = parse_utc_timestamp(plist.get("ExpirationDate"), "profile.ExpirationDate")
    if created > now + timedelta(seconds=MAX_CLOCK_SKEW_SECONDS):
        raise ReleaseError("profile_not_yet_valid", "provisioning profile creation date is in the future")
    if expires <= now + timedelta(seconds=MIN_VALIDITY_MARGIN_SECONDS):
        raise ReleaseError("profile_expired", "provisioning profile is expired or expiring imminently")

    # Polar eligibility
    if not isinstance(provisioned, list) or not provisioned or not all(isinstance(d, str) for d in provisioned):
        raise ReleaseError("profile_ineligible", "provisioning profile has no ProvisionedDevices list")
    if polar_pin.udid not in provisioned:
        raise ReleaseError("profile_ineligible", "provisioning profile does not authorize pinned Polar device")

    # Profile entitlements
    p_ent = plist.get("Entitlements")
    if not isinstance(p_ent, dict):
        raise ReleaseError("profile_entitlements_invalid", "provisioning profile has no Entitlements dictionary")
    if p_ent.get("beta-reports-active") is True:
        raise ReleaseError("profile_refused", "TestFlight/App Store beta-reports-active profiles are not allowed")
    allowed_profile_keys = set(ALLOWED_PROFILE_ENTITLEMENT_KEYS)
    if required_app_groups:
        allowed_profile_keys.add("com.apple.security.application-groups")
    if requires_autofill_credential_provider:
        allowed_profile_keys.add(AUTOFILL_CREDENTIAL_PROVIDER_ENTITLEMENT)
    extra_keys = sorted(set(p_ent.keys()) - allowed_profile_keys)
    if extra_keys:
        raise ReleaseError(
            "profile_entitlements_refused",
            f"provisioning profile grants unexpected entitlement(s): {', '.join(extra_keys)}",
        )
    if p_ent.get("application-identifier") != app_identifier:
        raise ReleaseError("profile_entitlements_refused", "provisioning profile application-identifier mismatch")
    if p_ent.get("com.apple.developer.team-identifier") != TEAM_ID:
        raise ReleaseError("profile_entitlements_refused", "provisioning profile team-identifier mismatch")
    p_kag = p_ent.get("keychain-access-groups")
    if (
        not isinstance(p_kag, list)
        or not p_kag
        or not all(
            isinstance(g, str) and (g.startswith(f"{TEAM_ID}.") or g in PROFILE_ONLY_KEYCHAIN_GROUPS)
            for g in p_kag
        )
        or not (f"{TEAM_ID}.*" in p_kag or all(g in p_kag for g in effective_kag))
    ):
        raise ReleaseError("profile_entitlements_refused", "provisioning profile keychain-access-groups mismatch")
    if required_app_groups:
        p_groups = p_ent.get("com.apple.security.application-groups")
        if (
            not isinstance(p_groups, list)
            or not p_groups
            or not all(isinstance(g, str) and g.startswith("group.") for g in p_groups)
            or not set(required_app_groups).issubset(set(p_groups))
        ):
            raise ReleaseError(
                "profile_entitlements_refused",
                "provisioning profile com.apple.security.application-groups does not grant required app group(s)",
            )
    if requires_autofill_credential_provider:
        p_autofill = p_ent.get(AUTOFILL_CREDENTIAL_PROVIDER_ENTITLEMENT)
        if type(p_autofill) is not bool or p_autofill is not True:
            raise ReleaseError(
                "profile_entitlements_refused",
                "provisioning profile does not grant required autofill-credential-provider entitlement",
            )
    if "get-task-allow" in p_ent and type(p_ent["get-task-allow"]) is not bool:
        raise ReleaseError("profile_entitlements_refused", "provisioning profile get-task-allow must be boolean")
    if xcent_entitlements.get("get-task-allow") is True and p_ent.get("get-task-allow") is not True:
        raise ReleaseError("profile_entitlements_refused", "entitlements request get-task-allow not granted by profile")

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
        if info.ou != TEAM_ID:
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
    *,
    app: AppProfile = COMMANDER_PROFILE,
) -> str:
    """Find the single valid Apple Development identity in login keychain matching the profile(s)."""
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
        if cert is None:
            continue
        # Note: Apple Development cert CN carries the member ID in parentheses, while Team ID
        # is in subject.OU (already enforced in cert.ou == TEAM_ID). Require exact CN match too.
        if cert.cn != label:
            continue
        if sha1 not in seen_sha1:
            seen_sha1.add(sha1)
            matched.append(sha1)

    if len(matched) == 0:
        raise ReleaseError(
            "identity_unavailable",
            f"no valid Apple Development signing identity in existing login keychain matches {app.outer_profile_filename}",
        )
    if len(matched) > 1:
        raise ReleaseError(
            "identity_unavailable",
            f"multiple Apple Development signing identities in login keychain match {app.outer_profile_filename}; refusing ambiguity",
        )
    return matched[0]


def _load_target_signing_material(
    *,
    bundle_id: str,
    profile_filename: str,
    xcent_filename: str,
    required_app_groups: tuple[str, ...],
    required_keychain_access_groups: tuple[str, ...],
    requires_autofill_credential_provider: bool,
    allow_false_get_task_allow: bool,
    polar_pin: PolarPin,
    ctx: RuntimeConfig,
    tmpdir: Path,
    redactor: Redactor,
    app: AppProfile,
) -> TargetSigningMaterial:
    xcent_path = ctx.config_dir / xcent_filename
    if not xcent_path.exists() and not xcent_path.is_symlink():
        raise ReleaseError(
            "entitlements_missing",
            f"required release entitlements file {xcent_filename} is missing in ~/.config/{app.signing_config_dir}",
        )
    xcent_bytes = read_safe_file(
        xcent_path,
        ctx,
        max_bytes=MAX_CONFIG_BYTES,
        strict_private_mode=True,
        label=xcent_filename,
    )
    try:
        xcent_raw = plistlib.loads(xcent_bytes)
    except Exception:
        raise ReleaseError("entitlements_invalid", f"{xcent_filename} is not a valid plist")
    xcent_entitlements = validate_app_entitlements(
        xcent_raw,
        source=xcent_filename,
        target_bundle_id=bundle_id,
        required_app_groups=required_app_groups,
        required_keychain_access_groups=required_keychain_access_groups,
        requires_autofill_credential_provider=requires_autofill_credential_provider,
        allow_false_get_task_allow=allow_false_get_task_allow,
    )

    profile_path = ctx.config_dir / profile_filename
    if not profile_path.exists() and not profile_path.is_symlink():
        raise ReleaseError(
            "profile_missing",
            f"required provisioning profile {profile_filename} is missing in ~/.config/{app.signing_config_dir}; install it before releasing {app.display_name}",
        )
    profile_bytes = read_safe_file(
        profile_path,
        ctx,
        max_bytes=MAX_CONFIG_BYTES,
        strict_private_mode=True,
        label=profile_filename,
    )
    profile_plist, profile_certs = decode_and_validate_profile(
        profile_bytes,
        polar_pin,
        xcent_entitlements,
        ctx,
        tmpdir,
        redactor,
        target_bundle_id=bundle_id,
        required_app_groups=required_app_groups,
        required_keychain_access_groups=required_keychain_access_groups,
        requires_autofill_credential_provider=requires_autofill_credential_provider,
    )
    return TargetSigningMaterial(
        bundle_id=bundle_id,
        profile_filename=profile_filename,
        xcent_filename=xcent_filename,
        profile_bytes=profile_bytes,
        profile_plist=profile_plist,
        profile_certs=profile_certs,
        xcent_bytes=xcent_bytes,
        xcent_entitlements=xcent_entitlements,
    )


def load_signing_material(
    ctx: RuntimeConfig,
    tmpdir: Path,
    redactor: Redactor,
    *,
    app: AppProfile = COMMANDER_PROFILE,
) -> SigningMaterial:
    if not ctx.config_dir.exists() and not ctx.config_dir.is_symlink():
        raise ReleaseError(
            "config_missing",
            f"required signing config directory ~/.config/{app.signing_config_dir} is missing",
        )
    verify_private_dir(ctx.config_dir, ctx, create=False)
    polar_pin_path = ctx.effective_polar_pin_path()
    if polar_pin_path.parent != ctx.config_dir:
        verify_private_dir(polar_pin_path.parent, ctx, create=False)
    polar_pin = load_polar_pin(ctx, redactor)

    outer = _load_target_signing_material(
        bundle_id=app.bundle_id,
        profile_filename=app.outer_profile_filename,
        xcent_filename=app.outer_xcent_filename,
        required_app_groups=app.required_app_groups,
        required_keychain_access_groups=app.effective_keychain_access_groups(),
        requires_autofill_credential_provider=app.requires_autofill_credential_provider,
        allow_false_get_task_allow=app.allow_false_get_task_allow,
        polar_pin=polar_pin,
        ctx=ctx,
        tmpdir=tmpdir,
        redactor=redactor,
        app=app,
    )

    ext_materials: dict[str, TargetSigningMaterial] = {}
    common_certs: dict[str, CertInfo] = dict(outer.profile_certs)
    for ext in app.extensions:
        ext_mat = _load_target_signing_material(
            bundle_id=ext.bundle_id,
            profile_filename=ext.profile_filename,
            xcent_filename=ext.xcent_filename,
            required_app_groups=ext.required_app_groups,
            required_keychain_access_groups=ext.effective_keychain_access_groups(),
            requires_autofill_credential_provider=ext.requires_autofill_credential_provider,
            allow_false_get_task_allow=app.allow_false_get_task_allow,
            polar_pin=polar_pin,
            ctx=ctx,
            tmpdir=tmpdir,
            redactor=redactor,
            app=app,
        )
        ext_materials[ext.bundle_rel_path] = ext_mat
        common_certs = {
            sha1: cert
            for sha1, cert in common_certs.items()
            if sha1 in ext_mat.profile_certs
        }
    if not common_certs:
        raise ReleaseError(
            "profile_no_valid_certificate",
            f"provisioning profiles for {app.display_name} and its extensions share no active Apple Development certificate",
        )

    identity_sha1 = match_login_keychain_identity(common_certs, ctx, tmpdir, redactor, app=app)
    return SigningMaterial(
        profile_bytes=outer.profile_bytes,
        profile_plist=outer.profile_plist,
        profile_certs=outer.profile_certs,
        xcent_bytes=outer.xcent_bytes,
        xcent_entitlements=outer.xcent_entitlements,
        polar_pin=polar_pin,
        identity_sha1=identity_sha1,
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
    release_id: str
    created_at: datetime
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
    app: AppProfile = COMMANDER_PROFILE,
) -> ReleaseEvidence:
    if not HEX64_RE.match(expected_sha256):
        raise ReleaseError("invalid_arguments", "--expected-sha256 must be a 64-character lowercase hex SHA-256")
    if expected_evidence_sha256 is not None and not HEX64_RE.match(expected_evidence_sha256):
        raise ReleaseError("invalid_arguments", "--expected-evidence-sha256 must be a 64-character lowercase hex SHA-256")

    raw = read_safe_file(
        evidence_path,
        ctx,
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

    base_top_keys = {"schema", "release_id", "created_at", "source", "checks", "artifact"}
    keys = set(data.keys())
    if app.slug == "commander":
        if keys not in (base_top_keys, base_top_keys | {"app"}):
            raise ReleaseError("evidence_invalid", "release evidence has missing or unexpected top-level fields")
        if "app" in data and data.get("app") != app.slug:
            raise ReleaseError("evidence_invalid", f"release evidence app must be {app.slug}")
    else:
        if keys != base_top_keys | {"app"}:
            raise ReleaseError("evidence_invalid", "release evidence has missing or unexpected top-level fields")
        if data.get("app") != app.slug:
            raise ReleaseError("evidence_invalid", f"release evidence app must be {app.slug}")
    if data.get("schema") != SCHEMA_EVIDENCE:
        raise ReleaseError("evidence_invalid", "release evidence schema is unsupported")

    release_id = data.get("release_id")
    if not isinstance(release_id, str) or not RELEASE_ID_RE.match(release_id):
        raise ReleaseError("evidence_invalid", "release evidence release_id is invalid")

    created_at = parse_utc_timestamp(data.get("created_at"), "evidence.created_at")
    now = ctx.now()
    if created_at > now + timedelta(seconds=MAX_CLOCK_SKEW_SECONDS):
        raise ReleaseError("evidence_future", "release evidence created_at is in the future")
    if now - created_at > timedelta(seconds=MAX_EVIDENCE_AGE_SECONDS):
        raise ReleaseError("evidence_stale", "release evidence is older than allowed freshness window")

    # Source
    source = data.get("source")
    if not isinstance(source, dict):
        raise ReleaseError("evidence_invalid", "release evidence source must be an object")
    if source.get("repository") != app.repository:
        raise ReleaseError("source_refused", f"release evidence repository is not {app.repository}")
    if source.get("ref") != ALLOWED_REF:
        raise ReleaseError("source_refused", "release evidence ref must be refs/heads/main")
    commit = source.get("commit")
    if not isinstance(commit, str) or not HEX40_RE.match(commit):
        raise ReleaseError("source_refused", "release evidence commit must be a full 40-char lowercase hex SHA")
    if source.get("scheme") != app.scheme:
        raise ReleaseError("source_refused", f"release evidence scheme must be {app.scheme}")
    if source.get("configuration") != ALLOWED_CONFIGURATION:
        raise ReleaseError("source_refused", "release evidence configuration must be Release")
    if source.get("project_path") != app.project_path:
        raise ReleaseError("source_refused", f"release evidence project_path must be {app.project_path}")
    ci_artifact_id = source.get("ci_artifact_id")
    if type(ci_artifact_id) is not int or ci_artifact_id <= 0:
        raise ReleaseError("source_refused", "release evidence ci_artifact_id must be a positive integer")
    ci_unsigned_sha256 = source.get("ci_unsigned_sha256")
    if not isinstance(ci_unsigned_sha256, str) or not HEX64_RE.match(ci_unsigned_sha256):
        raise ReleaseError("source_refused", "release evidence ci_unsigned_sha256 must be a 64-char lowercase hex SHA-256")
    build_host = source.get("build_host")
    if not isinstance(build_host, str) or not BUILD_HOST_RE.match(build_host):
        raise ReleaseError("source_refused", "release evidence build_host is invalid")
    if build_host.lower() == ALLOWED_HOST:
        raise ReleaseError("source_refused", "unsigned build evidence must not claim signing host nick as build host")

    # Checks
    checks = data.get("checks")
    if not isinstance(checks, dict):
        raise ReleaseError("checks_refused", "release evidence checks must be an object")
    if checks.get("ci_verified") is not True:
        raise ReleaseError("checks_refused", "release evidence does not certify ci_verified=true")
    if checks.get("required_checks_passed") is not True:
        raise ReleaseError("checks_refused", "release evidence does not certify required_checks_passed=true")
    if checks.get("xcode_tests_passed") is not True:
        raise ReleaseError("checks_refused", "release evidence does not certify xcode_tests_passed=true")
    if checks.get("ci_workflow") != ALLOWED_CI_WORKFLOW:
        raise ReleaseError("checks_refused", "release evidence ci_workflow is not .github/workflows/ci.yml")
    if checks.get("ci_head_sha") != commit:
        raise ReleaseError("checks_refused", "release evidence ci_head_sha does not match source.commit")
    ci_run_id = checks.get("ci_run_id")
    if type(ci_run_id) is not int or ci_run_id <= 0:
        raise ReleaseError("checks_refused", "release evidence ci_run_id must be a positive integer")
    ci_run_attempt = checks.get("ci_run_attempt")
    if type(ci_run_attempt) is not int or ci_run_attempt <= 0:
        raise ReleaseError("checks_refused", "release evidence ci_run_attempt must be a positive integer")

    # Artifact
    artifact = data.get("artifact")
    if not isinstance(artifact, dict):
        raise ReleaseError("evidence_invalid", "release evidence artifact must be an object")
    if artifact.get("bundle_name") != app.bundle_name:
        raise ReleaseError("artifact_refused", f"release evidence bundle_name must be {app.bundle_name}")
    if artifact.get("bundle_id") != app.bundle_id:
        raise ReleaseError("artifact_refused", f"release evidence bundle_id must be {app.bundle_id}")
    if artifact.get("signed") is not False:
        raise ReleaseError("artifact_refused", "release evidence must declare unsigned input (signed=false)")

    filename = artifact.get("filename")
    if not isinstance(filename, str) or "/" in filename or "\\" in filename or not filename.endswith(".zip"):
        raise ReleaseError("artifact_refused", "release evidence artifact filename is invalid")

    marketing_version = artifact.get("marketing_version")
    parse_marketing_version(marketing_version)
    build_number = artifact.get("build_number")
    parse_build_number(build_number)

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
        release_id=release_id,
        created_at=created_at,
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


# ---- Strict raw-ZIP parser & iOS Conn.app content validator -----------------

@dataclass(frozen=True)
class ZipMember:
    path: str
    kind: str  # "file" | "dir"
    mode: int
    size: int
    data: bytes | None = None


def parse_and_validate_zip(
    zip_bytes: bytes,
    *,
    allow_signed_artifacts: bool,
    app: AppProfile = COMMANDER_PROFILE,
) -> list[ZipMember]:
    """Inspect raw ZIP bytes directly before any extraction; reject unsafe structures."""
    if len(zip_bytes) < 22 or len(zip_bytes) > MAX_ARCHIVE_BYTES:
        raise ReleaseError("archive_unsafe", "ZIP archive size is out of bounds")

    # Locate End of Central Directory (no trailing garbage past comment)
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

        # Verify local file header consistency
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
            allow_signed_artifacts=allow_signed_artifacts,
            app=app,
        )
        members.append(ZipMember(path=norm_path, kind=kind, mode=perm_mode, size=uncomp_size, data=data))

    if at != eocd:
        raise ReleaseError("archive_unsafe", "unexpected bytes between central directory and EOCD")
    return members


def _validate_bundle_member_policy(
    path: str,
    kind: str,
    mode: int,
    data: bytes | None,
    *,
    allow_signed_artifacts: bool,
    app: AppProfile = COMMANDER_PROFILE,
) -> None:
    """Enforce approved iOS bundle layout: optional declared `PlugIns/*.appex` and pure top-level `.bundle`."""
    parts = PurePosixPath(path).parts
    if len(parts) == 1:
        if path != app.bundle_name or kind != "dir":
            raise ReleaseError("archive_unsafe", f"archive root must be {app.bundle_name} directory")
        return

    top = parts[1].lower()
    if top == "_codesignature":
        if not allow_signed_artifacts:
            raise ReleaseError("archive_unsafe", "unsigned input must not contain _CodeSignature")
        if path not in (app.code_signature_dir, app.code_resources_path):
            raise ReleaseError("archive_unsafe", f"unexpected file inside _CodeSignature: {path}")
        if kind == "file" and (mode & 0o111) != 0:
            raise ReleaseError("archive_unsafe", "_CodeSignature/CodeResources must not be executable")
        return

    if top == "plugins":
        if not app.extensions:
            raise ReleaseError("nested_code_refused", f"disallowed bundle directory inside {app.bundle_name}: {parts[1]}")
        if parts[1] != "PlugIns":
            raise ReleaseError("nested_code_refused", f"unexpected PlugIns casing in {app.bundle_name}: {parts[1]}")
        if len(parts) == 2:
            if kind != "dir":
                raise ReleaseError("nested_code_refused", "PlugIns must be a directory")
            return
        ext = app.extension_by_name(parts[2])
        if ext is None:
            raise ReleaseError("nested_code_refused", f"undeclared extension inside PlugIns: {path}")
        if len(parts) == 3:
            if kind != "dir":
                raise ReleaseError("nested_code_refused", f"declared extension must be a directory: {path}")
            return
        ext_prefix = f"{app.bundle_name}/{ext.bundle_rel_path}"
        ext_top = parts[3].lower()
        if ext_top == "_codesignature":
            if not allow_signed_artifacts:
                raise ReleaseError("archive_unsafe", f"unsigned input must not contain {ext.bundle_name}/_CodeSignature")
            if path not in (f"{ext_prefix}/_CodeSignature", f"{ext_prefix}/_CodeSignature/CodeResources"):
                raise ReleaseError("archive_unsafe", f"unexpected file inside {ext.bundle_name}/_CodeSignature: {path}")
            if kind == "file" and (mode & 0o111) != 0:
                raise ReleaseError("archive_unsafe", f"{ext.bundle_name}/_CodeSignature/CodeResources must not be executable")
            return
        if ext_top in FORBIDDEN_TOP_DIRS:
            raise ReleaseError("nested_code_refused", f"disallowed directory inside {ext.bundle_name}: {parts[3]}")
        ext_segs = parts[3:]
        ext_dir_depth = len(ext_segs) if kind == "dir" else len(ext_segs) - 1
        for seg_idx, seg in enumerate(ext_segs):
            low = seg.lower()
            if low == "_codesignature":
                raise ReleaseError(
                    "archive_unsafe",
                    f"disallowed nested _CodeSignature inside {ext.bundle_name}: {path}",
                )
            if low.endswith(".bundle"):
                if not (seg_idx == 0 and seg_idx < ext_dir_depth and seg in ext.allowed_resource_bundles):
                    raise ReleaseError("nested_code_refused", f"disallowed .bundle inside {ext.bundle_name}: {path}")
            for suffix in FORBIDDEN_CODE_BUNDLE_SUFFIXES:
                if low.endswith(suffix):
                    raise ReleaseError("nested_code_refused", f"unexpected nested code bundle in {ext.bundle_name}: {path}")
        if kind == "file":
            low_name = parts[-1].lower()
            if path == f"{ext_prefix}/embedded.mobileprovision":
                if not allow_signed_artifacts:
                    raise ReleaseError("archive_unsafe", f"unsigned input must not contain {ext.bundle_name}/embedded.mobileprovision")
                if (mode & 0o111) != 0:
                    raise ReleaseError("archive_unsafe", "embedded.mobileprovision must not be executable")
                return
            is_allowed_ext_js = len(ext_segs) == 1 and ext_segs[0] in ext.allowed_top_level_js
            if not is_allowed_ext_js:
                for suffix in FORBIDDEN_FILE_SUFFIXES:
                    if low_name.endswith(suffix):
                        raise ReleaseError("nested_code_refused", f"forbidden file type inside {ext.bundle_name}: {path}")
            if path == f"{ext_prefix}/{ext.executable_name}":
                if (mode & 0o111) == 0:
                    raise ReleaseError("archive_unsafe", f"{ext_prefix}/{ext.executable_name} executable lacks execute permission")
                return
            if (mode & 0o111) != 0:
                raise ReleaseError("nested_code_refused", f"unexpected executable file inside {ext.bundle_name}: {path}")
            if data is not None:
                for magic in FORBIDDEN_MAGIC_PREFIXES:
                    if data.startswith(magic):
                        raise ReleaseError("nested_code_refused", f"unexpected executable/binary content at {path}")
        return

    if top in FORBIDDEN_TOP_DIRS:
        raise ReleaseError("nested_code_refused", f"disallowed bundle directory inside {app.bundle_name}: {parts[1]}")

    # Check every component below <App>.app/ for nested code bundle suffixes and .bundle placement.
    dir_depth = len(parts) if kind == "dir" else len(parts) - 1
    for idx, seg in enumerate(parts[1:], start=2):
        low = seg.lower()
        if low.endswith(".bundle") and not (idx == 2 and idx <= dir_depth):
            raise ReleaseError("nested_code_refused", f"disallowed .bundle location inside {app.bundle_name}: {path}")
        if low == "_codesignature":
            raise ReleaseError("archive_unsafe", f"disallowed nested _CodeSignature inside {app.bundle_name}: {path}")
        for suffix in FORBIDDEN_CODE_BUNDLE_SUFFIXES:
            if low.endswith(suffix):
                raise ReleaseError("nested_code_refused", f"unexpected nested code bundle in {app.bundle_name}: {path}")

    if kind == "file":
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

        # Every non-main file must be non-executable pure data (no nested binaries or scripts)
        if (mode & 0o111) != 0:
            raise ReleaseError("nested_code_refused", f"unexpected executable file inside {app.bundle_name}: {path}")
        if data is not None:
            for magic in FORBIDDEN_MAGIC_PREFIXES:
                if data.startswith(magic):
                    raise ReleaseError("nested_code_refused", f"unexpected executable/binary content at {path}")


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


def inspect_ios_arm64_macho(data: bytes, *, require_ios_platform: bool = True) -> MachOLayout:
    """Validate thin arm64 iOS MH_EXECUTE Mach-O header and load commands."""
    if len(data) < 32:
        raise ReleaseError("macho_invalid", "Conn executable is too small to be a Mach-O binary")
    magic, cputype, cpusubtype, filetype, ncmds, sizeofcmds, _flags, _reserved = struct.unpack_from("<IIIIIIII", data, 0)
    if magic != MH_MAGIC_64:
        raise ReleaseError("macho_invalid", "Conn executable must be a thin 64-bit little-endian Mach-O")
    if cputype != CPU_TYPE_ARM64:
        raise ReleaseError("macho_invalid", "Conn executable must target arm64")
    if (cpusubtype & 0x00FFFFFF) != CPU_SUBTYPE_ARM64_ALL:
        raise ReleaseError("macho_invalid", "Conn executable must use standard arm64 subtype")
    if filetype != MH_EXECUTE:
        raise ReleaseError("macho_invalid", "Conn executable must be MH_EXECUTE")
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
                raise ReleaseError("macho_wrong_platform", "Conn executable targets simulator or macOS instead of iOS device")
            if platform == PLATFORM_IOS:
                has_ios_platform = True

        elif cmd == LC_VERSION_MIN_IPHONEOS:
            has_ios_platform = True

        pos += cmdsize

    if pos != end_cmds:
        raise ReleaseError("macho_invalid", "Mach-O sizeofcmds mismatch")
    if require_ios_platform and not has_ios_platform:
        raise ReleaseError("macho_wrong_platform", "Conn executable lacks iOS device platform load command")
    if linkedit is None:
        raise ReleaseError("macho_invalid", "Conn executable lacks __LINKEDIT segment")

    # Verify non-overlapping VM ranges and __LINKEDIT ending at EOF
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
) -> None:
    """Prove the signed executable differs from unsigned ONLY in its code signature
    (plus Apple's proven 16 KiB __LINKEDIT.vmsize rounding when crossing a page boundary)."""
    if unsigned_stripped == signed_stripped:
        return

    u_layout = inspect_ios_arm64_macho(unsigned_orig, require_ios_platform=True)
    s_layout = inspect_ios_arm64_macho(signed_orig, require_ios_platform=True)
    if len(unsigned_stripped) != len(signed_stripped):
        raise ReleaseError("signed_diff_refused", "signed Conn executable differs beyond its signature (length)")

    if u_layout.linkedit_cmd_offset != s_layout.linkedit_cmd_offset:
        raise ReleaseError("signed_diff_refused", "signed Conn executable differs beyond its signature (layout)")

    # Validate each original's __LINKEDIT.vmsize equals its filesize rounded up to 16 KiB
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

    # Every byte outside the 8-byte __LINKEDIT.vmsize field must match identically
    vmsize_off = u_layout.linkedit_cmd_offset + 32
    if (
        unsigned_stripped[:vmsize_off] != signed_stripped[:vmsize_off]
        or unsigned_stripped[vmsize_off + 8 :] != signed_stripped[vmsize_off + 8 :]
    ):
        raise ReleaseError("signed_diff_refused", "signed Conn executable differs beyond its signature")

    u_str_vm = struct.unpack_from("<Q", unsigned_stripped, vmsize_off)[0]
    s_str_vm = struct.unpack_from("<Q", signed_stripped, vmsize_off)[0]
    if u_str_vm != u_layout.linkedit_vmsize or s_str_vm != s_layout.linkedit_vmsize:
        raise ReleaseError("signed_diff_refused", "stripped __LINKEDIT.vmsize does not match retained rounding")


# ---- Real Info.plist validation ---------------------------------------------

def validate_info_plist(
    plist_bytes: bytes,
    expected_version: str,
    expected_build: str,
    *,
    app: AppProfile = COMMANDER_PROFILE,
) -> dict[str, Any]:
    try:
        info = plistlib.loads(plist_bytes)
    except Exception:
        raise ReleaseError("info_plist_invalid", f"{app.info_plist_path} is not a valid plist")
    if not isinstance(info, dict):
        raise ReleaseError("info_plist_invalid", f"{app.info_plist_path} must be a dictionary")
    if "NSExtension" in info:
        raise ReleaseError("nested_code_refused", f"{app.info_plist_path} must not declare NSExtension")
    if info.get("CFBundleIdentifier") != app.bundle_id:
        raise ReleaseError("info_plist_mismatch", f"Info.plist CFBundleIdentifier does not match {app.bundle_id}")
    if info.get("CFBundleExecutable") != app.executable_name:
        raise ReleaseError("info_plist_mismatch", f"Info.plist CFBundleExecutable must be {app.executable_name}")
    if info.get("CFBundlePackageType") != "APPL":
        raise ReleaseError("info_plist_mismatch", "Info.plist CFBundlePackageType must be APPL")
    if info.get("CFBundleDisplayName") != app.display_name:
        raise ReleaseError("info_plist_mismatch", f"Info.plist CFBundleDisplayName must be {app.display_name}")
    if info.get("CFBundleShortVersionString") != expected_version:
        raise ReleaseError("info_plist_mismatch", "Info.plist CFBundleShortVersionString does not match release evidence")
    if info.get("CFBundleVersion") != expected_build:
        raise ReleaseError("info_plist_mismatch", "Info.plist CFBundleVersion does not match release evidence")

    platforms = info.get("CFBundleSupportedPlatforms")
    if platforms != ["iPhoneOS"]:
        raise ReleaseError("info_plist_wrong_platform", "Info.plist CFBundleSupportedPlatforms must be ['iPhoneOS']")
    dt_platform = info.get("DTPlatformName")
    if dt_platform is not None and dt_platform != "iphoneos":
        raise ReleaseError("info_plist_wrong_platform", "Info.plist DTPlatformName must be iphoneos")
    device_family = info.get("UIDeviceFamily")
    if device_family is not None:
        if not isinstance(device_family, list) or 1 not in device_family:
            raise ReleaseError("info_plist_wrong_platform", "Info.plist UIDeviceFamily must include iPhone (1)")
    if app.required_vault_keychain_group_plist is not None:
        if info.get("VaultKeychainGroup") != app.required_vault_keychain_group_plist:
            raise ReleaseError(
                "info_plist_mismatch",
                f"Info.plist VaultKeychainGroup must be {app.required_vault_keychain_group_plist}",
            )
    return info


def validate_extension_info_plist(
    plist_bytes: bytes,
    ext: ExtensionProfile,
    expected_version: str,
    expected_build: str,
    *,
    app: AppProfile | None = None,
) -> dict[str, Any]:
    try:
        info = plistlib.loads(plist_bytes)
    except Exception:
        raise ReleaseError("info_plist_invalid", f"{ext.bundle_rel_path}/Info.plist is not a valid plist")
    if not isinstance(info, dict):
        raise ReleaseError("info_plist_invalid", f"{ext.bundle_rel_path}/Info.plist must be a dictionary")
    if info.get("CFBundleIdentifier") != ext.bundle_id:
        raise ReleaseError("info_plist_mismatch", f"{ext.bundle_name} CFBundleIdentifier does not match {ext.bundle_id}")
    if info.get("CFBundleExecutable") != ext.executable_name:
        raise ReleaseError("info_plist_mismatch", f"{ext.bundle_name} CFBundleExecutable must be {ext.executable_name}")
    if info.get("CFBundlePackageType") != "XPC!":
        raise ReleaseError("info_plist_mismatch", f"{ext.bundle_name} CFBundlePackageType must be XPC!")
    if info.get("CFBundleShortVersionString") != expected_version:
        raise ReleaseError("info_plist_mismatch", f"{ext.bundle_name} CFBundleShortVersionString must match host app")
    if info.get("CFBundleVersion") != expected_build:
        raise ReleaseError("info_plist_mismatch", f"{ext.bundle_name} CFBundleVersion must match host app")
    if app is not None and app.required_vault_keychain_group_plist is not None:
        if info.get("VaultKeychainGroup") != app.required_vault_keychain_group_plist:
            raise ReleaseError(
                "info_plist_mismatch",
                f"{ext.bundle_name} VaultKeychainGroup must be {app.required_vault_keychain_group_plist}",
            )
    ns_ext = info.get("NSExtension")
    if not isinstance(ns_ext, dict) or ns_ext.get("NSExtensionPointIdentifier") != ext.extension_point_id:
        raise ReleaseError(
            "info_plist_mismatch",
            f"{ext.bundle_name} NSExtensionPointIdentifier must be {ext.extension_point_id}",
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


# ---- Polar devicectl JSON checks & in-place install -------------------------

@dataclass(frozen=True)
class PolarDevice:
    target_id: str  # CoreDevice UUID (or UDID) passed to devicectl --device, never printed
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


def discover_polar_device(
    polar_pin: PolarPin,
    ctx: RuntimeConfig,
    tmpdir: Path,
    redactor: Redactor,
) -> PolarDevice:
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
        if udid == polar_pin.udid:
            udid_matches.append(dev)
        if isinstance(name, str) and name.lower() == polar_pin.device_name.lower():
            name_matches.append(dev)
        if ident == polar_pin.core_device_identifier:
            core_id_matches.append(dev)

    if len(udid_matches) == 0:
        raise ReleaseError("polar_not_found", "pinned Polar iPhone is not present in devicectl device list")
    if len(udid_matches) > 1:
        raise ReleaseError("polar_ambiguous", "multiple devices match pinned Polar device ID")
    if len(name_matches) > 1:
        raise ReleaseError("polar_ambiguous", "multiple devices are named Polar; refusing ambiguity")
    if len(core_id_matches) != 1:
        raise ReleaseError("polar_ambiguous", "pinned CoreDevice identifier did not uniquely match Polar")

    dev = udid_matches[0]
    props = dev.get("properties") or {}
    hw = props.get("hardware") or {}
    st = props.get("state") or {}
    conn = props.get("connection") or {}

    if dev.get("identifier") != polar_pin.core_device_identifier:
        raise ReleaseError("polar_mismatch", "pinned CoreDevice identifier does not match Polar")
    if st.get("name") != polar_pin.device_name:
        raise ReleaseError("polar_mismatch", "pinned device ID does not match expected device name Polar")
    if st.get("bootState") != "booted":
        raise ReleaseError("polar_unavailable", "Polar is not booted")
    dev_mode = st.get("developerModeStatus")
    if dev_mode is not None:
        enabled = dev_mode.get("enabled") if isinstance(dev_mode, dict) else None
        if not isinstance(enabled, dict) or enabled.get("mode") != 1:
            raise ReleaseError("polar_unavailable", "Polar Developer Mode is not enabled")

    # Real `devicectl list devices --omit-deprecated-fields-in-json` hardware schema:
    # productFamily="iPhone", fidelity="physical", osPlatform="iOS". Require exact fields
    # and refuse any conflicting legacy/mixed values if present.
    if hw.get("udid") != polar_pin.udid:
        raise ReleaseError("polar_mismatch", "pinned device UDID does not match Polar")
    if hw.get("productFamily") != "iPhone":
        raise ReleaseError("polar_mismatch", "pinned device productFamily is not iPhone")
    if hw.get("fidelity") != "physical":
        raise ReleaseError("polar_mismatch", "pinned device fidelity is not physical")
    if hw.get("osPlatform") != "iOS":
        raise ReleaseError("polar_mismatch", "pinned device osPlatform is not iOS")
    if "deviceType" in hw and hw.get("deviceType") != "iPhone":
        raise ReleaseError("polar_mismatch", "pinned device has conflicting deviceType")
    if "reality" in hw and hw.get("reality") != "physical":
        raise ReleaseError("polar_mismatch", "pinned device has conflicting reality")
    if "platform" in hw and hw.get("platform") != "iOS":
        raise ReleaseError("polar_mismatch", "pinned device has conflicting platform")

    if conn.get("pairingState") != "paired":
        raise ReleaseError("polar_unpaired", "Polar is not paired; refusing to pair or prompt")
    # Paired idle Polar over localNetwork may report connection.state == "disconnected" or
    # "connecting" until an exact pinned `device info apps` query wakes the on-demand tunnel.
    conn_state = conn.get("state")
    if conn_state is None and "tunnelState" in conn:
        conn_state = conn.get("tunnelState")
    if conn_state is not None and conn_state not in ("connected", "available", "disconnected", "connecting"):
        raise ReleaseError("polar_unavailable", "Polar connection state is not usable")

    target_id = polar_pin.core_device_identifier
    redactor.register(target_id)
    return PolarDevice(target_id=target_id, device_name=ALLOWED_DEVICE_NAME)


def read_installed_app_on_polar(
    polar: PolarDevice,
    ctx: RuntimeConfig,
    tmpdir: Path,
    *,
    phase: str,
    redactor: Redactor | None = None,
    app: AppProfile = COMMANDER_PROFILE,
) -> InstalledAppInfo:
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
                polar.target_id,
                "--bundle-id",
                app.bundle_id,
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
                f"timed out reading installed app state on Polar ({phase})",
            )
        raise
    if res.returncode != 0:
        raise ReleaseError(
            "post_install_verification_failed" if is_post else "devicectl_info_failed",
            f"failed to read installed app state on Polar ({phase})",
        )
    try:
        result = _parse_devicectl_json(out_json, f"device info apps ({phase})")
    except ReleaseError as exc:
        if is_post:
            raise ReleaseError("post_install_verification_failed", exc.message)
        raise ReleaseError("devicectl_info_failed", exc.message)

    # Enforce concrete pinned CoreDevice identity in the apps response itself.
    resp_device_id = result.get("deviceIdentifier")
    if isinstance(resp_device_id, str) and redactor is not None:
        redactor.register(resp_device_id)
    if resp_device_id != polar.target_id:
        raise ReleaseError(
            "post_install_verification_failed" if is_post else "polar_mismatch",
            f"devicectl apps response deviceIdentifier does not match pinned Polar ({phase})",
        )
    matching_bid = result.get("matchingBundleIdentifier")
    if matching_bid is not None and matching_bid != app.bundle_id:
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

    matches = [a for a in apps if isinstance(a, dict) and a.get("bundleIdentifier") == app.bundle_id]
    unexpected = [a for a in apps if not isinstance(a, dict) or a.get("bundleIdentifier") != app.bundle_id]
    if unexpected:
        raise ReleaseError(
            "post_install_verification_failed" if is_post else "installed_app_ambiguous",
            f"devicectl returned unexpected app entries ({phase})",
        )
    if len(matches) == 0:
        raise ReleaseError(
            "post_install_verification_failed" if is_post else "polar_app_not_installed",
            f"{app.bundle_id} is not installed on Polar ({phase})",
        )
    if len(matches) > 1:
        raise ReleaseError(
            "post_install_verification_failed" if is_post else "installed_app_ambiguous",
            f"multiple entries for {app.bundle_id} on Polar ({phase})",
        )

    entry = matches[0]
    if entry.get("builtByDeveloper") is not True:
        raise ReleaseError(
            "post_install_verification_failed" if is_post else "installed_app_invalid",
            f"installed {app.bundle_id} on Polar does not report builtByDeveloper=true ({phase})",
        )
    ver = entry.get("version")
    build = entry.get("bundleVersion")
    parse_marketing_version(ver)
    parse_build_number(build)
    return InstalledAppInfo(bundle_id=app.bundle_id, version=ver, build_number=build)


def install_app_in_place_on_polar(
    polar: PolarDevice,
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
            polar.target_id,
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
        raise ReleaseError("polar_install_failed", "devicectl device install app failed on Polar")
    _parse_devicectl_json(out_json, "device install app")


# ---- Signing & strict post-signing verification -----------------------------

def _codesign_bundle(
    *,
    target_dir: Path,
    profile_bytes: bytes,
    xcent_bytes: bytes,
    xcent_stage_name: str,
    designated_requirement: str,
    identity_sha1: str,
    label: str,
    ctx: RuntimeConfig,
    stage: Path,
) -> None:
    """Embed verified provisioning profile and sign one `.app` or `.appex` bundle."""
    atomic_write_private(target_dir / "embedded.mobileprovision", profile_bytes)
    os.chmod(target_dir / "embedded.mobileprovision", 0o644)
    staged_xcent = stage / xcent_stage_name
    atomic_write_private(staged_xcent, xcent_bytes)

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
            "--requirements",
            f"=designated => {designated_requirement}",
            str(target_dir),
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
        raise ReleaseError("codesign_failed", f"codesign failed to sign {label} with Apple Development identity")


def _verify_signed_target(
    *,
    unsigned_target: Path,
    verified_target: Path,
    bundle_id: str,
    executable_name: str,
    designated_requirement: str,
    profile_bytes: bytes,
    xcent_filename: str,
    xcent_entitlements: dict[str, Any],
    required_app_groups: tuple[str, ...],
    required_keychain_access_groups: tuple[str, ...],
    requires_autofill_credential_provider: bool,
    allow_false_get_task_allow: bool,
    polar_pin: PolarPin,
    deep: bool,
    label: str,
    strip_prefix: str,
    ctx: RuntimeConfig,
    stage: Path,
    redactor: Redactor,
) -> None:
    """Verify codesign requirement, certificate chain, entitlements, embedded profile, and Mach-O."""
    verify_cmd = [str(ctx.codesign_bin), "--verify", "--strict"]
    if deep:
        verify_cmd.append("--deep")
    verify_cmd.extend([
        "--verbose=2",
        "--test-requirement",
        f"={designated_requirement}",
        str(verified_target),
    ])
    v_res = run_tool(verify_cmd, ctx, stage)
    if v_res.returncode != 0:
        raise ReleaseError("signature_verify_failed", f"codesign strict verification failed on signed {label}")

    d_res = run_tool([str(ctx.codesign_bin), "-dvv", str(verified_target)], ctx, stage)
    if d_res.returncode != 0:
        raise ReleaseError("signature_inspect_failed", f"codesign -dvv inspection failed for {label}")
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
        raise ReleaseError("signature_refused", f"ad-hoc signatures are forbidden ({label})")
    if identifier != bundle_id:
        raise ReleaseError("signature_refused", f"signed bundle identifier does not match {bundle_id}")
    if team != TEAM_ID:
        raise ReleaseError("signature_refused", f"signed bundle TeamIdentifier does not match {TEAM_ID}")
    if (
        len(authorities) < 3
        or not authorities[0].startswith(ALLOWED_IDENTITY_PREFIX)
        or "Apple Worldwide Developer Relations" not in authorities[1]
        or authorities[-1] != "Apple Root CA"
    ):
        raise ReleaseError(
            "signature_refused",
            f"signed {label} does not chain to Apple Development / WWDR / Apple Root CA",
        )

    e_res = run_tool([str(ctx.codesign_bin), "-d", "--entitlements", "-", "--xml", str(verified_target)], ctx, stage)
    if e_res.returncode != 0 or not e_res.stdout:
        raise ReleaseError("entitlements_verify_failed", f"failed to extract entitlements from signed {label}")
    xml_start = e_res.stdout.find(b"<?xml")
    if xml_start == -1:
        raise ReleaseError("entitlements_verify_failed", f"signed {label} produced no XML entitlements plist")
    try:
        signed_ent_raw = plistlib.loads(e_res.stdout[xml_start:])
    except Exception:
        raise ReleaseError("entitlements_verify_failed", f"signed {label} entitlements are not valid XML plist")
    signed_ent = validate_app_entitlements(
        signed_ent_raw,
        source=f"signed {label}",
        target_bundle_id=bundle_id,
        required_app_groups=required_app_groups,
        required_keychain_access_groups=required_keychain_access_groups,
        requires_autofill_credential_provider=requires_autofill_credential_provider,
        allow_false_get_task_allow=allow_false_get_task_allow,
    )
    if signed_ent != xcent_entitlements:
        raise ReleaseError(
            "entitlements_mismatch",
            f"signed {label} entitlements differ from verified {xcent_filename}",
        )

    embedded_path = verified_target / "embedded.mobileprovision"
    if not embedded_path.is_file() or os.path.islink(embedded_path):
        raise ReleaseError("profile_missing_post_sign", f"signed {label} lacks embedded.mobileprovision")
    embedded_bytes = embedded_path.read_bytes()
    if embedded_bytes != profile_bytes:
        raise ReleaseError("profile_mismatch_post_sign", f"{label} embedded.mobileprovision differs from verified local profile")
    decode_and_validate_profile(
        embedded_bytes,
        polar_pin,
        signed_ent,
        ctx,
        stage,
        redactor,
        target_bundle_id=bundle_id,
        required_app_groups=required_app_groups,
        required_keychain_access_groups=required_keychain_access_groups,
        requires_autofill_credential_provider=requires_autofill_credential_provider,
    )

    u_exe = unsigned_target / executable_name
    s_exe = verified_target / executable_name
    u_orig = u_exe.read_bytes()
    s_orig = s_exe.read_bytes()
    inspect_ios_arm64_macho(s_orig, require_ios_platform=True)

    u_strip_path = stage / f"{strip_prefix}-unsigned-exe-strip"
    s_strip_path = stage / f"{strip_prefix}-signed-exe-strip"
    atomic_write_private(u_strip_path, u_orig)
    atomic_write_private(s_strip_path, s_orig)
    for kind_label, p in (("unsigned", u_strip_path), ("signed", s_strip_path)):
        r = run_tool([str(ctx.codesign_bin), "--remove-signature", str(p)], ctx, stage)
        if r.returncode != 0:
            raise ReleaseError("signature_strip_failed", f"codesign --remove-signature failed on {kind_label} {label} executable")
    verify_signed_executable_matches_unsigned(u_orig, s_orig, u_strip_path.read_bytes(), s_strip_path.read_bytes())


def sign_and_verify_bundle(
    unsigned_zip: Path,
    evidence: ReleaseEvidence,
    material: SigningMaterial,
    ctx: RuntimeConfig,
    stage: Path,
    redactor: Redactor,
    *,
    app: AppProfile = COMMANDER_PROFILE,
) -> tuple[Path, Path, str]:
    """Extract, inside-out sign, package, re-extract, and strictly verify `<App>.app` (+ `.appex`).

    Returns `(verified_app_dir, signed_zip_path, signed_zip_sha256)`.
    """
    unsigned_dir = stage / "unsigned"
    signing_dir = stage / "signing"
    verified_dir = stage / "verified"
    for d in (unsigned_dir, signing_dir, verified_dir):
        d.mkdir(mode=0o700)

    # Extract unsigned archive with ditto (no resource forks/xattrs/ACLs)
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

    # Confirm extracted unsigned tree matches evidence file-for-file
    extracted_unsigned = walk_extracted_tree(unsigned_app)
    if set(extracted_unsigned.keys()) != set(evidence.files.keys()):
        raise ReleaseError("extract_mismatch", "extracted unsigned tree does not match release evidence file list")
    for rel, (mode, digest) in extracted_unsigned.items():
        ev_file = evidence.files[rel]
        if digest != ev_file.sha256 or mode != ev_file.mode:
            raise ReleaseError("extract_mismatch", f"extracted unsigned file differs from evidence: {rel}")

    # Copy clean unsigned bundle to signing workspace
    signing_app = signing_dir / app.bundle_name
    cp_res = run_tool(
        [str(ctx.ditto_bin), "--norsrc", "--noextattr", "--noacl", str(unsigned_app), str(signing_app)],
        ctx,
        stage,
    )
    if cp_res.returncode != 0:
        raise ReleaseError("stage_failed", f"failed to copy {app.bundle_name} into signing staging")

    # Inside-out signing: sign each declared `.appex` extension first in deterministic order.
    for ext in app.extensions:
        ext_mat = material.extensions.get(ext.bundle_rel_path)
        if ext_mat is None:
            raise ReleaseError("profile_missing", f"missing signing material for {ext.bundle_name}")
        ext_dir = signing_app / ext.bundle_rel_path
        if not ext_dir.is_dir() or os.path.islink(ext_dir):
            raise ReleaseError("archive_incomplete", f"signing workspace lacks declared extension {ext.bundle_rel_path}")
        _codesign_bundle(
            target_dir=ext_dir,
            profile_bytes=ext_mat.profile_bytes,
            xcent_bytes=ext_mat.xcent_bytes,
            xcent_stage_name=ext.xcent_filename,
            designated_requirement=ext.designated_requirement,
            identity_sha1=material.identity_sha1,
            label=ext.bundle_name,
            ctx=ctx,
            stage=stage,
        )

    # Sign outer host `.app` last so its sealed CodeResources binds the signed `.appex` trees.
    _codesign_bundle(
        target_dir=signing_app,
        profile_bytes=material.profile_bytes,
        xcent_bytes=material.xcent_bytes,
        xcent_stage_name=app.outer_xcent_filename,
        designated_requirement=app.designated_requirement,
        identity_sha1=material.identity_sha1,
        label=app.bundle_name,
        ctx=ctx,
        stage=stage,
    )

    # Package signed `<App>.app` into a deterministic zip archive
    signed_zip = stage / f"{app.archive_prefix}-{evidence.marketing_version}-b{evidence.build_number}-{evidence.commit[:8]}-signed.zip"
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

    # Inspect signed zip bytes BEFORE re-extraction
    parse_and_validate_zip(signed_zip_bytes, allow_signed_artifacts=True, app=app)

    # Re-extract signed zip into fresh verification directory and strict-verify extracted result
    reex_res = run_tool(
        [str(ctx.ditto_bin), "-x", "-k", "--norsrc", "--noextattr", "--noacl", str(signed_zip), str(verified_dir)],
        ctx,
        stage,
    )
    if reex_res.returncode != 0:
        raise ReleaseError("verify_extract_failed", f"failed to re-extract signed {app.bundle_name} archive for verification")
    verified_app = verified_dir / app.bundle_name
    if not verified_app.is_dir() or os.path.islink(verified_app):
        raise ReleaseError("verify_extract_failed", f"re-extracted signed archive lacks {app.bundle_name}")

    verify_extracted_signed_app(
        unsigned_app=unsigned_app,
        verified_app=verified_app,
        unsigned_tree=extracted_unsigned,
        evidence=evidence,
        material=material,
        ctx=ctx,
        stage=stage,
        redactor=redactor,
        app=app,
    )
    return verified_app, signed_zip, signed_zip_sha256


def verify_extracted_signed_app(
    *,
    unsigned_app: Path,
    verified_app: Path,
    unsigned_tree: dict[str, tuple[int, str]],
    evidence: ReleaseEvidence,
    material: SigningMaterial,
    ctx: RuntimeConfig,
    stage: Path,
    redactor: Redactor,
    app: AppProfile = COMMANDER_PROFILE,
) -> None:
    """Strictly verify re-extracted signed `<App>.app` and every declared `.appex`."""
    # 1. Verify each declared `.appex` individually.
    for idx, ext in enumerate(app.extensions):
        ext_mat = material.extensions.get(ext.bundle_rel_path)
        if ext_mat is None:
            raise ReleaseError("profile_missing", f"missing signing material for {ext.bundle_name}")
        unsigned_ext = unsigned_app / ext.bundle_rel_path
        verified_ext = verified_app / ext.bundle_rel_path
        if not verified_ext.is_dir() or os.path.islink(verified_ext):
            raise ReleaseError("verify_extract_failed", f"re-extracted signed archive lacks {ext.bundle_rel_path}")
        _verify_signed_target(
            unsigned_target=unsigned_ext,
            verified_target=verified_ext,
            bundle_id=ext.bundle_id,
            executable_name=ext.executable_name,
            designated_requirement=ext.designated_requirement,
            profile_bytes=ext_mat.profile_bytes,
            xcent_filename=ext.xcent_filename,
            xcent_entitlements=ext_mat.xcent_entitlements,
            required_app_groups=ext.required_app_groups,
            required_keychain_access_groups=ext.effective_keychain_access_groups(),
            requires_autofill_credential_provider=ext.requires_autofill_credential_provider,
            allow_false_get_task_allow=app.allow_false_get_task_allow,
            polar_pin=material.polar_pin,
            deep=False,
            label=ext.bundle_name,
            strip_prefix=f"ext{idx}",
            ctx=ctx,
            stage=stage,
            redactor=redactor,
        )
        validate_extension_info_plist(
            (verified_ext / "Info.plist").read_bytes(),
            ext,
            evidence.marketing_version,
            evidence.build_number,
            app=app,
        )

    # 2. Verify outer `<App>.app` strictly with `--deep`.
    _verify_signed_target(
        unsigned_target=unsigned_app,
        verified_target=verified_app,
        bundle_id=app.bundle_id,
        executable_name=app.executable_name,
        designated_requirement=app.designated_requirement,
        profile_bytes=material.profile_bytes,
        xcent_filename=app.outer_xcent_filename,
        xcent_entitlements=material.xcent_entitlements,
        required_app_groups=app.required_app_groups,
        required_keychain_access_groups=app.effective_keychain_access_groups(),
        requires_autofill_credential_provider=app.requires_autofill_credential_provider,
        allow_false_get_task_allow=app.allow_false_get_task_allow,
        polar_pin=material.polar_pin,
        deep=True,
        label=app.bundle_name,
        strip_prefix="outer",
        ctx=ctx,
        stage=stage,
        redactor=redactor,
    )

    # 3. Post-signing outer Info.plist re-validation
    validate_info_plist(
        (verified_app / "Info.plist").read_bytes(),
        evidence.marketing_version,
        evidence.build_number,
        app=app,
    )

    # 4. Exact tree diff between unsigned and signed bundles
    signed_tree = walk_extracted_tree(verified_app)
    expected_added = {app.embedded_profile_path, app.code_resources_path}
    executable_paths = {app.executable_path}
    for ext in app.extensions:
        ext_prefix = f"{app.bundle_name}/{ext.bundle_rel_path}"
        expected_added.add(f"{ext_prefix}/embedded.mobileprovision")
        expected_added.add(f"{ext_prefix}/_CodeSignature/CodeResources")
        executable_paths.add(f"{ext_prefix}/{ext.executable_name}")
    unsigned_keys = set(unsigned_tree.keys())
    signed_keys = set(signed_tree.keys())
    added = signed_keys - unsigned_keys
    removed = unsigned_keys - signed_keys
    if removed:
        raise ReleaseError("signed_diff_refused", "signed bundle dropped files from unsigned bundle")
    if added != expected_added:
        raise ReleaseError("signed_diff_refused", "signed bundle contains unexpected added files")
    for rel in unsigned_keys:
        if rel in executable_paths:
            continue
        if signed_tree[rel] != unsigned_tree[rel]:
            raise ReleaseError("signed_diff_refused", f"signed bundle modified non-executable file: {rel}")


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
        ctx,
        max_bytes=MAX_CONFIG_BYTES,
        strict_private_mode=True,
        label="state.json",
    )
    try:
        state = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise ReleaseError("state_corrupt", "private release state.json is corrupt; refusing to overwrite")
    if not isinstance(state, dict) or state.get("schema") != SCHEMA_STATE:
        raise ReleaseError("state_corrupt", "private release state.json has unexpected schema")
    state.setdefault("last_good_signed", None)
    state.setdefault("last_verified_install", None)
    state.setdefault("pending_install", None)
    if not isinstance(state.get("operations"), dict):
        state["operations"] = {}
    return state


def save_state(ctx: RuntimeConfig, state: dict[str, Any], redactor: Redactor) -> None:
    # Bound stored operations history
    ops = state.get("operations")
    if isinstance(ops, dict) and len(ops) > MAX_STORED_OPERATIONS:
        ordered = list(ops.items())[-MAX_STORED_OPERATIONS:]
        state["operations"] = dict(ordered)
    safe_state = redactor.scrub_obj(state)
    payload = (json.dumps(safe_state, indent=2, sort_keys=True) + "\n").encode("utf-8")
    atomic_write_private(ctx.state_dir / "state.json", payload)


def retain_signed_archive(
    signed_zip_stage: Path,
    signed_zip_sha256: str,
    evidence: ReleaseEvidence,
    ctx: RuntimeConfig,
    *,
    app: AppProfile = COMMANDER_PROFILE,
) -> Path:
    """Retain the verified signed device app archive + .sha256 privately (mode 0600)."""
    archives_dir = ctx.state_dir / "archives"
    verify_private_dir(archives_dir, ctx, create=True)
    archive_name = f"{app.archive_prefix}-{evidence.marketing_version}-b{evidence.build_number}-{evidence.commit[:8]}-{signed_zip_sha256[:12]}-signed.zip"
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
    p = Path(path_str)
    try:
        data = read_safe_file(p, ctx, max_bytes=MAX_ARCHIVE_BYTES, strict_private_mode=True, label="retained archive")
    except ReleaseError:
        return False
    return hashlib.sha256(data).hexdigest() == expected


# ---- Main release pipeline --------------------------------------------------

def execute_release(
    *,
    artifact_path: Path,
    evidence_path: Path,
    expected_sha256: str,
    expected_evidence_sha256: str | None = None,
    ctx: RuntimeConfig | None = None,
    app_slug: str = "commander",
) -> tuple[int, dict[str, Any]]:
    """Run the full fail-closed iOS signing and Polar in-place install pipeline for `app_slug`."""
    redactor = Redactor()
    old_umask = os.umask(0o077)
    try:
        app = get_app_profile(app_slug)
        runtime = ctx if ctx is not None else RuntimeConfig.production(app_slug)
        return _execute_release_locked(
            artifact_path=artifact_path,
            evidence_path=evidence_path,
            expected_sha256=expected_sha256,
            expected_evidence_sha256=expected_evidence_sha256,
            ctx=runtime,
            redactor=redactor,
            app=app,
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
    app: AppProfile,
) -> tuple[int, dict[str, Any]]:
    # 1. Prepare private state dir and acquire shared exclusive Polar lock (no concurrent installs/races)
    verify_private_dir(ctx.state_dir, ctx, create=True)
    lock_path = ctx.effective_lock_path()
    verify_private_dir(lock_path.parent, ctx, create=True)
    verify_no_symlink_components(lock_path, ctx, allow_missing_leaf=True)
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
                "another Polar iOS release invocation is currently in progress",
                exit_code=EXIT_LOCK_BUSY,
            )

        # Create isolated 0700 staging directory, guaranteed cleaned up on every exit path
        verify_no_symlink_components(ctx.temp_parent, ctx)
        stage = Path(tempfile.mkdtemp(prefix=f"{app.slug}-ios-release.", dir=str(ctx.temp_parent)))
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
                app=app,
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
    app: AppProfile,
) -> tuple[int, dict[str, Any]]:
    # 2. Enforce physical nick signing host
    verify_nick_host(ctx, stage)

    # 3. Load and validate local signing material (profiles, *-Release.xcent, Polar pin, keychain identity)
    material = load_signing_material(ctx, stage, redactor, app=app)

    # 4. Load and validate immutable release evidence
    evidence = load_and_validate_evidence(
        evidence_path=evidence_path,
        expected_sha256=expected_sha256,
        expected_evidence_sha256=expected_evidence_sha256,
        ctx=ctx,
        app=app,
    )

    # 5. Copy pinned unsigned archive into isolated staging and verify exact digest & size (no TOCTOU)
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

    # 6. Pre-extraction raw ZIP inspection, nested-code rejection, Info.plist(s), Mach-O(s), and evidence match
    zip_members = parse_and_validate_zip(
        staged_unsigned_zip.read_bytes(),
        allow_signed_artifacts=False,
        app=app,
    )
    zip_files: dict[str, ZipMember] = {m.path: m for m in zip_members if m.kind == "file"}
    if app.info_plist_path not in zip_files:
        raise ReleaseError("archive_incomplete", f"unsigned archive lacks {app.info_plist_path}")
    if app.executable_path not in zip_files:
        raise ReleaseError("archive_incomplete", f"unsigned archive lacks {app.executable_path} executable")

    validate_info_plist(
        zip_files[app.info_plist_path].data or b"",
        evidence.marketing_version,
        evidence.build_number,
        app=app,
    )
    inspect_ios_arm64_macho(zip_files[app.executable_path].data or b"", require_ios_platform=True)

    for ext in app.extensions:
        ext_plist_path = f"{app.bundle_name}/{ext.bundle_rel_path}/Info.plist"
        ext_exec_path = f"{app.bundle_name}/{ext.bundle_rel_path}/{ext.executable_name}"
        if ext_plist_path not in zip_files:
            raise ReleaseError("archive_incomplete", f"unsigned archive lacks {ext_plist_path}")
        if ext_exec_path not in zip_files:
            raise ReleaseError("archive_incomplete", f"unsigned archive lacks {ext_exec_path} executable")
        validate_extension_info_plist(
            zip_files[ext_plist_path].data or b"",
            ext,
            evidence.marketing_version,
            evidence.build_number,
            app=app,
        )
        inspect_ios_arm64_macho(zip_files[ext_exec_path].data or b"", require_ios_platform=True)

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

    # 7. Load private state ledger & inspect live Polar device + currently installed app build
    state = load_state(ctx)
    polar = discover_polar_device(material.polar_pin, ctx, stage, redactor)
    installed_before = read_installed_app_on_polar(polar, ctx, stage, phase="before", redactor=redactor, app=app)

    # 8. Enforce monotonicity, skip-equal, refuse-downgrade, and lost-reply idempotency
    last_install = state.get("last_verified_install")
    last_signed = state.get("last_good_signed")
    pending_install = state.get("pending_install")

    polar_cmp = compare_version_build(
        evidence.marketing_version,
        evidence.build_number,
        installed_before.version,
        installed_before.build_number,
    )

    if polar_cmp == "downgrade":
        raise ReleaseError(
            "downgrade_refused",
            f"candidate {evidence.marketing_version} ({evidence.build_number}) is not newer than "
            f"Polar installed {installed_before.version} ({installed_before.build_number})",
            exit_code=EXIT_DOWNGRADE,
        )

    if polar_cmp == "equal":
        # Case A: Exact idempotent replay of an already-verified install (lost reply after commit)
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
                "recovered_from_prior_install": False,
                "app_launched": False,
                "bundle_id": app.bundle_id,
                "device_name": ALLOWED_DEVICE_NAME,
                "version": evidence.marketing_version,
                "build_number": evidence.build_number,
                "previous_version": installed_before.version,
                "previous_build_number": installed_before.build_number,
                "release_id": evidence.release_id,
                "commit": evidence.commit,
                "ci_artifact_id": evidence.ci_artifact_id,
                "ci_unsigned_sha256": evidence.ci_unsigned_sha256,
                "unsigned_archive_sha256": actual_sha,
                "signed_archive_sha256": last_install["signed_archive_sha256"],
                "signed_archive_path": last_install["signed_archive_path"],
            })

        # Case B: Process crashed/disconnected after install landed on Polar but before state commit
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
                "recovered_from_prior_install": True,
                "app_launched": False,
                "bundle_id": app.bundle_id,
                "device_name": ALLOWED_DEVICE_NAME,
                "version": evidence.marketing_version,
                "build_number": evidence.build_number,
                "previous_version": installed_before.version,
                "previous_build_number": installed_before.build_number,
                "release_id": evidence.release_id,
                "commit": evidence.commit,
                "ci_artifact_id": evidence.ci_artifact_id,
                "ci_unsigned_sha256": evidence.ci_unsigned_sha256,
                "unsigned_archive_sha256": actual_sha,
                "signed_archive_sha256": recovery_source["signed_archive_sha256"],
                "signed_archive_path": recovery_source["signed_archive_path"],
            })

        # Case C: Equal version/build already on Polar (from manual install or different build): skip cleanly
        return EXIT_OK, redactor.scrub_obj({
            "schema": SCHEMA_RESULT,
            "status": "skipped_equal",
            "reason": "equal_build_already_installed",
            "installed": False,
            "skipped": True,
            "idempotent_replay": False,
            "app_launched": False,
            "bundle_id": app.bundle_id,
            "device_name": ALLOWED_DEVICE_NAME,
            "version": evidence.marketing_version,
            "build_number": evidence.build_number,
            "previous_version": installed_before.version,
            "previous_build_number": installed_before.build_number,
            "release_id": evidence.release_id,
            "commit": evidence.commit,
            "ci_artifact_id": evidence.ci_artifact_id,
            "ci_unsigned_sha256": evidence.ci_unsigned_sha256,
            "unsigned_archive_sha256": actual_sha,
        })

    # Also check monotonicity against local ledger (never reuse or regress past recorded verified installs)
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

    # 9. Sign, package, re-extract, and strictly verify `<App>.app` (+ declared `.appex`)
    verified_app, signed_zip_stage, signed_zip_sha256 = sign_and_verify_bundle(
        unsigned_zip=staged_unsigned_zip,
        evidence=evidence,
        material=material,
        ctx=ctx,
        stage=stage,
        redactor=redactor,
        app=app,
    )

    # 10. Retain verified signed device app archive + .sha256 privately BEFORE installing.
    #     Record as `pending_install` so `last_verified_install` stays untouched on install error,
    #     while crash-after-install recovery can still verify this exact retained artifact.
    retained_archive_path = retain_signed_archive(signed_zip_stage, signed_zip_sha256, evidence, ctx, app=app)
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

    # 11. In-place install on Polar (no uninstall, no launch, no prompts, no settings changes)
    install_app_in_place_on_polar(polar, verified_app, ctx, stage)

    # 12. Independently re-read installed bundle & build from Polar afterwards
    installed_after = read_installed_app_on_polar(polar, ctx, stage, phase="after", redactor=redactor, app=app)
    if (
        installed_after.bundle_id != app.bundle_id
        or installed_after.version != evidence.marketing_version
        or installed_after.build_number != evidence.build_number
    ):
        raise ReleaseError(
            "post_install_verification_failed",
            f"Polar reported {installed_after.version} ({installed_after.build_number}) after install, "
            f"expected {evidence.marketing_version} ({evidence.build_number})",
        )

    # 13. Atomically record verified install in private state ledger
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
        "bundle_id": app.bundle_id,
        "device_name": ALLOWED_DEVICE_NAME,
        "version": evidence.marketing_version,
        "build_number": evidence.build_number,
        "previous_version": installed_before.version,
        "previous_build_number": installed_before.build_number,
        "release_id": evidence.release_id,
        "commit": evidence.commit,
        "ci_artifact_id": evidence.ci_artifact_id,
        "ci_unsigned_sha256": evidence.ci_unsigned_sha256,
        "unsigned_archive_sha256": actual_sha,
        "signed_archive_sha256": signed_zip_sha256,
        "signed_archive_path": str(retained_archive_path),
    })


def _compute_ledger_high_water(state: dict[str, Any]) -> str | None:
    best_tuple: tuple[int, int, int] | None = None
    best_str: str | None = None
    for key in ("last_verified_install", "last_good_signed", "pending_install"):
        rec = state.get(key)
        if not isinstance(rec, dict):
            continue
        b = rec.get("build_number")
        if not isinstance(b, str) or not BUILD_NUM_RE.match(b):
            continue
        parsed = parse_build_number(b)
        if best_tuple is None or parsed > best_tuple:
            best_tuple = parsed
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
        "designkit_commit",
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


def execute_status(*, ctx: RuntimeConfig | None = None, app_slug: str = "commander") -> tuple[int, dict[str, Any]]:
    """Read-only redacted status check of nick host, signing material, Polar, and ledger high-water."""
    redactor = Redactor()
    old_umask = os.umask(0o077)
    try:
        app = get_app_profile(app_slug)
        runtime = ctx if ctx is not None else RuntimeConfig.production(app_slug)
        verify_no_symlink_components(runtime.temp_parent, runtime)
        stage = Path(tempfile.mkdtemp(prefix=f"{app.slug}-ios-status.", dir=str(runtime.temp_parent)))
        os.chmod(stage, 0o700)
        try:
            verify_nick_host(runtime, stage)
            material = load_signing_material(runtime, stage, redactor, app=app)
            polar = discover_polar_device(material.polar_pin, runtime, stage, redactor)
            installed = read_installed_app_on_polar(polar, runtime, stage, phase="status", redactor=redactor, app=app)
            state = load_state(runtime) if (runtime.state_dir / "state.json").exists() else {}
            return EXIT_OK, redactor.scrub_obj({
                "schema": SCHEMA_RESULT,
                "status": "ok",
                "app": app.slug,
                "host": ALLOWED_HOST,
                "bundle_id": app.bundle_id,
                "device_name": ALLOWED_DEVICE_NAME,
                "polar_installed_version": installed.version,
                "polar_installed_build": installed.build_number,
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


# ---- CLI entrypoint (no developer bypass flags, no identity/profile/device overrides) ----

def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="ios_release.py",
        description="Production iOS signer and Polar in-place updater (nick physical host only).",
    )
    sub = parser.add_subparsers(dest="command", required=True)
    app_choices = sorted(APP_PROFILES.keys())

    rel = sub.add_parser("release", help="Verify, sign, retain, and in-place install a newer iOS app build on Polar.")
    rel.add_argument("--app", default="commander", choices=app_choices, help="Approved Polar app profile (default: commander)")
    rel.add_argument("--artifact", required=True, help="Absolute path to privately staged unsigned .app.zip")
    rel.add_argument("--evidence", required=True, help="Absolute path to immutable release evidence JSON")
    rel.add_argument("--expected-sha256", required=True, help="Exact pinned 64-char lowercase hex SHA-256 of artifact")
    rel.add_argument(
        "--expected-evidence-sha256",
        default=None,
        help="Optional pinned 64-char lowercase hex SHA-256 of evidence JSON",
    )

    st = sub.add_parser("status", help="Read-only redacted check of host, signing config, Polar installed build, and ledger.")
    st.add_argument("--app", default="commander", choices=app_choices, help="Approved Polar app profile (default: commander)")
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
            artifact_path=Path(args.artifact),
            evidence_path=Path(args.evidence),
            expected_sha256=args.expected_sha256,
            expected_evidence_sha256=args.expected_evidence_sha256,
            app_slug=args.app,
        )
    elif args.command == "status":
        exit_code, result = execute_status(app_slug=args.app)
    else:
        return EXIT_ERROR

    print(json.dumps(result, indent=2, sort_keys=True))
    return exit_code


if __name__ == "__main__":
    sys.exit(main())

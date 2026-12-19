//! Official signed CEF runtime discovery, bounded safe ZIP extraction,
//! Developer ID signature verification, and cache integrity management.
//!
//! Official release builds of Commander (`Commander.app`) download a separate,
//! CEF-versioned signed runtime ZIP from GitHub Releases once per pinned CEF
//! version and architecture, extract it safely into a user-private cache with
//! a separate `Conn Web.bundle`, verify all nested Developer ID signatures and
//! redistribution notices before load, and reuse that verified cache across
//! Commander upgrades and offline launches without ad-hoc mutation, fallback,
//! or environment variable overrides.

use crate::WebError;
use crate::archive::{CEF_VERSION, FRAMEWORK_NAME, RUNTIME_BUNDLE_NAME};
use crc32fast::Hasher as Crc32Hasher;
use flate2::read::DeflateDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Compile-time official release marker set by `build.rs` when
/// `CONN_WEB_OFFICIAL_RELEASE=1` is present during compilation.
pub(crate) const COMPILED_OFFICIAL_RELEASE: bool = cfg!(conn_web_official_release);

/// Trusted Apple Developer ID team identifier (`crates/proto/src/macos_signing.rs`).
pub(crate) const TRUSTED_TEAM_ID: &str = "9SVJ4SYB9B";
const DEVELOPER_ID_CA_OID: &str = "1.2.840.113635.100.6.2.6";
const DEVELOPER_ID_APPLICATION_OID: &str = "1.2.840.113635.100.6.1.13";

/// Official Commander production bundle identifier.
pub(crate) const OFFICIAL_BUNDLE_ID: &str = "com.nckrtl.conn";

/// Separate runtime pseudo-bundle identifier for `Conn Web.bundle`.
const OFFICIAL_WEB_BUNDLE_ID: &str = "com.nckrtl.conn.web";

/// Flat standalone CEF helper executable staged in `Contents/MacOS/` (zero entitlements).
pub(crate) const OFFICIAL_HELPER_BIN_NAME: &str = "conn-cef-helper";
/// Flat standalone CEF renderer executable staged in `Contents/MacOS/` (`allow-jit` only).
pub(crate) const OFFICIAL_RENDERER_BIN_NAME: &str = "conn-cef-renderer";

/// Code-signing identifier for `Contents/MacOS/conn-cef-helper`.
pub(crate) const OFFICIAL_HELPER_SIGNING_ID: &str = "com.nckrtl.conn.cef-helper";
/// Code-signing identifier for `Contents/MacOS/conn-cef-renderer`.
pub(crate) const OFFICIAL_RENDERER_SIGNING_ID: &str = "com.nckrtl.conn.cef-renderer";

/// Sole permitted entitlement on `conn-cef-renderer`.
const ALLOW_JIT_ENTITLEMENT: &str = "com.apple.security.cs.allow-jit";

/// `Info.plist` keys governing official release detection and pinned CEF ZIP verification.
const PLIST_KEY_BUNDLE_ID: &str = "CFBundleIdentifier";
const PLIST_KEY_SOURCE_COMMIT: &str = "OrbitSourceCommit";
const PLIST_KEY_CEF_VERSION: &str = "OrbitCefVersion";
const PLIST_KEY_CEF_ARCHIVE_SHA256: &str = "OrbitCefArchiveSha256";
const PLIST_KEY_CEF_ARCHIVE_BYTES: &str = "OrbitCefArchiveBytes";
const PLIST_KEY_CEF_PREFIX: &str = "OrbitCef";

/// Fixed GitHub Releases base URL for signed CEF runtime assets.
const GITHUB_RELEASE_BASE_URL: &str = "https://github.com/hardimpactdev/orbit/releases/download";

/// Official macOS arm64 platform identifier matching `mini_sign_chromium_runtime.py`.
pub(crate) const CEF_PLATFORM_ARM64: &str = "macosarm64";

/// Exact production archive bounds aligned with `mini_sign_chromium_runtime.py`.
pub(crate) const MIN_OFFICIAL_ZIP_BYTES: u64 = 140_000_000;
pub(crate) const MAX_OFFICIAL_ZIP_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const MAX_OFFICIAL_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
pub(crate) const MAX_OFFICIAL_ARCHIVE_ENTRIES: usize = 2048;
pub(crate) const MAX_ZIP_CENTRAL_DIR_BYTES: u64 = 32 * 1024 * 1024;

/// Cache manifest schema version.
const MANIFEST_SCHEMA_VERSION: u32 = 1;
const MANIFEST_FILE_NAME: &str = "manifest.json";
const NOTICES_DIR_NAME: &str = "notices";

/// Thin arm64 Mach-O constants (little-endian `MH_DYLIB`).
const MH_MAGIC_64_LE: u32 = 0xFEED_FACF;
const CPU_TYPE_ARM64: u32 = 0x0100_000C;
const CPU_SUBTYPE_ARM64_ALL: u32 = 0;
const MH_DYLIB: u32 = 6;
const LC_SEGMENT_64: u32 = 0x19;
const LC_CODE_SIGNATURE: u32 = 0x1D;
const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xFADE_0CC0;
const ARM64_PAGE_SIZE: u64 = 16 * 1024;

/// ZIP format signatures and constants.
const ZIP_LOCAL_HEADER_SIG: u32 = 0x0403_4B50;
const ZIP_CENTRAL_HEADER_SIG: u32 = 0x0201_4B50;
const ZIP_EOCD_SIG: u32 = 0x0605_4B50;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4B50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4B50;
const ZIP_METHOD_STORED: u16 = 0;
const ZIP_METHOD_DEFLATED: u16 = 8;
const ZIP_FLAG_ENCRYPTED: u16 = 0x0001;
const ZIP_FLAG_DATA_DESCRIPTOR: u16 = 0x0008;
const ZIP_CREATE_SYSTEM_UNIX: u8 = 3;
const UNIX_FILE_TYPE_MASK: u32 = 0o17_0000;
const UNIX_S_IFDIR: u32 = 0o04_0000;
const UNIX_S_IFREG: u32 = 0o10_0000;
const UNIX_S_IFLNK: u32 = 0o12_0000;

const DISALLOWED_NESTED_BUNDLE_SUFFIXES: &[&str] = &[
    ".app",
    ".xpc",
    ".framework",
    ".appex",
    ".plugin",
    ".kext",
    ".qlgenerator",
    ".mdimporter",
];

/// Exact native binary specification inside `Chromium Embedded Framework.framework`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NativeBinarySpec {
    /// Relative path inside `Chromium Embedded Framework.framework/`.
    pub(crate) rel_path: &'static str,
    /// Expected Apple Developer ID signing identifier.
    pub(crate) signing_identifier: &'static str,
    /// Whether this binary is the main framework bundle binary (verified with `--deep`).
    pub(crate) is_framework_main: bool,
}

/// Exact audited native inventory of pinned CEF `156.0.26+g8ea0c73+chromium-156.0.8078.88`
/// (`macosarm64`, matching `mini_sign_chromium_runtime.py`).
pub(crate) const FRAMEWORK_NATIVE_SPECS: &[NativeBinarySpec] = &[
    NativeBinarySpec {
        rel_path: "Libraries/libcef_sandbox.dylib",
        signing_identifier: "org.cef.framework.libcef_sandbox",
        is_framework_main: false,
    },
    NativeBinarySpec {
        rel_path: "Libraries/libvk_swiftshader.dylib",
        signing_identifier: "org.cef.framework.libvk_swiftshader",
        is_framework_main: false,
    },
    NativeBinarySpec {
        rel_path: "Libraries/libvulkan.dylib",
        signing_identifier: "org.cef.framework.libvulkan",
        is_framework_main: false,
    },
    NativeBinarySpec {
        rel_path: "Chromium Embedded Framework",
        signing_identifier: "org.cef.framework",
        is_framework_main: true,
    },
];

/// Exact upstream redistribution notice specification (`mini_sign_chromium_runtime.py`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NoticeSpec {
    pub(crate) rel_path: &'static str,
    pub(crate) expected_bytes: u64,
    pub(crate) expected_sha256: &'static str,
}

pub(crate) const PRODUCTION_NOTICES: &[NoticeSpec] = &[
    NoticeSpec {
        rel_path: "notices/LICENSE.txt",
        expected_bytes: 1_662,
        expected_sha256: "058c3827ffb827ff3edda471ae7e1bb1d1aa5931985f0126043ccd33409e792f",
    },
    NoticeSpec {
        rel_path: "notices/CREDITS.html",
        expected_bytes: 5_299_626,
        expected_sha256: "8de6e17eb43cce00aea049179433608219423bb2bf41d34c6e651015a88e6d6a",
    },
    NoticeSpec {
        rel_path: "notices/README.txt",
        expected_bytes: 7_512,
        expected_sha256: "033e6018f28ab88f1577a5bc42a01afc0dd270db8a3f1bbf590847ff9e058660",
    },
];

const FRAMEWORK_INFO_PLIST_EXPECTED: &[(&str, &str)] = &[
    ("CFBundleIdentifier", "org.cef.framework"),
    ("CFBundleExecutable", "Chromium Embedded Framework"),
    ("CFBundlePackageType", "FMWK"),
    ("CFBundleShortVersionString", "156.0.26.0"),
    ("CFBundleVersion", "26.0"),
];

const REQUIRED_FRAMEWORK_RESOURCES: &[&str] = &[
    "Libraries/vk_swiftshader_icd.json",
    "Resources/Info.plist",
    "Resources/chrome_100_percent.pak",
    "Resources/chrome_200_percent.pak",
    "Resources/gpu_shader_cache.bin",
    "Resources/icudtl.dat",
    "Resources/resources.pak",
    "Resources/v8_context_snapshot.arm64.bin",
];

/// Archive size and entry limits for official runtime ZIP verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ZipBounds {
    pub(crate) min_zip_bytes: u64,
    pub(crate) max_zip_bytes: u64,
    pub(crate) max_extracted_bytes: u64,
    pub(crate) max_entries: usize,
    pub(crate) max_central_dir_bytes: u64,
}

impl ZipBounds {
    pub(crate) const PRODUCTION: Self = Self {
        min_zip_bytes: MIN_OFFICIAL_ZIP_BYTES,
        max_zip_bytes: MAX_OFFICIAL_ZIP_BYTES,
        max_extracted_bytes: MAX_OFFICIAL_EXTRACTED_BYTES,
        max_entries: MAX_OFFICIAL_ARCHIVE_ENTRIES,
        max_central_dir_bytes: MAX_ZIP_CENTRAL_DIR_BYTES,
    };
}

/// Verification policy tying archive bounds and expected redistribution notices together.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OfficialPolicy<'a> {
    pub(crate) bounds: ZipBounds,
    pub(crate) notices: &'a [NoticeSpec],
}

impl OfficialPolicy<'static> {
    pub(crate) const PRODUCTION: Self = Self {
        bounds: ZipBounds::PRODUCTION,
        notices: PRODUCTION_NOTICES,
    };
}

/// Active runtime mode resolved for the current executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RuntimeMode {
    Dev,
    Official(OfficialRuntimeConfig),
}

/// Validated metadata for an official signed Commander bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OfficialRuntimeConfig {
    pub(crate) app_bundle_dir: PathBuf,
    pub(crate) macos_dir: PathBuf,
    pub(crate) cef_version: String,
    pub(crate) platform: &'static str,
    pub(crate) archive_sha256: String,
    pub(crate) archive_bytes: u64,
    pub(crate) release_url: String,
    pub(crate) package_root: String,
}

impl OfficialRuntimeConfig {
    pub(crate) fn helper_exe_path(&self) -> PathBuf {
        self.macos_dir.join(OFFICIAL_HELPER_BIN_NAME)
    }

    pub(crate) fn renderer_exe_path(&self) -> PathBuf {
        self.macos_dir.join(OFFICIAL_RENDERER_BIN_NAME)
    }
}

/// Verified paths to the two staged official helper binaries inside `Contents/MacOS/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OfficialHelperPaths {
    pub(crate) helper_exe: PathBuf,
    pub(crate) renderer_exe: PathBuf,
}

/// Role enforced on the standalone helper executable by its own binary filename.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HelperBinaryRole {
    /// `conn-cef-helper` (zero entitlements, non-renderer subprocesses only).
    Helper,
    /// `conn-cef-renderer` (`allow-jit` only, `--type=renderer` exclusively).
    Renderer,
}

impl HelperBinaryRole {
    /// Classifies an executable path by its exact filename (never `argv[0]`).
    pub(crate) fn from_exe_path(exe_path: &Path) -> Result<Self, WebError> {
        let name = exe_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                WebError::Integrity("helper executable path has no valid name".into())
            })?;
        match name {
            OFFICIAL_HELPER_BIN_NAME => Ok(Self::Helper),
            OFFICIAL_RENDERER_BIN_NAME => Ok(Self::Renderer),
            other => Err(WebError::Integrity(format!(
                "refusing CEF helper execution under unexpected executable name {other:?}"
            ))),
        }
    }

    pub(crate) const fn signing_identifier(self) -> &'static str {
        match self {
            Self::Helper => OFFICIAL_HELPER_SIGNING_ID,
            Self::Renderer => OFFICIAL_RENDERER_SIGNING_ID,
        }
    }

    pub(crate) const fn entitlement_policy(self) -> EntitlementPolicy {
        match self {
            Self::Helper => EntitlementPolicy::None,
            Self::Renderer => EntitlementPolicy::AllowJitOnly,
        }
    }
}

/// Returns `true` when `on_before_child_process_launch` must switch `program`
/// from `conn-cef-helper` to `conn-cef-renderer`.
#[must_use]
pub(crate) fn should_use_renderer_binary(process_type: &str) -> bool {
    process_type == "renderer"
}

/// Validates `--type=<kind>` in helper arguments and enforces executable role isolation.
///
/// Rejects missing, empty, malformed, or duplicate `--type` flags, refuses `--type=renderer`
/// on `conn-cef-helper`, and refuses any non-renderer `--type` on `conn-cef-renderer`.
pub(crate) fn validate_helper_process_args(
    role: HelperBinaryRole,
    args: impl IntoIterator<Item = String>,
) -> Result<String, WebError> {
    let mut found: Option<String> = None;
    for arg in args.into_iter().skip(1) {
        if arg == "--type" {
            return Err(WebError::InvalidArgument(
                "bare --type flag without =<kind> is not permitted for CEF helper".into(),
            ));
        }
        if let Some(kind) = arg.strip_prefix("--type=") {
            if found.is_some() {
                return Err(WebError::InvalidArgument(
                    "duplicate --type flag is not permitted for CEF helper".into(),
                ));
            }
            if kind.is_empty()
                || kind.len() > 64
                || !kind
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(WebError::InvalidArgument(format!(
                    "invalid CEF subprocess --type value {kind:?}"
                )));
            }
            found = Some(kind.to_owned());
        }
    }

    let process_type = found.ok_or_else(|| {
        WebError::InvalidArgument(
            "CEF helper binary requires an explicit --type=<kind> subprocess flag".into(),
        )
    })?;

    match (role, process_type.as_str()) {
        (HelperBinaryRole::Renderer, "renderer") => Ok(process_type),
        (HelperBinaryRole::Renderer, other) => Err(WebError::Integrity(format!(
            "{OFFICIAL_RENDERER_BIN_NAME} is restricted to --type=renderer (refused --type={other})"
        ))),
        (HelperBinaryRole::Helper, "renderer") => Err(WebError::Integrity(format!(
            "{OFFICIAL_HELPER_BIN_NAME} refuses --type=renderer; renderer must launch via {OFFICIAL_RENDERER_BIN_NAME}"
        ))),
        (HelperBinaryRole::Helper, _) => Ok(process_type),
    }
}

/// Derives the fixed GitHub Releases URL from the exact pinned CEF version and architecture.
///
/// For `156.0.26+g8ea0c73+chromium-156.0.8078.88` on `macosarm64`, produces:
/// `https://github.com/hardimpactdev/orbit/releases/download/cef-156.0.26-g8ea0c73/conn-cef-macos-arm64.zip`
pub(crate) fn official_release_url(cef_version: &str, platform: &str) -> Result<String, WebError> {
    let parts: Vec<&str> = cef_version.split('+').collect();
    let [semver, git_rev, chromium_part] = parts.as_slice() else {
        return Err(WebError::Integrity(format!(
            "pinned CEF version {cef_version:?} does not match <ver>+g<hash>+chromium-<ver>"
        )));
    };
    let valid_token = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
    };
    if !valid_token(semver)
        || !valid_token(git_rev)
        || !git_rev.starts_with('g')
        || !valid_token(chromium_part)
        || !chromium_part.starts_with("chromium-")
    {
        return Err(WebError::Integrity(format!(
            "pinned CEF version {cef_version:?} has unexpected components"
        )));
    }
    let asset_name = match platform {
        CEF_PLATFORM_ARM64 => "conn-cef-macos-arm64.zip",
        _ => {
            return Err(WebError::Unsupported(
                "official signed CEF runtime is only supported on macOS arm64",
            ));
        }
    };
    Ok(format!(
        "{GITHUB_RELEASE_BASE_URL}/cef-{semver}-{git_rev}/{asset_name}"
    ))
}

/// Derives the exact top-level directory name inside the signed runtime ZIP.
#[must_use]
pub(crate) fn package_root_name(cef_version: &str, platform: &str) -> String {
    format!("conn-cef-{cef_version}-{platform}")
}

/// Strict Apple Developer ID designated requirement matching `crates/proto/src/macos_signing.rs`.
#[must_use]
pub(crate) fn designated_requirement_for(identifier: &str) -> String {
    format!(
        r#"anchor apple generic and identifier "{identifier}" and certificate 1[field.{DEVELOPER_ID_CA_OID}] exists and certificate leaf[field.{DEVELOPER_ID_APPLICATION_OID}] exists and certificate leaf[subject.OU] = "{TRUSTED_TEAM_ID}""#
    )
}

/// Returns the active runtime mode for the current process executable.
///
/// Fails closed if the binary carries the official build marker or production bundle
/// metadata whose `OrbitCef*` entries are missing or malformed (no fallback to dev mode).
pub(crate) fn resolve_current_runtime_mode() -> Result<RuntimeMode, WebError> {
    let exe = std::env::current_exe().map_err(|err| {
        WebError::Runtime(format!("failed to resolve current executable path: {err}"))
    })?;
    resolve_runtime_mode_for_exe(&exe, COMPILED_OFFICIAL_RELEASE, ZipBounds::PRODUCTION)
}

/// Resolves official vs dev runtime mode for `exe_path`.
pub(crate) fn resolve_runtime_mode_for_exe(
    exe_path: &Path,
    compiled_official: bool,
    bounds: ZipBounds,
) -> Result<RuntimeMode, WebError> {
    let exe_name = exe_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let is_standalone_helper_name =
        exe_name == OFFICIAL_HELPER_BIN_NAME || exe_name == OFFICIAL_RENDERER_BIN_NAME;

    let bundle_dirs = enclosing_app_bundle(exe_path);
    let Some((app_bundle_dir, macos_dir)) = bundle_dirs else {
        if compiled_official || is_standalone_helper_name {
            return Err(WebError::Integrity(format!(
                "official release binary {} must run from inside an assembled .app/Contents/MacOS/ bundle",
                exe_path.display()
            )));
        }
        return Ok(RuntimeMode::Dev);
    };

    let info_plist_path = app_bundle_dir.join("Contents").join("Info.plist");
    let info_meta = fs::symlink_metadata(&info_plist_path).map_err(|err| {
        WebError::Integrity(format!(
            "app bundle {} is missing Contents/Info.plist: {err}",
            app_bundle_dir.display()
        ))
    })?;
    if !info_meta.file_type().is_file() {
        return Err(WebError::Integrity(format!(
            "app bundle {} Contents/Info.plist must be a regular non-symlink file",
            app_bundle_dir.display()
        )));
    }

    let plist_value = plist::Value::from_file(&info_plist_path).map_err(|err| {
        WebError::Integrity(format!(
            "failed to parse {}: {err}",
            info_plist_path.display()
        ))
    })?;
    let dict = plist_value.as_dictionary().ok_or_else(|| {
        WebError::Integrity(format!(
            "{} root must be a plist dictionary",
            info_plist_path.display()
        ))
    })?;

    let staged_official_helpers = fs::symlink_metadata(macos_dir.join(OFFICIAL_HELPER_BIN_NAME))
        .is_ok()
        || fs::symlink_metadata(macos_dir.join(OFFICIAL_RENDERER_BIN_NAME)).is_ok();
    let bundle_id = dict
        .get(PLIST_KEY_BUNDLE_ID)
        .and_then(plist::Value::as_string);
    let has_source_commit = dict.contains_key(PLIST_KEY_SOURCE_COMMIT);
    let has_any_cef_key = dict.keys().any(|k| k.starts_with(PLIST_KEY_CEF_PREFIX));

    // Do NOT trigger official mode on `CFBundleIdentifier == "com.nckrtl.conn"` alone:
    // local `scripts/bundle-app.sh release [--install]` also uses `com.nckrtl.conn` without
    // `OrbitSourceCommit`, `OrbitCef*` pins, staged CEF helpers, or `CONN_WEB_OFFICIAL_RELEASE=1`.
    // Official release builds always carry the compile-time marker (`compiled_official`) AND/OR
    // release assembly markers (`OrbitSourceCommit`, `OrbitCef*`, staged CEF helpers).
    let must_be_official = compiled_official
        || is_standalone_helper_name
        || staged_official_helpers
        || has_source_commit
        || has_any_cef_key;

    if !must_be_official {
        return Ok(RuntimeMode::Dev);
    }

    if bundle_id != Some(OFFICIAL_BUNDLE_ID) {
        return Err(WebError::Integrity(format!(
            "official release bundle {} must declare {PLIST_KEY_BUNDLE_ID}={OFFICIAL_BUNDLE_ID:?} (got {bundle_id:?})",
            app_bundle_dir.display()
        )));
    }

    let parsed = parse_official_plist_metadata(dict, bounds)?;
    let platform = current_official_platform()?;
    let release_url = official_release_url(&parsed.cef_version, platform)?;
    let package_root = package_root_name(&parsed.cef_version, platform);

    Ok(RuntimeMode::Official(OfficialRuntimeConfig {
        app_bundle_dir,
        macos_dir,
        cef_version: parsed.cef_version,
        platform,
        archive_sha256: parsed.archive_sha256,
        archive_bytes: parsed.archive_bytes,
        release_url,
        package_root,
    }))
}

fn current_official_platform() -> Result<&'static str, WebError> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Ok(CEF_PLATFORM_ARM64)
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        // On non-macOS hosts during offline tests, allow testing the arm64 contract;
        // production macOS x86_64 is explicitly unsupported.
        #[cfg(test)]
        {
            Ok(CEF_PLATFORM_ARM64)
        }
        #[cfg(not(test))]
        {
            Err(WebError::Unsupported(
                "official signed CEF runtime is only supported on macOS arm64",
            ))
        }
    }
}

fn enclosing_app_bundle(exe_path: &Path) -> Option<(PathBuf, PathBuf)> {
    let macos_dir = exe_path.parent()?;
    if macos_dir.file_name().and_then(|n| n.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|n| n.to_str()) != Some("Contents") {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    let app_name = app_dir.file_name().and_then(|n| n.to_str())?;
    if !app_name.ends_with(".app") {
        return None;
    }
    Some((app_dir.to_path_buf(), macos_dir.to_path_buf()))
}

struct ParsedOfficialPlist {
    cef_version: String,
    archive_sha256: String,
    archive_bytes: u64,
}

fn parse_official_plist_metadata(
    dict: &plist::Dictionary,
    bounds: ZipBounds,
) -> Result<ParsedOfficialPlist, WebError> {
    let cef_version = dict
        .get(PLIST_KEY_CEF_VERSION)
        .and_then(plist::Value::as_string)
        .ok_or_else(|| {
            WebError::Integrity(format!(
                "official Info.plist missing required string key {PLIST_KEY_CEF_VERSION}"
            ))
        })?;
    if cef_version != CEF_VERSION {
        return Err(WebError::Integrity(format!(
            "official Info.plist {PLIST_KEY_CEF_VERSION}={cef_version:?} does not match pinned {CEF_VERSION:?}"
        )));
    }

    let archive_sha256 = dict
        .get(PLIST_KEY_CEF_ARCHIVE_SHA256)
        .and_then(plist::Value::as_string)
        .ok_or_else(|| {
            WebError::Integrity(format!(
                "official Info.plist missing required string key {PLIST_KEY_CEF_ARCHIVE_SHA256}"
            ))
        })?;
    if !is_valid_lowercase_sha256(archive_sha256) {
        return Err(WebError::Integrity(format!(
            "official Info.plist {PLIST_KEY_CEF_ARCHIVE_SHA256} must be 64 lowercase hex characters"
        )));
    }

    let bytes_val = dict.get(PLIST_KEY_CEF_ARCHIVE_BYTES).ok_or_else(|| {
        WebError::Integrity(format!(
            "official Info.plist missing required integer key {PLIST_KEY_CEF_ARCHIVE_BYTES}"
        ))
    })?;
    let archive_bytes = bytes_val.as_unsigned_integer().ok_or_else(|| {
        WebError::Integrity(format!(
            "official Info.plist {PLIST_KEY_CEF_ARCHIVE_BYTES} must be a positive integer"
        ))
    })?;
    if archive_bytes < bounds.min_zip_bytes || archive_bytes > bounds.max_zip_bytes {
        return Err(WebError::Integrity(format!(
            "official Info.plist {PLIST_KEY_CEF_ARCHIVE_BYTES}={archive_bytes} outside allowed {}..={} bytes",
            bounds.min_zip_bytes, bounds.max_zip_bytes
        )));
    }

    Ok(ParsedOfficialPlist {
        cef_version: cef_version.to_owned(),
        archive_sha256: archive_sha256.to_owned(),
        archive_bytes,
    })
}

#[must_use]
pub(crate) fn is_valid_lowercase_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// ---------------------------------------------------------------------------
// Official Cache Layout, Private 0700 Staging & Cross-Process Locking
// ---------------------------------------------------------------------------

/// Dedicated on-disk layout for verified official signed CEF runtimes.
///
/// Deliberately isolated from the dev cache (`<cef_base>/<CEF_VERSION>/`) and
/// ignores `CONN_GPUI_CEF_DIR` / `CONN_GPUI_CEF_PROFILE_DIR` environment overrides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OfficialCacheLayout {
    /// Base `~/Library/Application Support/conn-gpui/cef` directory.
    cef_base: PathBuf,
}

impl OfficialCacheLayout {
    pub(crate) fn new(cef_base: impl Into<PathBuf>) -> Self {
        Self {
            cef_base: cef_base.into(),
        }
    }

    /// Resolves the default official CEF base directory without honoring any env override.
    pub(crate) fn default_system() -> Result<Self, WebError> {
        let home = official_home_dir()?;
        Ok(Self::new(
            home.join("Library")
                .join("Application Support")
                .join("conn-gpui")
                .join("cef"),
        ))
    }

    pub(crate) fn official_root(&self) -> PathBuf {
        self.cef_base.join("official")
    }

    pub(crate) fn locks_dir(&self) -> PathBuf {
        self.official_root().join("locks")
    }

    pub(crate) fn staging_root(&self) -> PathBuf {
        self.official_root().join("staging")
    }

    /// Immutable version+platform+archive-digest cache slot.
    ///
    /// Reused across Commander upgrades that pin the same CEF version and signed
    /// archive; new CEF versions or re-signed archives occupy sibling slots so
    /// existing caches remain preserved.
    pub(crate) fn slot_dir(&self, config: &OfficialRuntimeConfig) -> PathBuf {
        self.official_root()
            .join(format!("{}-{}", config.cef_version, config.platform))
            .join(&config.archive_sha256)
    }

    pub(crate) fn slot_lock_file(&self, config: &OfficialRuntimeConfig) -> PathBuf {
        let prefix = &config.archive_sha256[..16];
        self.locks_dir().join(format!(
            "{}-{}-{prefix}.lock",
            config.cef_version, config.platform
        ))
    }

    pub(crate) fn conn_web_bundle(&self, config: &OfficialRuntimeConfig) -> PathBuf {
        self.slot_dir(config).join(RUNTIME_BUNDLE_NAME)
    }

    pub(crate) fn framework_dir(&self, config: &OfficialRuntimeConfig) -> PathBuf {
        self.conn_web_bundle(config)
            .join("Contents")
            .join("Frameworks")
            .join(FRAMEWORK_NAME)
    }

    pub(crate) fn framework_binary(&self, config: &OfficialRuntimeConfig) -> PathBuf {
        self.framework_dir(config)
            .join("Chromium Embedded Framework")
    }

    pub(crate) fn notices_dir(&self, config: &OfficialRuntimeConfig) -> PathBuf {
        self.slot_dir(config).join(NOTICES_DIR_NAME)
    }

    pub(crate) fn profile_dir(&self) -> PathBuf {
        self.cef_base.join("profile")
    }

    pub(crate) fn log_file(&self) -> PathBuf {
        self.cef_base.join("cef.log")
    }
}

/// Resolves the current user's home directory from the OS passwd database on Unix so
/// environment variables such as `HOME` cannot redirect the official signed CEF cache.
fn official_home_dir() -> Result<PathBuf, WebError> {
    #[cfg(unix)]
    {
        use std::ffi::{CStr, OsString};
        use std::os::unix::ffi::OsStringExt as _;

        // SAFETY: `getuid()` is always safe to call and returns the current real UID.
        let uid = unsafe { libc::getuid() };
        let mut buf = vec![0u8; 4096];
        loop {
            let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
            let mut result: *mut libc::passwd = std::ptr::null_mut();
            // SAFETY: `pwd`, `buf`, and `result` are valid pointers with `buf.len()` capacity.
            let rc = unsafe {
                libc::getpwuid_r(
                    uid,
                    pwd.as_mut_ptr(),
                    buf.as_mut_ptr().cast::<libc::c_char>(),
                    buf.len(),
                    &raw mut result,
                )
            };
            if rc == libc::ERANGE && buf.len() < 1024 * 1024 {
                buf.resize(buf.len() * 2, 0);
                continue;
            }
            if rc != 0 || result.is_null() {
                return Err(WebError::Runtime(
                    "failed to resolve user home directory from OS passwd database".into(),
                ));
            }
            // SAFETY: `getpwuid_r` returned 0 with non-null `result`, initializing `pwd` and `pw_dir`.
            let pw_dir = unsafe { (*result).pw_dir };
            if pw_dir.is_null() {
                return Err(WebError::Runtime(
                    "OS passwd entry has null home directory".into(),
                ));
            }
            // SAFETY: `pw_dir` points into `buf`, valid NUL-terminated C string until `buf` drops.
            let bytes = unsafe { CStr::from_ptr(pw_dir) }.to_bytes().to_vec();
            if bytes.is_empty() {
                return Err(WebError::Runtime(
                    "OS passwd entry has empty home directory".into(),
                ));
            }
            return Ok(PathBuf::from(OsString::from_vec(bytes)));
        }
    }
    #[cfg(not(unix))]
    {
        Err(WebError::Unsupported(
            "official signed CEF runtime is only supported on macOS",
        ))
    }
}

/// Exclusive cross-process file lock guarding official cache installation.
#[derive(Debug)]
pub(crate) struct CrossProcessInstallLock {
    _file: File,
}

impl CrossProcessInstallLock {
    /// Acquires a blocking exclusive file lock for `config` inside a private `0700` locks dir.
    pub(crate) fn acquire(
        layout: &OfficialCacheLayout,
        config: &OfficialRuntimeConfig,
    ) -> Result<Self, WebError> {
        ensure_private_tree_dir(&layout.cef_base, &layout.official_root())?;
        ensure_private_dir(&layout.locks_dir())?;
        let lock_path = layout.slot_lock_file(config);
        let file = open_nofollow_rw(&lock_path)?;
        file.lock().map_err(|err| {
            WebError::Runtime(format!(
                "failed to acquire official CEF install lock {}: {err}",
                lock_path.display()
            ))
        })?;
        Ok(Self { _file: file })
    }
}

static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Private `0700` staging directory that cleans itself up on drop.
#[derive(Debug)]
pub(crate) struct PrivateStagingDir {
    path: PathBuf,
}

impl PrivateStagingDir {
    pub(crate) fn create(layout: &OfficialCacheLayout) -> Result<Self, WebError> {
        ensure_private_tree_dir(&layout.cef_base, &layout.official_root())?;
        ensure_private_dir(&layout.staging_root())?;
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let candidate = layout
                .staging_root()
                .join(format!(".stage-{pid}-{now}-{seq}"));
            match create_dir_0700_exclusive(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err.into()),
            }
        }
        Err(WebError::Runtime(
            "failed to allocate unique private staging directory".into(),
        ))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateStagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(unix)]
fn create_dir_0700_exclusive(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    fs::DirBuilder::new().mode(0o700).create(path)?;
    // Explicitly enforce 0700 regardless of process umask.
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn create_dir_0700_exclusive(path: &Path) -> io::Result<()> {
    fs::create_dir(path)
}

#[cfg(unix)]
fn open_nofollow_rw(path: &Path) -> Result<File, WebError> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(WebError::Integrity(format!(
            "lock path {} is not a regular file",
            path.display()
        )));
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(file)
}

#[cfg(not(unix))]
fn open_nofollow_rw(path: &Path) -> Result<File, WebError> {
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?)
}

#[cfg(unix)]
fn open_create_new_nofollow(path: &Path, mode: u32) -> Result<File, WebError> {
    use std::os::unix::fs::OpenOptionsExt as _;
    Ok(OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?)
}

#[cfg(not(unix))]
fn open_create_new_nofollow(path: &Path, _mode: u32) -> Result<File, WebError> {
    Ok(OpenOptions::new().write(true).create_new(true).open(path)?)
}

#[cfg(unix)]
fn ensure_private_dir(path: &Path) -> Result<(), WebError> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Err(WebError::Integrity(format!(
                    "expected directory at {}, found symlink or non-directory",
                    path.display()
                )));
            }
            // SAFETY: `geteuid()` is always safe to call.
            let euid = unsafe { libc::geteuid() };
            if meta.uid() != euid {
                return Err(WebError::Integrity(format!(
                    "directory {} is not owned by current user",
                    path.display()
                )));
            }
            let perm = meta.mode() & 0o7777;
            if (perm & 0o7077) != 0 {
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            create_dir_0700_exclusive(path)?;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

#[cfg(not(unix))]
fn ensure_private_dir(path: &Path) -> Result<(), WebError> {
    fs::create_dir_all(path)?;
    Ok(())
}

/// Ensures `base` exists (creating ancestors if needed without following a symlink at `base`
/// or `target`) and then ensures `target` is a private `0700` directory.
fn ensure_private_tree_dir(base: &Path, target: &Path) -> Result<(), WebError> {
    fs::create_dir_all(base)?;
    reject_symlink_path(base)?;
    ensure_private_dir(target)
}

fn reject_symlink_path(path: &Path) -> Result<(), WebError> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(WebError::Integrity(format!(
            "refusing symlink in official CEF path: {}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn check_owned_safe_dir(path: &Path) -> Result<(), WebError> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_dir() {
        return Err(WebError::Integrity(format!(
            "official CEF path {} is not a real directory",
            path.display()
        )));
    }
    // SAFETY: `geteuid()` is always safe to call.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(WebError::Integrity(format!(
            "official CEF directory {} is not owned by current user",
            path.display()
        )));
    }
    let perm = meta.mode() & 0o7777;
    if (perm & 0o7022) != 0 {
        return Err(WebError::Integrity(format!(
            "official CEF directory {} has unsafe permissions 0o{perm:o}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_owned_safe_dir(path: &Path) -> Result<(), WebError> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_dir() {
        return Err(WebError::Integrity(format!(
            "official CEF path {} is not a real directory",
            path.display()
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Thin arm64 Mach-O Inspection
// ---------------------------------------------------------------------------

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ThinArm64Macho {
    pub(crate) filetype: u32,
    pub(crate) has_code_signature: bool,
}

/// Returns `true` if `data` begins with any Mach-O or universal/fat binary magic.
#[must_use]
pub(crate) fn is_macho_header(data: &[u8]) -> bool {
    if data.len() < 4 {
        return false;
    }
    let magic_be = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    if matches!(
        magic_be,
        0xFEED_FACE | 0xCEFA_EDFE | 0xFEED_FACF | 0xCFFA_EDFE | 0xCAFE_BABF | 0xBFBA_FECA
    ) {
        return true;
    }
    if matches!(magic_be, 0xCAFE_BABE | 0xBEBA_FECA) && data.len() >= 8 {
        let nfat = if magic_be == 0xCAFE_BABE {
            u32::from_be_bytes([data[4], data[5], data[6], data[7]])
        } else {
            u32::from_le_bytes([data[4], data[5], data[6], data[7]])
        };
        return (1..=32).contains(&nfat);
    }
    false
}

/// Validates a thin arm64 Mach-O header and load commands (`chromium_runtime.py` parity).
#[cfg(test)]
#[must_use]
pub(crate) fn parse_thin_arm64_macho(data: &[u8]) -> Option<ThinArm64Macho> {
    if data.len() < 32 {
        return None;
    }
    let magic = read_u32_le(data, 0)?;
    let cputype = read_u32_le(data, 4)?;
    let cpusubtype = read_u32_le(data, 8)?;
    let filetype = read_u32_le(data, 12)?;
    let ncmds = read_u32_le(data, 16)?;
    let sizeofcmds = read_u32_le(data, 20)?;
    if magic != MH_MAGIC_64_LE || cputype != CPU_TYPE_ARM64 || cpusubtype != CPU_SUBTYPE_ARM64_ALL {
        return None;
    }
    let header_end = 32usize.checked_add(usize::try_from(sizeofcmds).ok()?)?;
    if header_end > data.len() {
        return None;
    }

    let mut off = 32usize;
    let mut linkedit: Option<(u64, u64)> = None;
    let mut code_sig: Option<(u64, u64)> = None;
    let mut segment_end = 0u64;
    let mut vm_end = 0u64;
    let data_len_u64 = u64::try_from(data.len()).ok()?;

    for idx in 0..ncmds {
        if off.checked_add(8)? > header_end {
            return None;
        }
        let cmd = read_u32_le(data, off)?;
        let cmdsize = usize::try_from(read_u32_le(data, off + 4)?).ok()?;
        if cmdsize < 8 || !cmdsize.is_multiple_of(8) || off.checked_add(cmdsize)? > header_end {
            return None;
        }
        if cmd == LC_SEGMENT_64 {
            if cmdsize < 72 {
                return None;
            }
            let segname = &data[off + 8..off + 24];
            let vmaddr = read_u64_le(data, off + 24)?;
            let vmsize = read_u64_le(data, off + 32)?;
            let fileoff = read_u64_le(data, off + 40)?;
            let filesize = read_u64_le(data, off + 48)?;
            let maxprot = read_u32_le(data, off + 56)?;
            let initprot = read_u32_le(data, off + 60)?;
            let nsects = usize::try_from(read_u32_le(data, off + 64)?).ok()?;
            let expected_cmdsize = 72usize.checked_add(nsects.checked_mul(80)?)?;
            if cmdsize != expected_cmdsize {
                return None;
            }
            let end_off = fileoff.checked_add(filesize)?;
            if fileoff != segment_end
                || !fileoff.is_multiple_of(ARM64_PAGE_SIZE)
                || end_off > data_len_u64
            {
                return None;
            }
            if vmaddr < vm_end || !vmaddr.is_multiple_of(ARM64_PAGE_SIZE) || vmsize < filesize {
                return None;
            }
            vm_end = vmaddr.checked_add(vmsize)?;
            segment_end = end_off;
            if segname == b"__LINKEDIT\0\0\0\0\0\0" {
                if linkedit.is_some() || cmdsize != 72 || initprot != 1 || (maxprot & 1) == 0 {
                    return None;
                }
                linkedit = Some((fileoff, filesize));
            }
        } else if cmd == LC_CODE_SIGNATURE {
            if cmdsize != 16 || idx != ncmds - 1 || off + cmdsize != header_end {
                return None;
            }
            let sig_off = u64::from(read_u32_le(data, off + 8)?);
            let sig_size = u64::from(read_u32_le(data, off + 12)?);
            code_sig = Some((sig_off, sig_size));
        }
        off += cmdsize;
    }
    if off != header_end {
        return None;
    }

    let has_code_signature = if let Some((sig_off, sig_size)) = code_sig {
        let (le_off, le_size) = linkedit?;
        if le_off.checked_add(le_size)? != data_len_u64
            || sig_size < 12
            || sig_off.checked_add(sig_size)? != data_len_u64
            || sig_off < le_off
            || !sig_off.is_multiple_of(16)
        {
            return None;
        }
        let sig_start = usize::try_from(sig_off).ok()?;
        let sb_magic = read_u32_be(data, sig_start)?;
        let sb_len = u64::from(read_u32_be(data, sig_start + 4)?);
        let blob_count = u64::from(read_u32_be(data, sig_start + 8)?);
        if sb_magic != CSMAGIC_EMBEDDED_SIGNATURE
            || blob_count == 0
            || sb_len < 12 + blob_count.checked_mul(8)?
            || sb_len > sig_size
        {
            return None;
        }
        true
    } else {
        false
    };

    Some(ThinArm64Macho {
        filetype,
        has_code_signature,
    })
}

/// Validates a thin arm64 signed `MH_DYLIB` on disk without loading the entire 238 MiB binary
/// into RAM (reads only header + load commands + trailing `LC_CODE_SIGNATURE` SuperBlob header).
fn validate_signed_arm64_dylib_file(path: &Path) -> Result<(), WebError> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut header = [0u8; 32];
    file.read_exact(&mut header).map_err(|_| {
        WebError::Integrity(format!(
            "native binary {} is too small to be a Mach-O",
            path.display()
        ))
    })?;
    let magic = read_u32_le(&header, 0).unwrap_or(0);
    let cputype = read_u32_le(&header, 4).unwrap_or(0);
    let cpusubtype = read_u32_le(&header, 8).unwrap_or(0);
    let filetype = read_u32_le(&header, 12).unwrap_or(0);
    let ncmds = read_u32_le(&header, 16).unwrap_or(0);
    let sizeofcmds = read_u32_le(&header, 20).unwrap_or(0);
    if magic != MH_MAGIC_64_LE
        || cputype != CPU_TYPE_ARM64
        || cpusubtype != CPU_SUBTYPE_ARM64_ALL
        || filetype != MH_DYLIB
    {
        return Err(WebError::Integrity(format!(
            "native binary {} is not a thin arm64 MH_DYLIB",
            path.display()
        )));
    }
    let sizeofcmds_usize = usize::try_from(sizeofcmds).map_err(|_| {
        WebError::Integrity(format!(
            "native binary {} has invalid load-command table size",
            path.display()
        ))
    })?;
    if sizeofcmds_usize > 4 * 1024 * 1024 || 32u64.saturating_add(u64::from(sizeofcmds)) > file_len
    {
        return Err(WebError::Integrity(format!(
            "native binary {} load commands exceed bounds",
            path.display()
        )));
    }
    let mut cmds = vec![0u8; sizeofcmds_usize];
    file.read_exact(&mut cmds)?;

    let mut off = 0usize;
    let mut linkedit: Option<(u64, u64)> = None;
    let mut code_sig: Option<(u64, u64)> = None;
    let mut segment_end = 0u64;
    let mut vm_end = 0u64;

    for idx in 0..ncmds {
        if off.checked_add(8).is_none_or(|end| end > cmds.len()) {
            return Err(WebError::Integrity(format!(
                "native binary {} has truncated load command",
                path.display()
            )));
        }
        let cmd = read_u32_le(&cmds, off).unwrap_or(0);
        let cmdsize = usize::try_from(read_u32_le(&cmds, off + 4).unwrap_or(0)).unwrap_or(0);
        if cmdsize < 8 || !cmdsize.is_multiple_of(8) || off + cmdsize > cmds.len() {
            return Err(WebError::Integrity(format!(
                "native binary {} has malformed load command size",
                path.display()
            )));
        }
        if cmd == LC_SEGMENT_64 {
            if cmdsize < 72 {
                return Err(WebError::Integrity(format!(
                    "native binary {} has truncated LC_SEGMENT_64",
                    path.display()
                )));
            }
            let segname = &cmds[off + 8..off + 24];
            let vmaddr = read_u64_le(&cmds, off + 24).unwrap_or(0);
            let vmsize = read_u64_le(&cmds, off + 32).unwrap_or(0);
            let fileoff = read_u64_le(&cmds, off + 40).unwrap_or(0);
            let filesize = read_u64_le(&cmds, off + 48).unwrap_or(0);
            let maxprot = read_u32_le(&cmds, off + 56).unwrap_or(0);
            let initprot = read_u32_le(&cmds, off + 60).unwrap_or(0);
            let nsects = usize::try_from(read_u32_le(&cmds, off + 64).unwrap_or(0)).unwrap_or(0);
            let expected_cmdsize = nsects
                .checked_mul(80)
                .and_then(|v| v.checked_add(72))
                .ok_or_else(|| {
                    WebError::Integrity(format!(
                        "native binary {} section count overflow",
                        path.display()
                    ))
                })?;
            let end_off = fileoff.checked_add(filesize).ok_or_else(|| {
                WebError::Integrity(format!(
                    "native binary {} segment bounds overflow",
                    path.display()
                ))
            })?;
            if cmdsize != expected_cmdsize
                || fileoff != segment_end
                || !fileoff.is_multiple_of(ARM64_PAGE_SIZE)
                || end_off > file_len
                || vmaddr < vm_end
                || !vmaddr.is_multiple_of(ARM64_PAGE_SIZE)
                || vmsize < filesize
            {
                return Err(WebError::Integrity(format!(
                    "native binary {} has invalid segment layout",
                    path.display()
                )));
            }
            vm_end = vmaddr.checked_add(vmsize).ok_or_else(|| {
                WebError::Integrity(format!("native binary {} vmaddr overflow", path.display()))
            })?;
            segment_end = end_off;
            if segname == b"__LINKEDIT\0\0\0\0\0\0" {
                if linkedit.is_some() || cmdsize != 72 || initprot != 1 || (maxprot & 1) == 0 {
                    return Err(WebError::Integrity(format!(
                        "native binary {} has invalid __LINKEDIT segment",
                        path.display()
                    )));
                }
                linkedit = Some((fileoff, filesize));
            }
        } else if cmd == LC_CODE_SIGNATURE {
            if cmdsize != 16 || idx != ncmds - 1 || off + cmdsize != cmds.len() {
                return Err(WebError::Integrity(format!(
                    "native binary {} has misplaced LC_CODE_SIGNATURE",
                    path.display()
                )));
            }
            let sig_off = u64::from(read_u32_le(&cmds, off + 8).unwrap_or(0));
            let sig_size = u64::from(read_u32_le(&cmds, off + 12).unwrap_or(0));
            code_sig = Some((sig_off, sig_size));
        }
        off += cmdsize;
    }

    if off != cmds.len() {
        return Err(WebError::Integrity(format!(
            "native binary {} load commands did not consume header",
            path.display()
        )));
    }
    let (sig_off, sig_size) = code_sig.ok_or_else(|| {
        WebError::Integrity(format!(
            "native binary {} lacks embedded LC_CODE_SIGNATURE",
            path.display()
        ))
    })?;
    let (le_off, le_size) = linkedit.ok_or_else(|| {
        WebError::Integrity(format!(
            "native binary {} lacks __LINKEDIT segment",
            path.display()
        ))
    })?;
    if le_off.checked_add(le_size) != Some(file_len)
        || sig_size < 12
        || sig_off.checked_add(sig_size) != Some(file_len)
        || sig_off < le_off
        || !sig_off.is_multiple_of(16)
    {
        return Err(WebError::Integrity(format!(
            "native binary {} has invalid LC_CODE_SIGNATURE bounds",
            path.display()
        )));
    }
    file.seek(SeekFrom::Start(sig_off))?;
    let mut sb_hdr = [0u8; 12];
    file.read_exact(&mut sb_hdr)?;
    let sb_magic = read_u32_be(&sb_hdr, 0).unwrap_or(0);
    let sb_len = u64::from(read_u32_be(&sb_hdr, 4).unwrap_or(0));
    let blob_count = u64::from(read_u32_be(&sb_hdr, 8).unwrap_or(0));
    if sb_magic != CSMAGIC_EMBEDDED_SIGNATURE
        || blob_count == 0
        || sb_len < 12 + blob_count.saturating_mul(8)
        || sb_len > sig_size
    {
        return Err(WebError::Integrity(format!(
            "native binary {} has malformed code signature SuperBlob",
            path.display()
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Bounded Safe ZIP Reader & Extractor
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct ZipCentralEntry {
    name: String,
    flags: u16,
    method: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
    unix_mode: u32,
    is_dir: bool,
}

#[derive(Debug)]
struct ExtractionResult {
    files: BTreeMap<String, ManifestFileEntry>,
}

/// Validates `zip_path` (exact byte length and SHA-256 on one open file descriptor)
/// and safely extracts the signed CEF framework and notices into `slot_staging`.
///
/// Produces:
/// - `<slot_staging>/Conn Web.bundle/Contents/Info.plist`
/// - `<slot_staging>/Conn Web.bundle/Contents/Frameworks/Chromium Embedded Framework.framework/...`
/// - `<slot_staging>/notices/{LICENSE.txt,CREDITS.html,README.txt}`
fn extract_signed_zip_safe(
    zip_path: &Path,
    config: &OfficialRuntimeConfig,
    policy: OfficialPolicy<'_>,
    slot_staging: &Path,
) -> Result<ExtractionResult, WebError> {
    let zip_meta = fs::symlink_metadata(zip_path)?;
    if !zip_meta.file_type().is_file() {
        return Err(WebError::Integrity(
            "official CEF ZIP must be a regular non-symlink file".into(),
        ));
    }

    let mut file = File::open(zip_path)?;
    let (actual_bytes, actual_sha256) = hash_file_sha256(&mut file)?;
    if actual_bytes < policy.bounds.min_zip_bytes || actual_bytes > policy.bounds.max_zip_bytes {
        return Err(WebError::Integrity(format!(
            "signed CEF ZIP size {actual_bytes} outside allowed {}..={} bytes",
            policy.bounds.min_zip_bytes, policy.bounds.max_zip_bytes
        )));
    }
    if actual_bytes != config.archive_bytes {
        return Err(WebError::Integrity(format!(
            "signed CEF ZIP size {actual_bytes} does not match Info.plist OrbitCefArchiveBytes {}",
            config.archive_bytes
        )));
    }
    if actual_sha256 != config.archive_sha256 {
        return Err(WebError::Integrity(
            "signed CEF ZIP SHA-256 does not match Info.plist OrbitCefArchiveSha256".into(),
        ));
    }

    // Verify ZIP magic PK\x03\x04 at offset 0.
    file.seek(SeekFrom::Start(0))?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)?;
    if u32::from_le_bytes(magic) != ZIP_LOCAL_HEADER_SIG {
        return Err(WebError::Integrity(
            "signed CEF runtime archive is missing ZIP local file header magic".into(),
        ));
    }

    let (cd_offset, cd_size, total_entries) =
        parse_zip_eocd(&mut file, actual_bytes, policy.bounds)?;
    let entries = parse_zip_central_directory(
        &mut file,
        cd_offset,
        cd_size,
        total_entries,
        &config.package_root,
        policy,
    )?;

    let bundle_contents = slot_staging.join(RUNTIME_BUNDLE_NAME).join("Contents");
    let frameworks_dir = bundle_contents.join("Frameworks");
    let fw_dest_root = frameworks_dir.join(FRAMEWORK_NAME);
    let notices_dest_root = slot_staging.join(NOTICES_DIR_NAME);
    create_dir_tree_0755(&fw_dest_root)?;
    create_dir_tree_0755(&notices_dest_root)?;

    let native_set: BTreeSet<&str> = FRAMEWORK_NATIVE_SPECS.iter().map(|s| s.rel_path).collect();
    let notice_map: BTreeMap<&str, &NoticeSpec> =
        policy.notices.iter().map(|n| (n.rel_path, n)).collect();
    let root_prefix = format!("{}/", config.package_root);
    let fw_prefix = format!("{FRAMEWORK_NAME}/");

    let mut extracted_files: BTreeMap<String, ManifestFileEntry> = BTreeMap::new();
    let mut total_extracted: u64 = 0;

    for entry in &entries {
        if entry.name == config.package_root {
            continue;
        }
        let Some(rel_in_pkg) = entry.name.strip_prefix(&root_prefix) else {
            return Err(WebError::Integrity(format!(
                "ZIP entry {:?} sits outside {}",
                entry.name, config.package_root
            )));
        };

        // Determine destination path inside slot_staging and slot-relative manifest path.
        let (dest_path, slot_rel, expected_exec, expected_notice) = if rel_in_pkg == FRAMEWORK_NAME
        {
            if !entry.is_dir {
                return Err(WebError::Integrity(format!(
                    "{FRAMEWORK_NAME} must be a directory"
                )));
            }
            continue;
        } else if let Some(fw_rel) = rel_in_pkg.strip_prefix(&fw_prefix) {
            let dest = fw_dest_root.join(fw_rel);
            let slot_rel =
                format!("{RUNTIME_BUNDLE_NAME}/Contents/Frameworks/{FRAMEWORK_NAME}/{fw_rel}");
            let is_native = !entry.is_dir && native_set.contains(fw_rel);
            (dest, slot_rel, is_native, None)
        } else if rel_in_pkg == NOTICES_DIR_NAME {
            if !entry.is_dir {
                return Err(WebError::Integrity("notices must be a directory".into()));
            }
            continue;
        } else if let Some(spec) = notice_map.get(rel_in_pkg).copied() {
            if entry.is_dir {
                return Err(WebError::Integrity(format!(
                    "redistribution notice {rel_in_pkg} must be a regular file"
                )));
            }
            let dest = slot_staging.join(rel_in_pkg);
            (dest, rel_in_pkg.to_owned(), false, Some(spec))
        } else {
            return Err(WebError::Integrity(format!(
                "unexpected entry in signed CEF ZIP: {rel_in_pkg:?}"
            )));
        };

        if entry.is_dir {
            create_dir_tree_0755(&dest_path)?;
            continue;
        }

        let perm = entry.unix_mode & 0o777;
        if expected_exec {
            if perm != 0o755 {
                return Err(WebError::Integrity(format!(
                    "native binary {slot_rel} has mode 0o{perm:o}, expected 0o755"
                )));
            }
        } else if (perm & 0o111) != 0 {
            return Err(WebError::Integrity(format!(
                "non-native file {slot_rel} has disallowed execute mode 0o{perm:o}"
            )));
        }

        let payload_offset = verify_zip_local_header(&mut file, entry, cd_offset)?;
        if let Some(parent) = dest_path.parent() {
            create_dir_tree_0755(parent)?;
        }

        let remaining = policy
            .bounds
            .max_extracted_bytes
            .checked_sub(total_extracted)
            .ok_or_else(|| {
                WebError::Integrity("signed CEF ZIP exceeded extracted byte limit".into())
            })?;
        if entry.uncompressed_size > remaining {
            return Err(WebError::Integrity(format!(
                "signed CEF ZIP extracted bytes exceed cap {}",
                policy.bounds.max_extracted_bytes
            )));
        }

        let target_mode = if expected_exec { 0o755 } else { 0o644 };
        let (written_bytes, file_sha256, header_prefix) = extract_zip_member(
            &mut file,
            payload_offset,
            entry,
            &dest_path,
            target_mode,
            remaining,
        )?;
        total_extracted = total_extracted.saturating_add(written_bytes);

        if !expected_exec && is_macho_header(&header_prefix) {
            return Err(WebError::Integrity(format!(
                "unauthorized Mach-O binary in signed CEF ZIP: {slot_rel}"
            )));
        }
        if let Some(notice_spec) = expected_notice
            && (written_bytes != notice_spec.expected_bytes
                || file_sha256 != notice_spec.expected_sha256)
        {
            return Err(WebError::Integrity(format!(
                "redistribution notice {} size/SHA-256 mismatch",
                notice_spec.rel_path
            )));
        }

        extracted_files.insert(
            slot_rel,
            ManifestFileEntry {
                bytes: written_bytes,
                sha256: file_sha256,
                mode: target_mode,
            },
        );
    }

    // Write minimal non-launchable `Conn Web.bundle/Contents/Info.plist`.
    let web_plist_bytes = official_runtime_bundle_plist();
    let web_plist_path = bundle_contents.join("Info.plist");
    let mut plist_file = open_create_new_nofollow(&web_plist_path, 0o644)?;
    plist_file.write_all(web_plist_bytes.as_bytes())?;
    plist_file.sync_all()?;
    set_unix_mode(&web_plist_path, 0o644)?;
    let web_plist_sha256 = hex(&Sha256::digest(web_plist_bytes.as_bytes()));
    extracted_files.insert(
        format!("{RUNTIME_BUNDLE_NAME}/Contents/Info.plist"),
        ManifestFileEntry {
            bytes: web_plist_bytes.len() as u64,
            sha256: web_plist_sha256,
            mode: 0o644,
        },
    );

    Ok(ExtractionResult {
        files: extracted_files,
    })
}

fn parse_zip_eocd(
    file: &mut File,
    file_len: u64,
    bounds: ZipBounds,
) -> Result<(u64, u64, usize), WebError> {
    if file_len < 22 {
        return Err(WebError::Integrity(
            "ZIP archive truncated (< 22 bytes)".into(),
        ));
    }
    let tail_len = usize::try_from(file_len.min(65_557)).unwrap_or(65_557);
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;

    let mut eocd_pos: Option<usize> = None;
    for pos in (0..=tail_len - 22).rev() {
        if read_u32_le(&tail, pos) == Some(ZIP_EOCD_SIG) {
            let comment_len = usize::from(read_u16_le(&tail, pos + 20).unwrap_or(u16::MAX));
            if pos + 22 + comment_len == tail_len {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd_rel = eocd_pos
        .ok_or_else(|| WebError::Integrity("ZIP archive missing valid EOCD record".into()))?;
    let eocd_abs = tail_start + eocd_rel as u64;

    let disk_num = read_u16_le(&tail, eocd_rel + 4).unwrap_or(u16::MAX);
    let cd_disk = read_u16_le(&tail, eocd_rel + 6).unwrap_or(u16::MAX);
    let entries_on_disk = u64::from(read_u16_le(&tail, eocd_rel + 8).unwrap_or(0));
    let entries_total = u64::from(read_u16_le(&tail, eocd_rel + 10).unwrap_or(0));
    let mut cd_size = u64::from(read_u32_le(&tail, eocd_rel + 12).unwrap_or(0));
    let mut cd_offset = u64::from(read_u32_le(&tail, eocd_rel + 16).unwrap_or(0));
    let mut total_entries_u64 = entries_total;

    if disk_num != 0 || cd_disk != 0 {
        return Err(WebError::Integrity(
            "multi-disk ZIP archives are not supported".into(),
        ));
    }

    // Handle ZIP64 EOCD locator immediately preceding EOCD when sentinel fields are present.
    let needs_zip64 = entries_on_disk == u64::from(u16::MAX)
        || entries_total == u64::from(u16::MAX)
        || cd_size == u64::from(u32::MAX)
        || cd_offset == u64::from(u32::MAX);
    if needs_zip64 {
        if eocd_abs < 20 {
            return Err(WebError::Integrity("truncated ZIP64 EOCD locator".into()));
        }
        file.seek(SeekFrom::Start(eocd_abs - 20))?;
        let mut loc = [0u8; 20];
        file.read_exact(&mut loc)?;
        if read_u32_le(&loc, 0) != Some(ZIP64_LOCATOR_SIG) {
            return Err(WebError::Integrity("missing ZIP64 EOCD locator".into()));
        }
        let z64_disk = read_u32_le(&loc, 4).unwrap_or(u32::MAX);
        let z64_off = read_u64_le(&loc, 8).unwrap_or(u64::MAX);
        let z64_disks = read_u32_le(&loc, 16).unwrap_or(0);
        if z64_disk != 0 || z64_disks != 1 || z64_off.saturating_add(56) > eocd_abs - 20 {
            return Err(WebError::Integrity("invalid ZIP64 EOCD locator".into()));
        }
        file.seek(SeekFrom::Start(z64_off))?;
        let mut z64 = [0u8; 56];
        file.read_exact(&mut z64)?;
        if read_u32_le(&z64, 0) != Some(ZIP64_EOCD_SIG) {
            return Err(WebError::Integrity("invalid ZIP64 EOCD signature".into()));
        }
        let z64_entries_disk = read_u64_le(&z64, 24).unwrap_or(0);
        let z64_entries_total = read_u64_le(&z64, 32).unwrap_or(0);
        if z64_entries_disk != z64_entries_total {
            return Err(WebError::Integrity(
                "ZIP64 disk/total entry count mismatch".into(),
            ));
        }
        total_entries_u64 = z64_entries_total;
        cd_size = read_u64_le(&z64, 40).unwrap_or(0);
        cd_offset = read_u64_le(&z64, 48).unwrap_or(0);
    } else if entries_on_disk != entries_total {
        return Err(WebError::Integrity(
            "ZIP disk/total entry count mismatch".into(),
        ));
    }

    if total_entries_u64 == 0 || total_entries_u64 > bounds.max_entries as u64 {
        return Err(WebError::Integrity(format!(
            "ZIP entry count {total_entries_u64} outside 1..={}",
            bounds.max_entries
        )));
    }
    if cd_size > bounds.max_central_dir_bytes {
        return Err(WebError::Integrity(format!(
            "ZIP central directory size {cd_size} exceeds cap {}",
            bounds.max_central_dir_bytes
        )));
    }
    if cd_offset
        .checked_add(cd_size)
        .is_none_or(|end| end > eocd_abs)
    {
        return Err(WebError::Integrity(
            "ZIP central directory bounds extend past EOCD".into(),
        ));
    }
    let total_entries = usize::try_from(total_entries_u64)
        .map_err(|_| WebError::Integrity("ZIP entry count overflow".into()))?;
    Ok((cd_offset, cd_size, total_entries))
}

fn parse_zip_central_directory(
    file: &mut File,
    cd_offset: u64,
    cd_size: u64,
    total_entries: usize,
    package_root: &str,
    policy: OfficialPolicy<'_>,
) -> Result<Vec<ZipCentralEntry>, WebError> {
    let cd_len = usize::try_from(cd_size)
        .map_err(|_| WebError::Integrity("ZIP central directory size overflow".into()))?;
    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd = vec![0u8; cd_len];
    file.read_exact(&mut cd)?;

    let root_prefix = format!("{package_root}/");
    let mut entries = Vec::with_capacity(total_entries);
    let mut seen_lower: BTreeSet<String> = BTreeSet::new();
    let mut seen_dirs: BTreeSet<String> = BTreeSet::new();
    let mut seen_files: BTreeSet<String> = BTreeSet::new();
    let mut pos = 0usize;

    for _ in 0..total_entries {
        if pos.checked_add(46).is_none_or(|end| end > cd.len()) {
            return Err(WebError::Integrity(
                "truncated ZIP central directory header".into(),
            ));
        }
        if read_u32_le(&cd, pos) != Some(ZIP_CENTRAL_HEADER_SIG) {
            return Err(WebError::Integrity(
                "invalid ZIP central directory entry signature".into(),
            ));
        }
        let version_made_by = read_u16_le(&cd, pos + 4).unwrap_or(0);
        let create_system = (version_made_by >> 8) as u8;
        let flags = read_u16_le(&cd, pos + 8).unwrap_or(0);
        let method = read_u16_le(&cd, pos + 10).unwrap_or(u16::MAX);
        let crc32 = read_u32_le(&cd, pos + 16).unwrap_or(0);
        let mut comp_size = u64::from(read_u32_le(&cd, pos + 20).unwrap_or(0));
        let mut uncomp_size = u64::from(read_u32_le(&cd, pos + 24).unwrap_or(0));
        let name_len = usize::from(read_u16_le(&cd, pos + 28).unwrap_or(0));
        let extra_len = usize::from(read_u16_le(&cd, pos + 30).unwrap_or(0));
        let comment_len = usize::from(read_u16_le(&cd, pos + 32).unwrap_or(0));
        let external_attr = read_u32_le(&cd, pos + 38).unwrap_or(0);
        let mut local_offset = u64::from(read_u32_le(&cd, pos + 42).unwrap_or(0));

        let name_start = pos + 46;
        let extra_start = name_start
            .checked_add(name_len)
            .ok_or_else(|| WebError::Integrity("ZIP header offset overflow".into()))?;
        let comment_start = extra_start
            .checked_add(extra_len)
            .ok_or_else(|| WebError::Integrity("ZIP header offset overflow".into()))?;
        let next_pos = comment_start
            .checked_add(comment_len)
            .ok_or_else(|| WebError::Integrity("ZIP header offset overflow".into()))?;
        if next_pos > cd.len() {
            return Err(WebError::Integrity(
                "truncated ZIP central directory variable fields".into(),
            ));
        }

        let raw_name = std::str::from_utf8(&cd[name_start..extra_start])
            .map_err(|_| WebError::Integrity("ZIP entry filename is not valid UTF-8".into()))?;
        let extra = &cd[extra_start..comment_start];
        apply_zip64_extra(extra, &mut uncomp_size, &mut comp_size, &mut local_offset)?;

        if (flags & ZIP_FLAG_ENCRYPTED) != 0 {
            return Err(WebError::Integrity(format!(
                "encrypted ZIP entry is forbidden: {raw_name:?}"
            )));
        }
        if method != ZIP_METHOD_STORED && method != ZIP_METHOD_DEFLATED {
            return Err(WebError::Integrity(format!(
                "unsupported ZIP compression method {method} for {raw_name:?}"
            )));
        }
        if create_system != ZIP_CREATE_SYSTEM_UNIX {
            return Err(WebError::Integrity(format!(
                "ZIP entry {raw_name:?} lacks Unix create_system (got {create_system})"
            )));
        }

        let unix_mode = external_attr >> 16;
        let ftype = unix_mode & UNIX_FILE_TYPE_MASK;
        let is_dir = ftype == UNIX_S_IFDIR;
        let is_reg = ftype == UNIX_S_IFREG;
        if ftype == UNIX_S_IFLNK {
            return Err(WebError::Integrity(format!(
                "symlink entry is forbidden in signed CEF ZIP: {raw_name:?}"
            )));
        }
        if !is_dir && !is_reg {
            return Err(WebError::Integrity(format!(
                "disallowed Unix file type 0o{ftype:o} in signed CEF ZIP: {raw_name:?}"
            )));
        }
        if is_dir && (uncomp_size != 0 || comp_size != 0) {
            return Err(WebError::Integrity(format!(
                "directory ZIP entry carries payload: {raw_name:?}"
            )));
        }
        if !is_dir && raw_name.ends_with('/') {
            return Err(WebError::Integrity(format!(
                "non-directory ZIP entry ends with '/': {raw_name:?}"
            )));
        }

        let norm = validate_archive_rel_path(raw_name)?;
        if norm != package_root && !norm.starts_with(&root_prefix) {
            return Err(WebError::Integrity(format!(
                "ZIP entry {norm:?} sits outside pinned root {package_root:?}"
            )));
        }
        if norm == package_root && !is_dir {
            return Err(WebError::Integrity(format!(
                "ZIP root {package_root:?} must be a directory"
            )));
        }

        let lower = norm.to_ascii_lowercase();
        if !seen_lower.insert(lower) {
            return Err(WebError::Integrity(format!(
                "duplicate or case-colliding ZIP entry: {norm:?}"
            )));
        }
        validate_unix_mode(&norm, unix_mode, is_dir)?;

        if let Some(rel) = norm.strip_prefix(&root_prefix) {
            // Check nested bundle and ancestor/child collisions.
            let segs: Vec<&str> = rel.split('/').collect();
            for i in 1..segs.len() {
                let parent = segs[..i].join("/");
                if seen_files.contains(&parent) {
                    return Err(WebError::Integrity(format!(
                        "ZIP entry {rel:?} collides with file ancestor {parent:?}"
                    )));
                }
                seen_dirs.insert(parent);
            }
            if is_dir {
                if seen_files.contains(rel) {
                    return Err(WebError::Integrity(format!(
                        "ZIP directory {rel:?} collides with file entry"
                    )));
                }
                seen_dirs.insert(rel.to_owned());
            } else {
                if seen_dirs.contains(rel) {
                    return Err(WebError::Integrity(format!(
                        "ZIP file {rel:?} collides with directory entry"
                    )));
                }
                seen_files.insert(rel.to_owned());
            }
        }

        if uncomp_size > policy.bounds.max_extracted_bytes {
            return Err(WebError::Integrity(format!(
                "ZIP entry {norm:?} uncompressed size exceeds cap {}",
                policy.bounds.max_extracted_bytes
            )));
        }

        entries.push(ZipCentralEntry {
            name: norm,
            flags,
            method,
            crc32,
            compressed_size: comp_size,
            uncompressed_size: uncomp_size,
            local_header_offset: local_offset,
            unix_mode,
            is_dir,
        });
        pos = next_pos;
    }

    if pos != cd.len() {
        return Err(WebError::Integrity(
            "unexpected trailing bytes in ZIP central directory".into(),
        ));
    }

    Ok(entries)
}

fn apply_zip64_extra(
    extra: &[u8],
    uncomp_size: &mut u64,
    comp_size: &mut u64,
    local_offset: &mut u64,
) -> Result<(), WebError> {
    let need_uncomp = *uncomp_size == u64::from(u32::MAX);
    let need_comp = *comp_size == u64::from(u32::MAX);
    let need_off = *local_offset == u64::from(u32::MAX);
    if !need_uncomp && !need_comp && !need_off {
        return Ok(());
    }
    let mut off = 0usize;
    while off + 4 <= extra.len() {
        let header_id = read_u16_le(extra, off).unwrap_or(0);
        let data_size = usize::from(read_u16_le(extra, off + 2).unwrap_or(0));
        off += 4;
        if off + data_size > extra.len() {
            return Err(WebError::Integrity("truncated ZIP extra field".into()));
        }
        if header_id == 0x0001 {
            let block = &extra[off..off + data_size];
            let mut bpos = 0usize;
            if need_uncomp {
                *uncomp_size = read_u64_le(block, bpos).ok_or_else(|| {
                    WebError::Integrity("truncated ZIP64 uncompressed size".into())
                })?;
                bpos += 8;
            }
            if need_comp {
                *comp_size = read_u64_le(block, bpos)
                    .ok_or_else(|| WebError::Integrity("truncated ZIP64 compressed size".into()))?;
                bpos += 8;
            }
            if need_off {
                *local_offset = read_u64_le(block, bpos)
                    .ok_or_else(|| WebError::Integrity("truncated ZIP64 local offset".into()))?;
            }
            return Ok(());
        }
        off += data_size;
    }
    Err(WebError::Integrity(
        "ZIP entry uses 0xFFFFFFFF sentinel without ZIP64 extra field".into(),
    ))
}

fn verify_zip_local_header(
    file: &mut File,
    entry: &ZipCentralEntry,
    cd_offset: u64,
) -> Result<u64, WebError> {
    if entry.local_header_offset.saturating_add(30) > cd_offset {
        return Err(WebError::Integrity(format!(
            "ZIP local header offset out of bounds for {:?}",
            entry.name
        )));
    }
    file.seek(SeekFrom::Start(entry.local_header_offset))?;
    let mut hdr = [0u8; 30];
    file.read_exact(&mut hdr)?;
    if read_u32_le(&hdr, 0) != Some(ZIP_LOCAL_HEADER_SIG) {
        return Err(WebError::Integrity(format!(
            "missing ZIP local header magic for {:?}",
            entry.name
        )));
    }
    let local_flags = read_u16_le(&hdr, 6).unwrap_or(0);
    let local_method = read_u16_le(&hdr, 8).unwrap_or(u16::MAX);
    let local_crc = read_u32_le(&hdr, 14).unwrap_or(0);
    let local_comp = u64::from(read_u32_le(&hdr, 18).unwrap_or(0));
    let local_uncomp = u64::from(read_u32_le(&hdr, 22).unwrap_or(0));
    let local_name_len = usize::from(read_u16_le(&hdr, 26).unwrap_or(0));
    let local_extra_len = usize::from(read_u16_le(&hdr, 28).unwrap_or(0));

    let payload_offset = entry
        .local_header_offset
        .checked_add(30)
        .and_then(|v| v.checked_add(local_name_len as u64))
        .and_then(|v| v.checked_add(local_extra_len as u64))
        .ok_or_else(|| WebError::Integrity("ZIP local header offset overflow".into()))?;
    if payload_offset
        .checked_add(entry.compressed_size)
        .is_none_or(|end| end > cd_offset)
    {
        return Err(WebError::Integrity(format!(
            "ZIP member payload overlaps central directory for {:?}",
            entry.name
        )));
    }

    let mut local_name_bytes = vec![0u8; local_name_len];
    file.read_exact(&mut local_name_bytes)?;
    let local_name = std::str::from_utf8(&local_name_bytes).map_err(|_| {
        WebError::Integrity(format!(
            "ZIP local filename is not valid UTF-8 for {:?}",
            entry.name
        ))
    })?;
    let expected_raw = if entry.is_dir {
        format!("{}/", entry.name)
    } else {
        entry.name.clone()
    };
    if local_name != expected_raw && local_name.trim_end_matches('/') != entry.name {
        return Err(WebError::Integrity(format!(
            "ZIP local filename {local_name:?} disagrees with central directory {:?}",
            entry.name
        )));
    }
    if local_method != entry.method
        || (local_flags & ZIP_FLAG_ENCRYPTED) != (entry.flags & ZIP_FLAG_ENCRYPTED)
    {
        return Err(WebError::Integrity(format!(
            "ZIP local/central method or encryption mismatch for {:?}",
            entry.name
        )));
    }
    if (local_flags & ZIP_FLAG_DATA_DESCRIPTOR) == 0 {
        let comp_ok = local_comp == u64::from(u32::MAX) || local_comp == entry.compressed_size;
        let uncomp_ok =
            local_uncomp == u64::from(u32::MAX) || local_uncomp == entry.uncompressed_size;
        if local_crc != entry.crc32 || !comp_ok || !uncomp_ok {
            return Err(WebError::Integrity(format!(
                "ZIP local/central CRC or size mismatch for {:?}",
                entry.name
            )));
        }
    }
    Ok(payload_offset)
}

fn extract_zip_member(
    file: &mut File,
    payload_offset: u64,
    entry: &ZipCentralEntry,
    dest_path: &Path,
    mode: u32,
    remaining_cap: u64,
) -> Result<(u64, String, Vec<u8>), WebError> {
    file.seek(SeekFrom::Start(payload_offset))?;
    let compressed_reader = file.take(entry.compressed_size);
    let mut out = open_create_new_nofollow(dest_path, mode)?;
    let mut crc = Crc32Hasher::new();
    let mut sha = Sha256::new();
    let mut header_prefix = Vec::with_capacity(8);
    let mut written: u64 = 0;

    let copy_bounded = |reader: &mut dyn Read,
                        out: &mut File,
                        crc: &mut Crc32Hasher,
                        sha: &mut Sha256,
                        header_prefix: &mut Vec<u8>,
                        written: &mut u64|
     -> Result<(), WebError> {
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            *written = written.saturating_add(n as u64);
            if *written > remaining_cap || *written > entry.uncompressed_size {
                return Err(WebError::Integrity(format!(
                    "ZIP member {:?} decompressed payload exceeded declared or global cap",
                    entry.name
                )));
            }
            if header_prefix.len() < 8 {
                let take = (8 - header_prefix.len()).min(n);
                header_prefix.extend_from_slice(&buf[..take]);
            }
            crc.update(&buf[..n]);
            sha.update(&buf[..n]);
            out.write_all(&buf[..n])?;
        }
        Ok(())
    };

    match entry.method {
        ZIP_METHOD_STORED => {
            let mut bounded = compressed_reader;
            copy_bounded(
                &mut bounded,
                &mut out,
                &mut crc,
                &mut sha,
                &mut header_prefix,
                &mut written,
            )?;
        }
        ZIP_METHOD_DEFLATED => {
            let mut decoder = DeflateDecoder::new(compressed_reader);
            copy_bounded(
                &mut decoder,
                &mut out,
                &mut crc,
                &mut sha,
                &mut header_prefix,
                &mut written,
            )?;
        }
        other => {
            return Err(WebError::Integrity(format!(
                "unsupported ZIP compression method {other}"
            )));
        }
    }

    if written != entry.uncompressed_size {
        return Err(WebError::Integrity(format!(
            "ZIP member {:?} decompressed size {written} != declared {}",
            entry.name, entry.uncompressed_size
        )));
    }
    let actual_crc = crc.finalize();
    if actual_crc != entry.crc32 {
        return Err(WebError::Integrity(format!(
            "ZIP member {:?} CRC-32 mismatch (0x{actual_crc:08x} != 0x{:08x})",
            entry.name, entry.crc32
        )));
    }
    out.sync_all()?;
    set_unix_mode(dest_path, mode)?;
    Ok((written, hex(&sha.finalize()), header_prefix))
}

fn validate_archive_rel_path(raw: &str) -> Result<String, WebError> {
    if raw.contains('\0') || raw.contains('\\') {
        return Err(WebError::Integrity(format!(
            "unsafe path character in archive entry {raw:?}"
        )));
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(WebError::Integrity(format!(
            "control character in archive entry {raw:?}"
        )));
    }
    if raw.starts_with('/') {
        return Err(WebError::Integrity(format!(
            "absolute path not allowed in archive: {raw:?}"
        )));
    }
    let norm = raw.trim_end_matches('/');
    if norm.is_empty() {
        return Err(WebError::Integrity(format!("empty archive path: {raw:?}")));
    }
    for seg in norm.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg == "__MACOSX"
            || seg == ".DS_Store"
            || seg.starts_with("._")
        {
            return Err(WebError::Integrity(format!(
                "unsafe or disallowed path segment {seg:?} in {raw:?}"
            )));
        }
    }
    // Also verify Rust's Path component view sees only Normal components.
    for comp in Path::new(norm).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(WebError::Integrity(format!(
                "non-normal path component in {raw:?}"
            )));
        }
    }
    Ok(norm.to_owned())
}

fn validate_unix_mode(label: &str, mode: u32, is_dir: bool) -> Result<u32, WebError> {
    let perm = mode & 0o7777;
    if (perm & 0o7000) != 0 {
        return Err(WebError::Integrity(format!(
            "{label}: setuid/setgid/sticky mode 0o{perm:o} is not allowed"
        )));
    }
    if (perm & 0o022) != 0 {
        return Err(WebError::Integrity(format!(
            "{label}: group/world-writable mode 0o{perm:o} is not allowed"
        )));
    }
    if is_dir {
        if (perm & 0o777) != 0o755 {
            return Err(WebError::Integrity(format!(
                "{label}: directory mode 0o{perm:o}, expected 0o755"
            )));
        }
    } else if (perm & 0o444) != 0o444 {
        return Err(WebError::Integrity(format!(
            "{label}: file mode 0o{perm:o} is not readable"
        )));
    }
    Ok(perm)
}

fn create_dir_tree_0755(path: &Path) -> Result<(), WebError> {
    if path.exists() {
        reject_symlink_path(path)?;
        return Ok(());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        create_dir_tree_0755(parent)?;
    }
    match fs::create_dir(path) {
        Ok(()) => set_unix_mode(path, 0o755),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            reject_symlink_path(path)?;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

#[cfg(unix)]
fn set_unix_mode(path: &Path, mode: u32) -> Result<(), WebError> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_unix_mode(_path: &Path, _mode: u32) -> Result<(), WebError> {
    Ok(())
}

fn official_runtime_bundle_plist() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>{OFFICIAL_WEB_BUNDLE_ID}</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>Conn Web</string>
  <key>CFBundlePackageType</key><string>BNDL</string>
  <key>CFBundleShortVersionString</key><string>1.0</string>
  <key>CFBundleVersion</key><string>1</string>
</dict>
</plist>
"#
    )
}

// ---------------------------------------------------------------------------
// Developer ID Signature Verification (macOS `/usr/bin/codesign` + testable parsers)
// ---------------------------------------------------------------------------

/// Entitlement policy enforced on a verified Developer ID binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntitlementPolicy {
    /// Zero entitlements permitted (framework dylibs, framework bundle, `conn-cef-helper`).
    None,
    /// Exactly `com.apple.security.cs.allow-jit = true` and no other entitlements
    /// (`conn-cef-renderer`). Library Validation stays enabled.
    AllowJitOnly,
}

/// Target specification for Developer ID signature verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SignedTargetSpec<'a> {
    pub(crate) identifier: &'a str,
    pub(crate) entitlements: EntitlementPolicy,
    pub(crate) deep: bool,
    /// When `true`, also runs `codesign -d -r-` to verify the embedded designated requirement
    /// text in addition to `--verify --strict --test-requirement`. Used on fresh install.
    pub(crate) check_embedded_requirement: bool,
}

/// Verified cryptographic identity returned by [`SignatureVerifier`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifiedSignature {
    pub(crate) cdhash: String,
}

/// Abstraction over macOS code-signature verification so all policy, manifest,
/// and cache reuse paths can be thoroughly unit-tested offline on Linux.
pub(crate) trait SignatureVerifier {
    fn verify_target(
        &self,
        target: &Path,
        spec: &SignedTargetSpec<'_>,
    ) -> Result<VerifiedSignature, WebError>;
}

/// Production macOS verifier backed by `/usr/bin/codesign`.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct MacCodesignVerifier;

#[cfg(target_os = "macos")]
impl SignatureVerifier for MacCodesignVerifier {
    fn verify_target(
        &self,
        target: &Path,
        spec: &SignedTargetSpec<'_>,
    ) -> Result<VerifiedSignature, WebError> {
        use std::process::Command;

        const CODESIGN_PATH: &str = "/usr/bin/codesign";

        let target_str = target
            .to_str()
            .ok_or_else(|| WebError::Integrity("signed target path is not valid UTF-8".into()))?;
        let expected_req = designated_requirement_for(spec.identifier);
        let test_req = format!("={expected_req}");

        // 1. Cryptographically verify signature integrity, CodeResources, certificate chain,
        //    Developer ID OIDs, Team ID `9SVJ4SYB9B`, and exact signing identifier.
        let mut verify_args = vec!["--verify", "--strict"];
        if spec.deep {
            verify_args.push("--deep");
        }
        verify_args.extend(["--verbose=2", "--test-requirement", &test_req, target_str]);
        let verify_out = Command::new(CODESIGN_PATH)
            .args(&verify_args)
            .output()
            .map_err(|err| WebError::Integrity(format!("failed to invoke codesign: {err}")))?;
        if !verify_out.status.success() {
            return Err(WebError::Integrity(format!(
                "codesign --verify failed for {} ({})",
                spec.identifier,
                target.display()
            )));
        }

        // 2. Single combined display call: `-dvvv` writes full signature details (including
        //    `CDHash` / `CandidateCDHash sha256`, `flags=...(runtime)`, `Timestamp`, and 3-cert
        //    Apple Developer ID authority chain) to stderr, while `--entitlements - --xml`
        //    writes the XML entitlements plist to stdout.
        let details_out = Command::new(CODESIGN_PATH)
            .args(["-dvvv", "--entitlements", "-", "--xml", target_str])
            .output()
            .map_err(|err| {
                WebError::Integrity(format!("failed to invoke codesign -dvvv: {err}"))
            })?;
        if !details_out.status.success() {
            return Err(WebError::Integrity(format!(
                "codesign -dvvv failed for {}",
                spec.identifier
            )));
        }
        let details_stderr = String::from_utf8_lossy(&details_out.stderr);
        let cdhash = verify_signature_details(&details_stderr, spec.identifier)?;
        let ent_stdout = String::from_utf8_lossy(&details_out.stdout);
        verify_entitlements(&ent_stdout, spec.entitlements)?;

        // 3. On fresh install, also inspect embedded designated requirement text via `-d -r-`.
        if spec.check_embedded_requirement {
            let req_out = Command::new(CODESIGN_PATH)
                .args(["-d", "-r-", target_str])
                .output()
                .map_err(|err| {
                    WebError::Integrity(format!("failed to invoke codesign -d -r-: {err}"))
                })?;
            if !req_out.status.success() {
                return Err(WebError::Integrity(format!(
                    "codesign -d -r- failed for {}",
                    spec.identifier
                )));
            }
            let combined_req = format!(
                "{}\n{}",
                String::from_utf8_lossy(&req_out.stdout),
                String::from_utf8_lossy(&req_out.stderr)
            );
            verify_designated_requirement(&combined_req, &expected_req)?;
        }

        Ok(VerifiedSignature { cdhash })
    }
}

/// Parses and validates `codesign -dvvv` stderr output for trusted team `9SVJ4SYB9B`,
/// Developer ID Application authority chain, hardened runtime, secure timestamp,
/// exact `Identifier`, and SHA-256 `CDHash` (`CDHash=` / `CandidateCDHash sha256=`).
pub(crate) fn verify_signature_details(
    details: &str,
    expected_identifier: &str,
) -> Result<String, WebError> {
    let mut identifiers = Vec::new();
    let mut teams = Vec::new();
    let mut authorities = Vec::new();
    let mut primary_cdhashes = Vec::new();
    let mut candidate_sha256_cdhashes = Vec::new();
    let mut candidate_full_sha256_cdhashes = Vec::new();
    let mut has_runtime = false;
    let mut has_timestamp = false;
    let mut is_adhoc = false;

    for raw in details.lines() {
        let line = raw.trim();
        if let Some(id) = line.strip_prefix("Identifier=") {
            identifiers.push(id);
        } else if let Some(team) = line.strip_prefix("TeamIdentifier=") {
            teams.push(team);
        } else if let Some(auth) = line.strip_prefix("Authority=") {
            authorities.push(auth);
        } else if let Some(hash) = line.strip_prefix("CDHash=") {
            let trimmed = hash.trim().to_ascii_lowercase();
            if trimmed.len() >= 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                primary_cdhashes.push(trimmed);
            } else {
                return Err(WebError::Integrity(format!(
                    "malformed CDHash in signature details for {expected_identifier}"
                )));
            }
        } else if let Some(hash) = line.strip_prefix("CandidateCDHash sha256=") {
            let trimmed = hash.trim().to_ascii_lowercase();
            if trimmed.len() >= 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                candidate_sha256_cdhashes.push(trimmed);
            } else {
                return Err(WebError::Integrity(format!(
                    "malformed CandidateCDHash sha256 in signature details for {expected_identifier}"
                )));
            }
        } else if let Some(hash) = line.strip_prefix("CandidateCDHashFull sha256=") {
            let trimmed = hash.trim().to_ascii_lowercase();
            if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                candidate_full_sha256_cdhashes.push(trimmed);
            } else {
                return Err(WebError::Integrity(format!(
                    "malformed CandidateCDHashFull sha256 in signature details for {expected_identifier}"
                )));
            }
        } else if line == "Signature=adhoc" {
            is_adhoc = true;
        } else if let Some(ts) = line.strip_prefix("Timestamp=")
            && !ts.trim().is_empty()
            && !ts.trim().eq_ignore_ascii_case("none")
        {
            has_timestamp = true;
        }
        if has_hardened_runtime_flag(line) {
            has_runtime = true;
        }
    }

    if is_adhoc {
        return Err(WebError::Integrity(
            "signature is ad-hoc; Developer ID Application signature is required".into(),
        ));
    }
    if identifiers.len() != 1 || identifiers[0] != expected_identifier {
        return Err(WebError::Integrity(format!(
            "signed Identifier did not match expected {expected_identifier}"
        )));
    }
    if teams.len() != 1 || teams[0] != TRUSTED_TEAM_ID {
        return Err(WebError::Integrity(format!(
            "signed TeamIdentifier did not match trusted team {TRUSTED_TEAM_ID}"
        )));
    }
    if !has_runtime {
        return Err(WebError::Integrity(format!(
            "signature for {expected_identifier} does not enable hardened runtime"
        )));
    }
    if !has_timestamp {
        return Err(WebError::Integrity(format!(
            "signature for {expected_identifier} does not carry a secure timestamp"
        )));
    }
    let leaf_suffix = format!(" ({TRUSTED_TEAM_ID})");
    let leaf_ok = authorities.first().is_some_and(|leaf| {
        leaf.strip_prefix("Developer ID Application: ")
            .and_then(|rest| rest.strip_suffix(&leaf_suffix))
            .is_some_and(|org| !org.trim().is_empty())
    });
    if authorities.len() != 3
        || !leaf_ok
        || authorities[1] != "Developer ID Certification Authority"
        || authorities[2] != "Apple Root CA"
    {
        return Err(WebError::Integrity(format!(
            "unexpected Developer ID authority chain for {expected_identifier}"
        )));
    }

    if primary_cdhashes.len() > 1
        || candidate_sha256_cdhashes.len() > 1
        || candidate_full_sha256_cdhashes.len() > 1
    {
        return Err(WebError::Integrity(format!(
            "ambiguous multiple CDHash values in signature details for {expected_identifier}"
        )));
    }

    let chosen = if let Some(primary) = primary_cdhashes.pop() {
        if let Some(cand) = candidate_sha256_cdhashes.first()
            && cand != &primary
        {
            return Err(WebError::Integrity(format!(
                "CDHash disagrees with CandidateCDHash sha256 for {expected_identifier}"
            )));
        }
        primary
    } else if let Some(cand) = candidate_sha256_cdhashes.pop() {
        cand
    } else if let Some(full) = candidate_full_sha256_cdhashes.first() {
        full[..40].to_owned()
    } else {
        return Err(WebError::Integrity(format!(
            "signature details for {expected_identifier} missing valid SHA-256 CDHash"
        )));
    };

    if let Some(full) = candidate_full_sha256_cdhashes.first()
        && !full.starts_with(&chosen)
    {
        return Err(WebError::Integrity(format!(
            "CDHash disagrees with CandidateCDHashFull sha256 for {expected_identifier}"
        )));
    }

    Ok(chosen)
}

fn has_hardened_runtime_flag(line: &str) -> bool {
    let Some(idx) = line.find("flags=0x") else {
        return false;
    };
    let rest = &line[idx + "flags=0x".len()..];
    let hex_len = rest.bytes().take_while(u8::is_ascii_hexdigit).count();
    if hex_len == 0 {
        return false;
    }
    let after_hex = &rest[hex_len..];
    let Some(inner) = after_hex
        .strip_prefix('(')
        .and_then(|s| s.split(')').next())
    else {
        return false;
    };
    inner.split(',').any(|flag| flag.trim() == "runtime")
}

/// Canonicalizes a `codesign -d -r-` designated requirement string.
pub(crate) fn canonical_requirement(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("/*") {
        normalized.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("*/") {
            let inside = after[..end].trim();
            if inside == "exists" {
                normalized.push_str("exists");
            } else {
                normalized.push_str("/*");
                normalized.push_str(&after[..end]);
                normalized.push_str("*/");
            }
            rest = &after[end + 2..];
        } else {
            normalized.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    normalized.push_str(rest);

    let mut unquoted = String::with_capacity(normalized.len());
    let bytes = normalized.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"'
            && let Some(rel_end) = normalized[i + 1..].find('"')
        {
            let token = &normalized[i + 1..i + 1 + rel_end];
            if !token.is_empty()
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
            {
                unquoted.push_str(token);
                i += rel_end + 2;
                continue;
            }
        }
        let Some(ch) = normalized[i..].chars().next() else {
            break;
        };
        unquoted.push(ch);
        i += ch.len_utf8();
    }

    unquoted.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Verifies `codesign -d -r-` output embeds the exact expected designated requirement.
pub(crate) fn verify_designated_requirement(output: &str, expected: &str) -> Result<(), WebError> {
    let lines: Vec<&str> = output
        .lines()
        .filter_map(|line| line.trim().strip_prefix("designated => "))
        .collect();
    if lines.len() != 1 {
        return Err(WebError::Integrity(format!(
            "expected one designated requirement, found {}",
            lines.len()
        )));
    }
    if canonical_requirement(lines[0]) != canonical_requirement(expected) {
        return Err(WebError::Integrity(
            "embedded designated requirement did not match approved Developer ID requirement"
                .into(),
        ));
    }
    Ok(())
}

/// Verifies `codesign -d --entitlements - --xml` output against [`EntitlementPolicy`].
///
/// Guarantees Library Validation is preserved (never permits
/// `com.apple.security.cs.disable-library-validation` or any unapproved entitlement).
pub(crate) fn verify_entitlements(stdout: &str, policy: EntitlementPolicy) -> Result<(), WebError> {
    let text = stdout.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return match policy {
            EntitlementPolicy::None => Ok(()),
            EntitlementPolicy::AllowJitOnly => Err(WebError::Integrity(format!(
                "signed binary missing required {ALLOW_JIT_ENTITLEMENT} entitlement"
            ))),
        };
    }

    let xml_start = text
        .find("<?xml")
        .or_else(|| text.find("<plist"))
        .ok_or_else(|| {
            WebError::Integrity("entitlements output is not a valid XML property list".into())
        })?;
    let plist_slice = &text[xml_start..];
    let val = plist::Value::from_reader_xml(plist_slice.as_bytes()).map_err(|err| {
        WebError::Integrity(format!("failed to parse signed entitlements plist: {err}"))
    })?;
    let dict = val.as_dictionary().ok_or_else(|| {
        WebError::Integrity("signed entitlements plist root must be a dictionary".into())
    })?;

    match policy {
        EntitlementPolicy::None => {
            if !dict.is_empty() {
                let keys: Vec<&str> = dict.keys().map(String::as_str).collect();
                return Err(WebError::Integrity(format!(
                    "signed binary carries disallowed entitlements (expected none): {keys:?}"
                )));
            }
            Ok(())
        }
        EntitlementPolicy::AllowJitOnly => {
            if dict.len() != 1
                || dict.get(ALLOW_JIT_ENTITLEMENT) != Some(&plist::Value::Boolean(true))
            {
                let keys: Vec<&str> = dict.keys().map(String::as_str).collect();
                return Err(WebError::Integrity(format!(
                    "signed renderer entitlements must be exactly {{{ALLOW_JIT_ENTITLEMENT}: true}} (got keys {keys:?})"
                )));
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Sealed Cache Manifest, Install, Reuse Verification & Helper Verification
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ManifestFileEntry {
    bytes: u64,
    sha256: String,
    mode: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OfficialCacheManifest {
    schema_version: u32,
    cef_version: String,
    platform: String,
    archive_sha256: String,
    archive_bytes: u64,
    package_root: String,
    target_cdhashes: BTreeMap<String, String>,
    files: BTreeMap<String, ManifestFileEntry>,
}

/// Depth of file-content hashing during cache reuse verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReuseHashMode {
    /// Hash unsealed files (`Info.plist`, `notices/*`, `_CodeSignature/CodeResources`)
    /// and rely on `codesign --verify --strict` + `CDHash` binding for the
    /// framework Mach-Os and sealed resources.
    SignatureBound,
    /// Re-hash every single file in the slot against `manifest.json` in addition to
    /// signature and inventory verification.
    #[cfg(test)]
    FullTree,
}

/// Installs an official signed CEF runtime ZIP from `zip_path` into `layout`'s versioned
/// official cache slot under `lock` (already acquired by the caller).
///
/// Extracts into a private `0700` staging directory, validates native inventory, notices,
/// and all 4 nested Developer ID signatures, writes `manifest.json`, and atomically
/// publishes the slot while preserving all other cached slots.
pub(crate) fn install_official_from_zip_locked(
    _lock: &CrossProcessInstallLock,
    zip_path: &Path,
    config: &OfficialRuntimeConfig,
    layout: &OfficialCacheLayout,
    policy: OfficialPolicy<'_>,
    verifier: &dyn SignatureVerifier,
) -> Result<(), WebError> {
    let staging = PrivateStagingDir::create(layout)?;
    let slot_staging = staging.path().join("slot");
    create_dir_0700_exclusive(&slot_staging)?;

    let extracted = extract_signed_zip_safe(zip_path, config, policy, &slot_staging)?;
    let target_cdhashes = verify_slot_contents(
        &slot_staging,
        policy,
        verifier,
        None,
        ReuseHashMode::SignatureBound,
    )?;

    let manifest = OfficialCacheManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        cef_version: config.cef_version.clone(),
        platform: config.platform.to_owned(),
        archive_sha256: config.archive_sha256.clone(),
        archive_bytes: config.archive_bytes,
        package_root: config.package_root.clone(),
        target_cdhashes,
        files: extracted.files,
    };
    let manifest_json = serde_json::to_vec_pretty(&manifest).map_err(|err| {
        WebError::Runtime(format!("failed to serialize official CEF manifest: {err}"))
    })?;
    let manifest_path = slot_staging.join(MANIFEST_FILE_NAME);
    let mut mf = open_create_new_nofollow(&manifest_path, 0o600)?;
    mf.write_all(&manifest_json)?;
    mf.sync_all()?;
    set_unix_mode(&manifest_path, 0o600)?;
    set_unix_mode(&slot_staging, 0o700)?;

    // Publish atomically into `<official_root>/<version>-<platform>/<archive_sha256>/`.
    let slot_dest = layout.slot_dir(config);
    let version_parent = slot_dest
        .parent()
        .ok_or_else(|| WebError::Runtime("invalid official cache slot path".into()))?;
    ensure_private_dir(version_parent)?;

    if fs::symlink_metadata(&slot_dest).is_ok() {
        let displaced = version_parent.join(format!(
            ".replaced-{}-{}",
            std::process::id(),
            STAGE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::rename(&slot_dest, &displaced)?;
        if let Err(err) = fs::rename(&slot_staging, &slot_dest) {
            let _ = fs::rename(&displaced, &slot_dest);
            return Err(err.into());
        }
        let _ = fs::remove_dir_all(&displaced);
    } else {
        fs::rename(&slot_staging, &slot_dest)?;
    }

    Ok(())
}

/// Fast non-network presence check for `WebRuntime::is_installed()` in official mode.
///
/// Checks private directory ownership, valid `manifest.json` matching `config`,
/// presence of all 4 native binaries, `_CodeSignature/CodeResources`, and all 3 notices.
/// Full signature and integrity verification always runs before any framework load.
pub(crate) fn is_official_slot_present(
    layout: &OfficialCacheLayout,
    config: &OfficialRuntimeConfig,
    policy: OfficialPolicy<'_>,
) -> bool {
    let slot_dir = layout.slot_dir(config);
    if check_owned_safe_dir(&slot_dir).is_err() {
        return false;
    }
    let Ok(manifest) = read_and_validate_manifest(&slot_dir, config) else {
        return false;
    };
    let fw_dir = layout.framework_dir(config);
    let natives_ok = FRAMEWORK_NATIVE_SPECS.iter().all(|spec| {
        fs::symlink_metadata(fw_dir.join(spec.rel_path)).is_ok_and(|m| m.file_type().is_file())
    });
    let code_res_ok = fs::symlink_metadata(fw_dir.join("_CodeSignature").join("CodeResources"))
        .is_ok_and(|m| m.file_type().is_file());
    let notices_ok = policy.notices.iter().all(|n| {
        fs::symlink_metadata(slot_dir.join(n.rel_path))
            .is_ok_and(|m| m.file_type().is_file() && m.len() == n.expected_bytes)
    });
    natives_ok && code_res_ok && notices_ok && !manifest.files.is_empty()
}

/// Verifies an installed official cache slot before loading or reusing it.
///
/// Enforces:
/// - Private directory ownership and no symlinks/hardlinks anywhere in the slot
/// - `manifest.json` matches exact `Info.plist` pin (`cef_version`, `platform`,
///   `archive_sha256`, `archive_bytes`)
/// - Exact file set, sizes, and Unix modes match `manifest.json`
/// - Native inventory is **exact**: only `Chromium Embedded Framework` + the 3 known
///   `Libraries/*.dylib` thin arm64 `MH_DYLIB` binaries inside `Conn Web.bundle`
/// - `Resources/Info.plist` and required resources match pinned upstream CEF
/// - All 3 redistribution notices match exact pinned sizes and SHA-256 digests
/// - All 4 nested Developer ID targets pass team `9SVJ4SYB9B`, identifier, hardened
///   runtime, timestamp, designated requirement, zero-entitlements, and `CDHash` checks
pub(crate) fn verify_cached_official_slot(
    layout: &OfficialCacheLayout,
    config: &OfficialRuntimeConfig,
    policy: OfficialPolicy<'_>,
    verifier: &dyn SignatureVerifier,
    hash_mode: ReuseHashMode,
) -> Result<(), WebError> {
    let slot_dir = layout.slot_dir(config);
    if fs::symlink_metadata(&slot_dir).is_err() {
        return Err(WebError::NotInstalled);
    }
    check_owned_safe_dir(&layout.official_root())?;
    if let Some(parent) = slot_dir.parent() {
        check_owned_safe_dir(parent)?;
    }
    check_owned_safe_dir(&slot_dir)?;

    let manifest = read_and_validate_manifest(&slot_dir, config)?;
    let _cdhashes = verify_slot_contents(&slot_dir, policy, verifier, Some(&manifest), hash_mode)?;
    Ok(())
}

/// Verifies both staged official helper executables in `<App>.app/Contents/MacOS/`.
pub(crate) fn verify_official_helpers(
    config: &OfficialRuntimeConfig,
    verifier: &dyn SignatureVerifier,
) -> Result<OfficialHelperPaths, WebError> {
    let helper_exe = config.helper_exe_path();
    let renderer_exe = config.renderer_exe_path();

    verify_staged_helper_binary(&helper_exe, HelperBinaryRole::Helper, verifier)?;
    verify_staged_helper_binary(&renderer_exe, HelperBinaryRole::Renderer, verifier)?;

    Ok(OfficialHelperPaths {
        helper_exe,
        renderer_exe,
    })
}

/// Verifies a single staged helper binary (`conn-cef-helper` or `conn-cef-renderer`).
pub(crate) fn verify_staged_helper_binary(
    exe_path: &Path,
    role: HelperBinaryRole,
    verifier: &dyn SignatureVerifier,
) -> Result<(), WebError> {
    let meta = fs::symlink_metadata(exe_path).map_err(|err| {
        WebError::Integrity(format!(
            "missing required official helper binary {}: {err}",
            exe_path.display()
        ))
    })?;
    if !meta.file_type().is_file() {
        return Err(WebError::Integrity(format!(
            "official helper {} must be a regular non-symlink file",
            exe_path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() != 1 {
            return Err(WebError::Integrity(format!(
                "official helper {} must not be hardlinked",
                exe_path.display()
            )));
        }
        let perm = meta.mode() & 0o7777;
        if (perm & 0o7022) != 0 || (perm & 0o111) == 0 {
            return Err(WebError::Integrity(format!(
                "official helper {} has unsafe mode 0o{perm:o}",
                exe_path.display()
            )));
        }
    }

    let spec = SignedTargetSpec {
        identifier: role.signing_identifier(),
        entitlements: role.entitlement_policy(),
        deep: false,
        check_embedded_requirement: false,
    };
    let _verified = verifier.verify_target(exe_path, &spec)?;
    Ok(())
}

fn read_and_validate_manifest(
    slot_dir: &Path,
    config: &OfficialRuntimeConfig,
) -> Result<OfficialCacheManifest, WebError> {
    let manifest_path = slot_dir.join(MANIFEST_FILE_NAME);
    let meta = fs::symlink_metadata(&manifest_path).map_err(|err| {
        WebError::Integrity(format!(
            "official CEF cache slot missing {MANIFEST_FILE_NAME}: {err}"
        ))
    })?;
    if !meta.file_type().is_file() {
        return Err(WebError::Integrity(format!(
            "{MANIFEST_FILE_NAME} must be a regular non-symlink file"
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() != 1 {
            return Err(WebError::Integrity(format!(
                "{MANIFEST_FILE_NAME} must not be hardlinked"
            )));
        }
        let perm = meta.mode() & 0o7777;
        if (perm & 0o7022) != 0 {
            return Err(WebError::Integrity(format!(
                "{MANIFEST_FILE_NAME} has unsafe permissions 0o{perm:o}"
            )));
        }
    }
    if meta.len() > 4 * 1024 * 1024 {
        return Err(WebError::Integrity(format!(
            "{MANIFEST_FILE_NAME} exceeds 4 MiB safety limit"
        )));
    }

    let bytes = fs::read(&manifest_path)?;
    let manifest: OfficialCacheManifest = serde_json::from_slice(&bytes)
        .map_err(|err| WebError::Integrity(format!("corrupt {MANIFEST_FILE_NAME}: {err}")))?;
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(WebError::Integrity(format!(
            "unsupported official cache manifest schema {}",
            manifest.schema_version
        )));
    }
    if manifest.cef_version != config.cef_version
        || manifest.platform != config.platform
        || manifest.archive_sha256 != config.archive_sha256
        || manifest.archive_bytes != config.archive_bytes
        || manifest.package_root != config.package_root
    {
        return Err(WebError::Integrity(
            "official CEF cache manifest does not match Info.plist pin".into(),
        ));
    }
    Ok(manifest)
}

fn verify_slot_contents(
    slot_dir: &Path,
    policy: OfficialPolicy<'_>,
    verifier: &dyn SignatureVerifier,
    expected_manifest: Option<&OfficialCacheManifest>,
    hash_mode: ReuseHashMode,
) -> Result<BTreeMap<String, String>, WebError> {
    let mut seen_lower: BTreeSet<String> = BTreeSet::new();
    let mut seen_files: BTreeMap<String, (u64, u32)> = BTreeMap::new();
    let mut seen_natives: BTreeSet<String> = BTreeSet::new();

    let native_map: BTreeMap<&str, &NativeBinarySpec> = FRAMEWORK_NATIVE_SPECS
        .iter()
        .map(|s| (s.rel_path, s))
        .collect();
    let notice_map: BTreeMap<&str, &NoticeSpec> =
        policy.notices.iter().map(|n| (n.rel_path, n)).collect();
    let fw_slot_prefix = format!("{RUNTIME_BUNDLE_NAME}/Contents/Frameworks/{FRAMEWORK_NAME}/");
    let web_plist_rel = format!("{RUNTIME_BUNDLE_NAME}/Contents/Info.plist");
    let code_resources_rel = format!("{fw_slot_prefix}_CodeSignature/CodeResources");
    let fw_info_plist_rel = format!("{fw_slot_prefix}Resources/Info.plist");

    let mut total_entries = 0usize;
    let mut total_bytes = 0u64;

    walk_slot_dir(
        slot_dir,
        slot_dir,
        &mut |rel_path, full_path, meta, is_dir| {
            total_entries += 1;
            // Allow manifest.json + Conn Web.bundle wrapper directories beyond ZIP entry cap.
            if total_entries > policy.bounds.max_entries + 16 {
                return Err(WebError::Integrity(
                    "official CEF cache slot exceeds entry count cap".into(),
                ));
            }
            let _ = validate_archive_rel_path(rel_path)?;
            let lower = rel_path.to_ascii_lowercase();
            if !seen_lower.insert(lower) {
                return Err(WebError::Integrity(format!(
                    "case-colliding entry in official CEF cache: {rel_path:?}"
                )));
            }

            if rel_path == MANIFEST_FILE_NAME {
                if is_dir {
                    return Err(WebError::Integrity(
                        "manifest.json must be a regular file".into(),
                    ));
                }
                return Ok(());
            }

            // Enforce strict top-level containment: ONLY `Conn Web.bundle` and `notices`.
            let top = rel_path.split('/').next().unwrap_or("");
            if top != RUNTIME_BUNDLE_NAME && top != NOTICES_DIR_NAME {
                return Err(WebError::Integrity(format!(
                    "unexpected top-level entry in official CEF cache: {rel_path:?}"
                )));
            }

            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::MetadataExt as _;
                if !is_dir && meta.nlink() != 1 {
                    return Err(WebError::Integrity(format!(
                        "hardlinked file not permitted in official CEF cache: {rel_path:?}"
                    )));
                }
                validate_unix_mode(rel_path, meta.mode(), is_dir)? & 0o777
            };
            #[cfg(not(unix))]
            let mode = if is_dir { 0o755 } else { 0o644 };

            if is_dir {
                if let Some(fw_rel) = rel_path.strip_prefix(&fw_slot_prefix) {
                    if fw_rel != "_CodeSignature"
                        && fw_rel.split('/').any(|s| s == "_CodeSignature")
                    {
                        return Err(WebError::Integrity(format!(
                            "unexpected _CodeSignature directory in framework: {fw_rel:?}"
                        )));
                    }
                    for seg in fw_rel.split('/') {
                        let seg_low = seg.to_ascii_lowercase();
                        if DISALLOWED_NESTED_BUNDLE_SUFFIXES
                            .iter()
                            .any(|suf| seg_low.ends_with(suf))
                        {
                            return Err(WebError::Integrity(format!(
                                "disallowed nested bundle inside CEF framework: {fw_rel:?}"
                            )));
                        }
                    }
                } else {
                    let allowed_wrapper_dir = matches!(
                        rel_path,
                        "Conn Web.bundle"
                            | "Conn Web.bundle/Contents"
                            | "Conn Web.bundle/Contents/Frameworks"
                            | "Conn Web.bundle/Contents/Frameworks/Chromium Embedded Framework.framework"
                            | "notices"
                    );
                    if !allowed_wrapper_dir {
                        return Err(WebError::Integrity(format!(
                            "unexpected directory in official CEF cache: {rel_path:?}"
                        )));
                    }
                }
                return Ok(());
            }

            let file_len = meta.len();
            total_bytes = total_bytes.saturating_add(file_len);
            if total_bytes > policy.bounds.max_extracted_bytes {
                return Err(WebError::Integrity(
                    "official CEF cache exceeds extracted size cap".into(),
                ));
            }

            if rel_path == web_plist_rel {
                if (mode & 0o111) != 0 {
                    return Err(WebError::Integrity(
                        "Conn Web.bundle Info.plist must not be executable".into(),
                    ));
                }
            } else if let Some(notice_spec) = notice_map.get(rel_path).copied() {
                if (mode & 0o111) != 0 {
                    return Err(WebError::Integrity(format!(
                        "redistribution notice {rel_path} must not be executable"
                    )));
                }
                let mut f = File::open(full_path)?;
                let mut prefix = [0u8; 8];
                let n = f.read(&mut prefix)?;
                if is_macho_header(&prefix[..n]) {
                    return Err(WebError::Integrity(format!(
                        "redistribution notice {rel_path} has Mach-O header"
                    )));
                }
                f.seek(SeekFrom::Start(0))?;
                let (actual_len, actual_sha) = hash_file_sha256(&mut f)?;
                if actual_len != notice_spec.expected_bytes
                    || actual_sha != notice_spec.expected_sha256
                {
                    return Err(WebError::Integrity(format!(
                        "redistribution notice {rel_path} failed integrity check"
                    )));
                }
            } else if let Some(fw_rel) = rel_path.strip_prefix(&fw_slot_prefix) {
                if fw_rel == "_CodeSignature/CodeResources" {
                    if (mode & 0o111) != 0 || file_len == 0 {
                        return Err(WebError::Integrity(
                            "framework _CodeSignature/CodeResources is invalid".into(),
                        ));
                    }
                } else if fw_rel.split('/').any(|s| s == "_CodeSignature") {
                    return Err(WebError::Integrity(format!(
                        "unexpected _CodeSignature file in framework: {fw_rel:?}"
                    )));
                } else if native_map.contains_key(fw_rel) {
                    if mode != 0o755 {
                        return Err(WebError::Integrity(format!(
                            "framework native binary {fw_rel} has mode 0o{mode:o}, expected 0o755"
                        )));
                    }
                    validate_signed_arm64_dylib_file(full_path)?;
                    seen_natives.insert(fw_rel.to_owned());
                } else {
                    if (mode & 0o111) != 0 {
                        return Err(WebError::Integrity(format!(
                            "non-native framework file {fw_rel} has execute bit 0o{mode:o}"
                        )));
                    }
                    let low = fw_rel.to_ascii_lowercase();
                    if low.ends_with(".dylib") || low.ends_with(".so") {
                        return Err(WebError::Integrity(format!(
                            "unauthorized shared library in CEF framework: {fw_rel:?}"
                        )));
                    }
                    let mut f = File::open(full_path)?;
                    let mut prefix = [0u8; 8];
                    let n = f.read(&mut prefix)?;
                    if is_macho_header(&prefix[..n]) {
                        return Err(WebError::Integrity(format!(
                            "unauthorized Mach-O binary in CEF framework: {fw_rel:?}"
                        )));
                    }
                }
            } else {
                return Err(WebError::Integrity(format!(
                    "unexpected file in official CEF cache: {rel_path:?}"
                )));
            }

            seen_files.insert(rel_path.to_owned(), (file_len, mode));
            Ok(())
        },
    )?;

    // Exact native binary inventory: all 4 pinned binaries, none missing.
    for spec in FRAMEWORK_NATIVE_SPECS {
        if !seen_natives.contains(spec.rel_path) {
            return Err(WebError::Integrity(format!(
                "CEF framework missing required native binary: {}",
                spec.rel_path
            )));
        }
    }
    if seen_natives.len() != FRAMEWORK_NATIVE_SPECS.len() {
        return Err(WebError::Integrity(
            "CEF framework native binary count mismatch".into(),
        ));
    }

    // Required framework resources and CodeResources.
    if !seen_files.contains_key(&code_resources_rel) {
        return Err(WebError::Integrity(
            "signed CEF framework missing _CodeSignature/CodeResources".into(),
        ));
    }
    for req_res in REQUIRED_FRAMEWORK_RESOURCES {
        let key = format!("{fw_slot_prefix}{req_res}");
        if !seen_files.contains_key(&key) {
            return Err(WebError::Integrity(format!(
                "CEF framework missing required resource: {req_res}"
            )));
        }
    }

    // Verify all 3 pinned notices were present.
    for notice in policy.notices {
        if !seen_files.contains_key(notice.rel_path) {
            return Err(WebError::Integrity(format!(
                "official CEF cache missing redistribution notice: {}",
                notice.rel_path
            )));
        }
    }

    // Verify framework Resources/Info.plist matches exact pinned version & identifier.
    verify_framework_info_plist(&slot_dir.join(&fw_info_plist_rel))?;

    // Verify `Conn Web.bundle/Contents/Info.plist` matches exact expected content.
    let actual_web_plist = fs::read_to_string(slot_dir.join(&web_plist_rel))?;
    if actual_web_plist != official_runtime_bundle_plist() {
        return Err(WebError::Integrity(
            "Conn Web.bundle/Contents/Info.plist was modified".into(),
        ));
    }

    // Reconcile against manifest.json on reuse.
    if let Some(manifest) = expected_manifest {
        if manifest.files.len() != seen_files.len() {
            return Err(WebError::Integrity(format!(
                "official CEF cache file count mismatch (on disk {}, manifest {})",
                seen_files.len(),
                manifest.files.len()
            )));
        }
        for (rel, (disk_bytes, disk_mode)) in &seen_files {
            let Some(expected) = manifest.files.get(rel) else {
                return Err(WebError::Integrity(format!(
                    "unexpected file not recorded in manifest: {rel:?}"
                )));
            };
            if expected.bytes != *disk_bytes || expected.mode != *disk_mode {
                return Err(WebError::Integrity(format!(
                    "file metadata mismatch for {rel:?} (bytes/mode tampered)"
                )));
            }
            let must_hash_file = match hash_mode {
                #[cfg(test)]
                ReuseHashMode::FullTree => true,
                ReuseHashMode::SignatureBound => {
                    rel == &web_plist_rel
                        || rel == &code_resources_rel
                        || rel == &fw_info_plist_rel
                        || notice_map.contains_key(rel.as_str())
                }
            };
            if must_hash_file {
                let mut f = File::open(slot_dir.join(rel))?;
                let (actual_len, actual_sha) = hash_file_sha256(&mut f)?;
                if actual_len != expected.bytes || actual_sha != expected.sha256 {
                    return Err(WebError::Integrity(format!(
                        "file digest mismatch for {rel:?} (cache integrity failed)"
                    )));
                }
            }
        }
    }

    // Verify nested Developer ID signatures on all 3 Libraries/*.dylib and the framework bundle.
    let fw_dir = slot_dir
        .join(RUNTIME_BUNDLE_NAME)
        .join("Contents")
        .join("Frameworks")
        .join(FRAMEWORK_NAME);
    let mut cdhashes = BTreeMap::new();
    let is_fresh_install = expected_manifest.is_none();
    for spec in FRAMEWORK_NATIVE_SPECS {
        let target_path = if spec.is_framework_main {
            fw_dir.clone()
        } else {
            fw_dir.join(spec.rel_path)
        };
        // On fresh install, run `--deep` on the framework bundle and `-d -r-` on all 4 targets.
        // On reuse, all 3 nested dylibs are verified explicitly right before the framework, so
        // omitting `--deep` avoids double-verifying them while `--verify --strict` still checks
        // `_CodeSignature/CodeResources` and `--test-requirement` still enforces the exact policy.
        let verified = verifier.verify_target(
            &target_path,
            &SignedTargetSpec {
                identifier: spec.signing_identifier,
                entitlements: EntitlementPolicy::None,
                deep: is_fresh_install && spec.is_framework_main,
                check_embedded_requirement: is_fresh_install,
            },
        )?;
        if let Some(manifest) = expected_manifest {
            let expected_cdhash = manifest.target_cdhashes.get(spec.rel_path).ok_or_else(|| {
                WebError::Integrity(format!("manifest missing CDHash for {}", spec.rel_path))
            })?;
            if expected_cdhash != &verified.cdhash {
                return Err(WebError::Integrity(format!(
                    "signed CDHash mismatch for {} (cache substitution detected)",
                    spec.rel_path
                )));
            }
        }
        cdhashes.insert(spec.rel_path.to_owned(), verified.cdhash);
    }

    Ok(cdhashes)
}

fn verify_framework_info_plist(path: &Path) -> Result<(), WebError> {
    let val = plist::Value::from_file(path).map_err(|err| {
        WebError::Integrity(format!("invalid CEF framework Resources/Info.plist: {err}"))
    })?;
    let dict = val.as_dictionary().ok_or_else(|| {
        WebError::Integrity("CEF framework Resources/Info.plist root must be a dictionary".into())
    })?;
    for (key, expected) in FRAMEWORK_INFO_PLIST_EXPECTED {
        let actual = dict.get(key).and_then(plist::Value::as_string);
        if actual != Some(*expected) {
            return Err(WebError::Integrity(format!(
                "CEF framework Info.plist {key}={actual:?}, expected {expected:?}"
            )));
        }
    }
    Ok(())
}

fn walk_slot_dir(
    root: &Path,
    dir: &Path,
    visit: &mut dyn FnMut(&str, &Path, &fs::Metadata, bool) -> Result<(), WebError>,
) -> Result<(), WebError> {
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| WebError::Integrity("non-UTF-8 filename in official CEF cache".into()))?;
        entries.push((name, entry.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (_name, path) in entries {
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(WebError::Integrity(format!(
                "symlink forbidden in official CEF cache: {}",
                path.display()
            )));
        }
        let rel = path
            .strip_prefix(root)
            .map_err(|_| WebError::Integrity("path escaped official CEF cache root".into()))?;
        let rel_str = rel
            .to_str()
            .ok_or_else(|| WebError::Integrity("non-UTF-8 relative path in CEF cache".into()))?
            .replace('\\', "/");
        if meta.file_type().is_dir() {
            visit(&rel_str, &path, &meta, true)?;
            walk_slot_dir(root, &path, visit)?;
        } else if meta.file_type().is_file() {
            visit(&rel_str, &path, &meta, false)?;
        } else {
            return Err(WebError::Integrity(format!(
                "special non-regular file forbidden in official CEF cache: {rel_str:?}"
            )));
        }
    }
    Ok(())
}

fn hash_file_sha256(file: &mut File) -> io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    Ok((total, hex(&hasher.finalize())))
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn read_u16_le(data: &[u8], offset: usize) -> Option<u16> {
    let slice: [u8; 2] = data.get(offset..offset + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(slice))
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let slice: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

fn read_u32_be(data: &[u8], offset: usize) -> Option<u32> {
    let slice: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(slice))
}

fn read_u64_le(data: &[u8], offset: usize) -> Option<u64> {
    let slice: [u8; 8] = data.get(offset..offset + 8)?.try_into().ok()?;
    Some(u64::from_le_bytes(slice))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use std::cell::RefCell;

    const TEST_NOTICE_LICENSE: &[u8] = b"CEF BSD License Notice\n";
    const TEST_NOTICE_CREDITS: &[u8] = b"<html><body>Chromium Credits</body></html>\n";
    const TEST_NOTICE_README: &[u8] = b"Chromium Embedded Framework README\n";

    fn test_notice_specs() -> Vec<NoticeSpec> {
        // Use leaked static strings only inside tests via helper or fixed test hashes.
        // We compute exact compile-time/fixture hashes dynamically in the helper below.
        let lic = Box::leak(hex(&Sha256::digest(TEST_NOTICE_LICENSE)).into_boxed_str());
        let cred = Box::leak(hex(&Sha256::digest(TEST_NOTICE_CREDITS)).into_boxed_str());
        let readme = Box::leak(hex(&Sha256::digest(TEST_NOTICE_README)).into_boxed_str());
        vec![
            NoticeSpec {
                rel_path: "notices/LICENSE.txt",
                expected_bytes: TEST_NOTICE_LICENSE.len() as u64,
                expected_sha256: lic,
            },
            NoticeSpec {
                rel_path: "notices/CREDITS.html",
                expected_bytes: TEST_NOTICE_CREDITS.len() as u64,
                expected_sha256: cred,
            },
            NoticeSpec {
                rel_path: "notices/README.txt",
                expected_bytes: TEST_NOTICE_README.len() as u64,
                expected_sha256: readme,
            },
        ]
    }

    const TEST_BOUNDS: ZipBounds = ZipBounds {
        min_zip_bytes: 22,
        max_zip_bytes: 16 * 1024 * 1024,
        max_extracted_bytes: 32 * 1024 * 1024,
        max_entries: 256,
        max_central_dir_bytes: 1024 * 1024,
    };

    fn make_thin_arm64_macho(seed: &[u8], with_signature: bool) -> Vec<u8> {
        let page = ARM64_PAGE_SIZE as usize;
        let mut text_seg = vec![0u8; page];
        text_seg[512..512 + seed.len()].copy_from_slice(seed);

        let mut linkedit = Vec::new();
        linkedit.extend_from_slice(b"SYM");
        linkedit.extend_from_slice(seed);
        linkedit.extend_from_slice(&[0u8; 32]);

        let (ncmds, sizeofcmds, lc_sig) = if with_signature {
            let payload = b"FAKE_SIGNED_SUPERBLOB";
            let sb_len = (12 + 8 + payload.len()) as u32;
            let mut sb = Vec::new();
            sb.extend_from_slice(&CSMAGIC_EMBEDDED_SIGNATURE.to_be_bytes());
            sb.extend_from_slice(&sb_len.to_be_bytes());
            sb.extend_from_slice(&1u32.to_be_bytes());
            sb.extend_from_slice(&0u32.to_be_bytes());
            sb.extend_from_slice(&20u32.to_be_bytes());
            sb.extend_from_slice(payload);
            while !linkedit.len().is_multiple_of(16) {
                linkedit.push(0);
            }
            let sig_off = (page + linkedit.len()) as u32;
            let sig_size = sb.len() as u32;
            linkedit.extend_from_slice(&sb);
            let mut cmd = Vec::new();
            cmd.extend_from_slice(&LC_CODE_SIGNATURE.to_le_bytes());
            cmd.extend_from_slice(&16u32.to_le_bytes());
            cmd.extend_from_slice(&sig_off.to_le_bytes());
            cmd.extend_from_slice(&sig_size.to_le_bytes());
            (3u32, (72 + 72 + 16) as u32, cmd)
        } else {
            (2u32, (72 + 72) as u32, Vec::new())
        };

        let le_filesize = linkedit.len() as u64;
        let le_vmsize = le_filesize.div_ceil(ARM64_PAGE_SIZE) * ARM64_PAGE_SIZE;

        let mut hdr = Vec::new();
        hdr.extend_from_slice(&MH_MAGIC_64_LE.to_le_bytes());
        hdr.extend_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
        hdr.extend_from_slice(&CPU_SUBTYPE_ARM64_ALL.to_le_bytes());
        hdr.extend_from_slice(&MH_DYLIB.to_le_bytes());
        hdr.extend_from_slice(&ncmds.to_le_bytes());
        hdr.extend_from_slice(&sizeofcmds.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());

        // __TEXT
        hdr.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        hdr.extend_from_slice(&72u32.to_le_bytes());
        hdr.extend_from_slice(b"__TEXT\0\0\0\0\0\0\0\0\0\0");
        hdr.extend_from_slice(&0x1_0000_0000u64.to_le_bytes());
        hdr.extend_from_slice(&ARM64_PAGE_SIZE.to_le_bytes());
        hdr.extend_from_slice(&0u64.to_le_bytes());
        hdr.extend_from_slice(&ARM64_PAGE_SIZE.to_le_bytes());
        hdr.extend_from_slice(&5u32.to_le_bytes());
        hdr.extend_from_slice(&5u32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());

        // __LINKEDIT
        hdr.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        hdr.extend_from_slice(&72u32.to_le_bytes());
        hdr.extend_from_slice(b"__LINKEDIT\0\0\0\0\0\0");
        hdr.extend_from_slice(&(0x1_0000_0000u64 + ARM64_PAGE_SIZE).to_le_bytes());
        hdr.extend_from_slice(&le_vmsize.to_le_bytes());
        hdr.extend_from_slice(&ARM64_PAGE_SIZE.to_le_bytes());
        hdr.extend_from_slice(&le_filesize.to_le_bytes());
        hdr.extend_from_slice(&1u32.to_le_bytes());
        hdr.extend_from_slice(&1u32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());

        hdr.extend_from_slice(&lc_sig);
        text_seg[..hdr.len()].copy_from_slice(&hdr);

        let mut full = text_seg;
        full.extend_from_slice(&linkedit);
        full
    }

    struct ZipBuilderEntry {
        name: String,
        unix_mode: u32,
        method: u16,
        flags: u16,
        create_system: u8,
        data: Vec<u8>,
    }

    fn build_zip(entries: &[ZipBuilderEntry]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();

        for entry in entries {
            let local_offset = out.len() as u32;
            let mut crc = Crc32Hasher::new();
            crc.update(&entry.data);
            let crc32 = crc.finalize();

            let compressed = if entry.method == ZIP_METHOD_DEFLATED {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
                enc.write_all(&entry.data).expect("deflate write");
                enc.finish().expect("deflate finish")
            } else {
                entry.data.clone()
            };

            let name_bytes = entry.name.as_bytes();
            let (l_crc, l_comp, l_uncomp) = if (entry.flags & ZIP_FLAG_DATA_DESCRIPTOR) != 0 {
                (0u32, 0u32, 0u32)
            } else {
                (crc32, compressed.len() as u32, entry.data.len() as u32)
            };

            // Local file header
            out.extend_from_slice(&ZIP_LOCAL_HEADER_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&entry.flags.to_le_bytes());
            out.extend_from_slice(&entry.method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&l_crc.to_le_bytes());
            out.extend_from_slice(&l_comp.to_le_bytes());
            out.extend_from_slice(&l_uncomp.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&compressed);
            if (entry.flags & ZIP_FLAG_DATA_DESCRIPTOR) != 0 {
                out.extend_from_slice(&crc32.to_le_bytes());
                out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
                out.extend_from_slice(&(entry.data.len() as u32).to_le_bytes());
            }

            // Central directory header
            let version_made_by = (u16::from(entry.create_system) << 8) | 20;
            central.extend_from_slice(&ZIP_CENTRAL_HEADER_SIG.to_le_bytes());
            central.extend_from_slice(&version_made_by.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&entry.flags.to_le_bytes());
            central.extend_from_slice(&entry.method.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc32.to_le_bytes());
            central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            central.extend_from_slice(&(entry.data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&(entry.unix_mode << 16).to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);

        // EOCD
        out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn framework_info_plist_xml() -> Vec<u8> {
        br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>org.cef.framework</string>
  <key>CFBundleExecutable</key><string>Chromium Embedded Framework</string>
  <key>CFBundlePackageType</key><string>FMWK</string>
  <key>CFBundleShortVersionString</key><string>156.0.26.0</string>
  <key>CFBundleVersion</key><string>26.0</string>
</dict>
</plist>
"#
        .to_vec()
    }

    fn synthetic_valid_signed_zip_entries(
        pkg_root: &str,
        use_data_descriptor: bool,
    ) -> Vec<ZipBuilderEntry> {
        let flags = if use_data_descriptor {
            ZIP_FLAG_DATA_DESCRIPTOR
        } else {
            0
        };
        let dir = |name: String| ZipBuilderEntry {
            name,
            unix_mode: UNIX_S_IFDIR | 0o755,
            method: ZIP_METHOD_STORED,
            flags: 0,
            create_system: ZIP_CREATE_SYSTEM_UNIX,
            data: Vec::new(),
        };
        let file = |name: String, mode: u32, data: Vec<u8>| ZipBuilderEntry {
            name,
            unix_mode: UNIX_S_IFREG | mode,
            method: ZIP_METHOD_DEFLATED,
            flags,
            create_system: ZIP_CREATE_SYSTEM_UNIX,
            data,
        };

        let mut entries = vec![
            dir(format!("{pkg_root}/")),
            dir(format!("{pkg_root}/{FRAMEWORK_NAME}/")),
            dir(format!("{pkg_root}/{FRAMEWORK_NAME}/Libraries/")),
            dir(format!("{pkg_root}/{FRAMEWORK_NAME}/Resources/")),
            dir(format!("{pkg_root}/{FRAMEWORK_NAME}/_CodeSignature/")),
            dir(format!("{pkg_root}/notices/")),
        ];

        for spec in FRAMEWORK_NATIVE_SPECS {
            entries.push(file(
                format!("{pkg_root}/{FRAMEWORK_NAME}/{}", spec.rel_path),
                0o755,
                make_thin_arm64_macho(spec.signing_identifier.as_bytes(), true),
            ));
        }

        entries.push(file(
            format!("{pkg_root}/{FRAMEWORK_NAME}/_CodeSignature/CodeResources"),
            0o644,
            b"<plist><dict/></plist>".to_vec(),
        ));
        for res in REQUIRED_FRAMEWORK_RESOURCES {
            let body = if *res == "Resources/Info.plist" {
                framework_info_plist_xml()
            } else {
                format!("resource:{res}").into_bytes()
            };
            entries.push(file(
                format!("{pkg_root}/{FRAMEWORK_NAME}/{res}"),
                0o644,
                body,
            ));
        }

        entries.push(file(
            format!("{pkg_root}/notices/LICENSE.txt"),
            0o644,
            TEST_NOTICE_LICENSE.to_vec(),
        ));
        entries.push(file(
            format!("{pkg_root}/notices/CREDITS.html"),
            0o644,
            TEST_NOTICE_CREDITS.to_vec(),
        ));
        entries.push(file(
            format!("{pkg_root}/notices/README.txt"),
            0o644,
            TEST_NOTICE_README.to_vec(),
        ));
        entries
    }

    struct MockVerifier {
        calls: RefCell<Vec<(String, EntitlementPolicy, bool, bool)>>,
        fail_identifier: Option<String>,
        override_cdhash: Option<String>,
    }

    impl MockVerifier {
        fn accepting() -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                fail_identifier: None,
                override_cdhash: None,
            }
        }
    }

    impl SignatureVerifier for MockVerifier {
        fn verify_target(
            &self,
            target: &Path,
            spec: &SignedTargetSpec<'_>,
        ) -> Result<VerifiedSignature, WebError> {
            self.calls.borrow_mut().push((
                spec.identifier.to_owned(),
                spec.entitlements,
                spec.deep,
                spec.check_embedded_requirement,
            ));
            if self.fail_identifier.as_deref() == Some(spec.identifier) {
                return Err(WebError::Integrity(format!(
                    "mock signature failure for {}",
                    spec.identifier
                )));
            }
            let cdhash = if let Some(h) = &self.override_cdhash {
                h.clone()
            } else {
                let target_bytes = if target.is_dir() {
                    fs::read(target.join("Chromium Embedded Framework"))?
                } else {
                    fs::read(target)?
                };
                hex(&Sha256::digest(&target_bytes))[..40].to_owned()
            };
            Ok(VerifiedSignature { cdhash })
        }
    }

    fn write_app_bundle(
        root: &Path,
        app_name: &str,
        exe_name: &str,
        info_plist: Option<&str>,
        stage_helpers: bool,
    ) -> PathBuf {
        let macos = root.join(app_name).join("Contents").join("MacOS");
        fs::create_dir_all(&macos).expect("create MacOS dir");
        let exe = macos.join(exe_name);
        fs::write(&exe, b"exe").expect("write exe");
        set_unix_mode(&exe, 0o755).expect("chmod exe");
        if stage_helpers {
            for helper in [OFFICIAL_HELPER_BIN_NAME, OFFICIAL_RENDERER_BIN_NAME] {
                let hp = macos.join(helper);
                fs::write(&hp, b"helper").expect("write helper");
                set_unix_mode(&hp, 0o755).expect("chmod helper");
            }
        }
        if let Some(plist) = info_plist {
            fs::write(
                root.join(app_name).join("Contents").join("Info.plist"),
                plist,
            )
            .expect("write Info.plist");
        }
        exe
    }

    fn official_info_plist(bundle_id: &str, cef_ver: &str, sha256: &str, bytes: u64) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>{bundle_id}</string>
  <key>OrbitSourceCommit</key><string>0123456789abcdef0123456789abcdef01234567</string>
  <key>OrbitCefVersion</key><string>{cef_ver}</string>
  <key>OrbitCefArchiveSha256</key><string>{sha256}</string>
  <key>OrbitCefArchiveBytes</key><integer>{bytes}</integer>
</dict>
</plist>
"#
        )
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn release_url_matches_exact_pinned_github_asset() -> Result<(), WebError> {
        let url = official_release_url(CEF_VERSION, CEF_PLATFORM_ARM64)?;
        assert_eq!(
            url,
            "https://github.com/hardimpactdev/orbit/releases/download/cef-156.0.26-g8ea0c73/conn-cef-macos-arm64.zip",
            "derived release URL must match exact GitHub release tag and asset name"
        );
        assert!(
            official_release_url(CEF_VERSION, "macosx64").is_err(),
            "non-arm64 platform must fail closed in official mode"
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn dev_vs_official_mode_detection_has_no_bypass() -> Result<(), WebError> {
        let tmp = tempfile::tempdir()?;
        let valid_sha = "a".repeat(64);

        // 1. Unbundled dev binary -> Dev mode.
        let unbundled = tmp.path().join("conn-app");
        fs::write(&unbundled, b"bin")?;
        assert_eq!(
            resolve_runtime_mode_for_exe(&unbundled, false, ZipBounds::PRODUCTION)?,
            RuntimeMode::Dev,
            "unbundled dev binary should use dev mode"
        );
        // Same binary compiled with CONN_WEB_OFFICIAL_RELEASE=1 -> fails closed!
        assert!(
            resolve_runtime_mode_for_exe(&unbundled, true, ZipBounds::PRODUCTION).is_err(),
            "compiled official binary outside .app must fail closed without dev fallback"
        );

        // 2. Dev .app bundle (com.nckrtl.conn.dev, no OrbitSourceCommit/OrbitCef*) -> Dev mode.
        let dev_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.conn.dev</string>
</dict></plist>"#;
        let dev_exe = write_app_bundle(
            tmp.path(),
            "ConnDev.app",
            "conn-app",
            Some(dev_plist),
            false,
        );
        assert_eq!(
            resolve_runtime_mode_for_exe(&dev_exe, false, ZipBounds::PRODUCTION)?,
            RuntimeMode::Dev,
            "dev bundle com.nckrtl.conn.dev must stay isolated in dev mode"
        );
        // Same dev bundle if binary was compiled with CONN_WEB_OFFICIAL_RELEASE=1 -> fails closed!
        assert!(
            resolve_runtime_mode_for_exe(&dev_exe, true, ZipBounds::PRODUCTION).is_err(),
            "compiled official release binary must refuse dev Info.plist with no bypass"
        );

        // 3. Official bundle with valid metadata -> Official mode.
        let prod_plist =
            official_info_plist(OFFICIAL_BUNDLE_ID, CEF_VERSION, &valid_sha, 150_000_000);
        let prod_exe = write_app_bundle(
            tmp.path(),
            "Commander.app",
            "conn-app",
            Some(&prod_plist),
            true,
        );
        let mode = resolve_runtime_mode_for_exe(&prod_exe, false, ZipBounds::PRODUCTION)?;
        assert!(
            matches!(mode, RuntimeMode::Official(_)),
            "official bundle must enter Official mode"
        );

        // 4. Local `scripts/bundle-app.sh release [--install]` shape: uses `com.nckrtl.conn`
        //    WITHOUT `OrbitSourceCommit`, `OrbitCef*` pins, staged CEF helpers, or
        //    `CONN_WEB_OFFICIAL_RELEASE=1` -> must stay functional in Dev mode!
        let local_release_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.conn</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
</dict></plist>"#;
        let local_release_exe = write_app_bundle(
            tmp.path(),
            "LocalRelease.app",
            "conn-app",
            Some(local_release_plist),
            false,
        );
        assert_eq!(
            resolve_runtime_mode_for_exe(&local_release_exe, false, ZipBounds::PRODUCTION)?,
            RuntimeMode::Dev,
            "local bundle-app.sh release [--install] without official markers must stay in Dev mode"
        );
        // Same plist on a binary compiled with CONN_WEB_OFFICIAL_RELEASE=1 -> MUST FAIL CLOSED!
        assert!(
            resolve_runtime_mode_for_exe(&local_release_exe, true, ZipBounds::PRODUCTION).is_err(),
            "official compiled binary must fail closed when OrbitCef* metadata is absent (no fallback)"
        );

        // 4b. Unsigned-release / official bundle with OrbitSourceCommit but missing OrbitCef*
        //     must fail closed even without compiled_official.
        let commit_only_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.conn</string>
  <key>OrbitSourceCommit</key><string>0123456789abcdef0123456789abcdef01234567</string>
</dict></plist>"#;
        let commit_only_exe = write_app_bundle(
            tmp.path(),
            "CommitOnly.app",
            "conn-app",
            Some(commit_only_plist),
            false,
        );
        assert!(
            resolve_runtime_mode_for_exe(&commit_only_exe, false, ZipBounds::PRODUCTION).is_err(),
            "bundle with OrbitSourceCommit missing OrbitCef* metadata must fail closed without dev fallback"
        );

        // 4c. Bundle with staged conn-cef-helper / conn-cef-renderer but missing OrbitCef*
        //     must fail closed even without compiled_official.
        let staged_helpers_no_pins_exe = write_app_bundle(
            tmp.path(),
            "StagedHelpersNoPins.app",
            "conn-app",
            Some(local_release_plist),
            true,
        );
        assert!(
            resolve_runtime_mode_for_exe(&staged_helpers_no_pins_exe, false, ZipBounds::PRODUCTION)
                .is_err(),
            "bundle staging conn-cef-helper/renderer without OrbitCef* pins must fail closed"
        );

        // 5. Wrong type for OrbitCefArchiveBytes (string instead of integer) -> fails closed.
        let bad_type_plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.conn</string>
  <key>OrbitCefVersion</key><string>{CEF_VERSION}</string>
  <key>OrbitCefArchiveSha256</key><string>{valid_sha}</string>
  <key>OrbitCefArchiveBytes</key><string>150000000</string>
</dict></plist>"#
        );
        let bad_type_exe = write_app_bundle(
            tmp.path(),
            "BadType.app",
            "conn-app",
            Some(&bad_type_plist),
            false,
        );
        assert!(
            resolve_runtime_mode_for_exe(&bad_type_exe, false, ZipBounds::PRODUCTION).is_err(),
            "string OrbitCefArchiveBytes must be rejected"
        );

        // 6. Malformed/corrupt Info.plist in any .app bundle -> fails closed.
        let corrupt_exe = write_app_bundle(
            tmp.path(),
            "Corrupt.app",
            "conn-app",
            Some("not valid xml"),
            false,
        );
        assert!(
            resolve_runtime_mode_for_exe(&corrupt_exe, false, ZipBounds::PRODUCTION).is_err(),
            "corrupt Info.plist in .app bundle must fail closed"
        );

        // 7. Standalone helper binary always requires official metadata.
        let helper_exe = tmp
            .path()
            .join("Commander.app")
            .join("Contents")
            .join("MacOS")
            .join(OFFICIAL_HELPER_BIN_NAME);
        assert!(
            matches!(
                resolve_runtime_mode_for_exe(&helper_exe, false, ZipBounds::PRODUCTION)?,
                RuntimeMode::Official(_)
            ),
            "conn-cef-helper inside official bundle must resolve Official mode"
        );
        Ok(())
    }

    #[test]
    fn helper_role_and_type_enforcement() {
        assert_eq!(
            HelperBinaryRole::from_exe_path(Path::new("/a/Contents/MacOS/conn-cef-helper")).ok(),
            Some(HelperBinaryRole::Helper),
            "conn-cef-helper maps to Helper role"
        );
        assert_eq!(
            HelperBinaryRole::from_exe_path(Path::new("/a/Contents/MacOS/conn-cef-renderer")).ok(),
            Some(HelperBinaryRole::Renderer),
            "conn-cef-renderer maps to Renderer role"
        );
        assert!(
            HelperBinaryRole::from_exe_path(Path::new("/a/Contents/MacOS/conn-app")).is_err(),
            "unexpected executable name must be rejected"
        );

        // Renderer accepts ONLY --type=renderer
        assert_eq!(
            validate_helper_process_args(
                HelperBinaryRole::Renderer,
                vec![
                    "ignored".into(),
                    "--type=renderer".into(),
                    "--no-sandbox".into()
                ],
            )
            .ok(),
            Some("renderer".to_owned()),
            "renderer binary accepts --type=renderer"
        );
        assert!(
            validate_helper_process_args(
                HelperBinaryRole::Renderer,
                vec!["ignored".into(), "--type=gpu-process".into()],
            )
            .is_err(),
            "renderer binary must refuse non-renderer --type"
        );

        // Base helper accepts gpu-process/utility/etc., refuses renderer
        assert_eq!(
            validate_helper_process_args(
                HelperBinaryRole::Helper,
                vec!["ignored".into(), "--type=gpu-process".into()],
            )
            .ok(),
            Some("gpu-process".to_owned()),
            "base helper accepts --type=gpu-process"
        );
        assert!(
            validate_helper_process_args(
                HelperBinaryRole::Helper,
                vec!["ignored".into(), "--type=renderer".into()],
            )
            .is_err(),
            "base helper must refuse --type=renderer"
        );

        // Missing, empty, bare, or duplicate --type must all fail closed
        for bad in [
            vec!["bin".into()],
            vec!["bin".into(), "--type=".into()],
            vec!["bin".into(), "--type".into(), "utility".into()],
            vec![
                "bin".into(),
                "--type=gpu-process".into(),
                "--type=utility".into(),
            ],
        ] {
            assert!(
                validate_helper_process_args(HelperBinaryRole::Helper, bad).is_err(),
                "malformed --type args must be refused"
            );
        }

        assert!(
            should_use_renderer_binary("renderer"),
            "renderer type routes to conn-cef-renderer"
        );
        assert!(
            !should_use_renderer_binary("gpu-process"),
            "gpu-process stays on base conn-cef-helper"
        );
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn signature_details_requirement_and_entitlement_parsers() -> Result<(), WebError> {
        // Real macOS `codesign -dvvv` stderr output including CandidateCDHash sha1/sha256,
        // CandidateCDHashFull sha256, and primary CDHash.
        let real_dvvv_details = "\
Executable=/Users/nick/Library/Application Support/conn-gpui/cef/official/slot/Conn Web.bundle/Contents/Frameworks/Chromium Embedded Framework.framework/Chromium Embedded Framework
Identifier=org.cef.framework
Format=bundle with Mach-O thin (arm64)
CodeDirectory v=20500 size=1892345 flags=0x10000(runtime) hashes=59125+5 location=embedded
Hash type=sha256 size=32
CandidateCDHash sha1=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
CandidateCDHash sha256=0123456789abcdef0123456789abcdef01234567
CandidateCDHashFull sha1=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
CandidateCDHashFull sha256=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
Hash choices=sha256
CMSDigest=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
CMSDigestType=2
CDHash=0123456789abcdef0123456789abcdef01234567
Signature size=9051
Authority=Developer ID Application: Hard Impact (9SVJ4SYB9B)
Authority=Developer ID Certification Authority
Authority=Apple Root CA
Timestamp=15 Dec 2026 at 12:00:00
Info.plist entries=24
TeamIdentifier=9SVJ4SYB9B
Runtime Version=15.0.0
Sealed Resources version=2 rules=13 files=228
Internal requirements count=1 size=180
";
        let cdhash = verify_signature_details(real_dvvv_details, "org.cef.framework")?;
        assert_eq!(
            cdhash, "0123456789abcdef0123456789abcdef01234567",
            "should extract SHA-256 CDHash from real codesign -dvvv output"
        );

        // Output with CandidateCDHash sha256 (and no standalone CDHash= line) is accepted.
        let candidate_only =
            real_dvvv_details.replace("CDHash=0123456789abcdef0123456789abcdef01234567\n", "");
        assert_eq!(
            verify_signature_details(&candidate_only, "org.cef.framework")?,
            "0123456789abcdef0123456789abcdef01234567",
            "should fall back to CandidateCDHash sha256 when CDHash= is absent"
        );

        // SHA-1-only CandidateCDHash (no CDHash=, no sha256) must be rejected.
        let sha1_only = candidate_only
            .replace(
                "CandidateCDHash sha256=0123456789abcdef0123456789abcdef01234567\n",
                "",
            )
            .replace(
                "CandidateCDHashFull sha256=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n",
                "",
            );
        assert!(
            verify_signature_details(&sha1_only, "org.cef.framework").is_err(),
            "SHA-1-only CandidateCDHash must be rejected"
        );

        // Conflicting CDHash= vs CandidateCDHash sha256= must be rejected.
        let conflicting_cdhash = real_dvvv_details.replace(
            "CDHash=0123456789abcdef0123456789abcdef01234567",
            "CDHash=ffffffffffffffffffffffffffffffffffffffff",
        );
        assert!(
            verify_signature_details(&conflicting_cdhash, "org.cef.framework").is_err(),
            "conflicting CDHash and CandidateCDHash sha256 must be rejected"
        );

        let valid_details = real_dvvv_details;

        // Reject wrong team, adhoc, missing runtime, missing timestamp
        assert!(
            verify_signature_details(
                &valid_details.replace("9SVJ4SYB9B", "WRONGTEAM1"),
                "org.cef.framework"
            )
            .is_err(),
            "wrong team must be rejected"
        );
        assert!(
            verify_signature_details(
                &valid_details.replace("flags=0x10000(runtime)", "flags=0x0(none)"),
                "org.cef.framework"
            )
            .is_err(),
            "missing hardened runtime must be rejected"
        );
        assert!(
            verify_signature_details(
                &valid_details.replace("Timestamp=15 Dec 2026 at 12:00:00", "Timestamp=none"),
                "org.cef.framework"
            )
            .is_err(),
            "missing timestamp must be rejected"
        );
        assert!(
            verify_signature_details(
                &format!("{valid_details}\nSignature=adhoc\n"),
                "org.cef.framework"
            )
            .is_err(),
            "ad-hoc signature must be rejected"
        );

        // Designated requirement canonicalization
        let req_expected = designated_requirement_for("com.nckrtl.conn.cef-renderer");
        let codesign_req_out = format!(
            "designated => anchor apple generic and identifier com.nckrtl.conn.cef-renderer and certificate 1[field.{DEVELOPER_ID_CA_OID}] /* exists */ and certificate leaf[field.{DEVELOPER_ID_APPLICATION_OID}] /* exists */ and certificate leaf[subject.OU] = \"{TRUSTED_TEAM_ID}\"\n"
        );
        verify_designated_requirement(&codesign_req_out, &req_expected)?;

        // Entitlements: None vs AllowJitOnly
        verify_entitlements("", EntitlementPolicy::None)?;
        verify_entitlements(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict/></plist>"#,
            EntitlementPolicy::None,
        )?;
        let allow_jit_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>com.apple.security.cs.allow-jit</key><true/>
</dict></plist>"#;
        assert!(
            verify_entitlements(allow_jit_xml, EntitlementPolicy::None).is_err(),
            "allow-jit must be rejected when zero entitlements are required"
        );
        verify_entitlements(allow_jit_xml, EntitlementPolicy::AllowJitOnly)?;

        let disable_lv_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>com.apple.security.cs.allow-jit</key><true/>
  <key>com.apple.security.cs.disable-library-validation</key><true/>
</dict></plist>"#;
        assert!(
            verify_entitlements(disable_lv_xml, EntitlementPolicy::AllowJitOnly).is_err(),
            "disable-library-validation must ALWAYS be rejected"
        );
        assert!(
            verify_entitlements("", EntitlementPolicy::AllowJitOnly).is_err(),
            "renderer missing allow-jit must be rejected"
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn install_reuse_tamper_and_upgrade_preservation_roundtrip() -> Result<(), WebError> {
        let tmp = tempfile::tempdir()?;
        let notices = test_notice_specs();
        let policy = OfficialPolicy {
            bounds: TEST_BOUNDS,
            notices: &notices,
        };
        let pkg_root = package_root_name(CEF_VERSION, CEF_PLATFORM_ARM64);
        // Exercise ditto-style data descriptors (bit 3) too!
        let zip_bytes = build_zip(&synthetic_valid_signed_zip_entries(&pkg_root, true));
        let zip_sha = hex(&Sha256::digest(&zip_bytes));
        let zip_path = tmp.path().join("conn-cef-macos-arm64.zip");
        fs::write(&zip_path, &zip_bytes)?;

        let plist = official_info_plist(
            OFFICIAL_BUNDLE_ID,
            CEF_VERSION,
            &zip_sha,
            zip_bytes.len() as u64,
        );
        // Rename transition: the cache populated by a legacy `Conn GPUI.app` install is reused
        // after Orbit upgrades it to `Commander.app` (same bundle ID and CEF pin).
        let exe = write_app_bundle(tmp.path(), "Conn GPUI.app", "conn-app", Some(&plist), true);
        let RuntimeMode::Official(config) = resolve_runtime_mode_for_exe(&exe, false, TEST_BOUNDS)?
        else {
            panic!("expected Official mode");
        };

        let layout = OfficialCacheLayout::new(tmp.path().join("cef-cache"));
        let verifier = MockVerifier::accepting();
        let lock = CrossProcessInstallLock::acquire(&layout, &config)?;
        install_official_from_zip_locked(&lock, &zip_path, &config, &layout, policy, &verifier)?;
        drop(lock);

        // Fresh install runs --deep on the framework bundle and -d -r- on all 4 targets.
        assert_eq!(
            *verifier.calls.borrow(),
            vec![
                (
                    "org.cef.framework.libcef_sandbox".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    true,
                ),
                (
                    "org.cef.framework.libvk_swiftshader".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    true,
                ),
                (
                    "org.cef.framework.libvulkan".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    true,
                ),
                (
                    "org.cef.framework".to_owned(),
                    EntitlementPolicy::None,
                    true,
                    true,
                ),
            ],
            "fresh install must verify all 4 targets with full requirement inspection and --deep on framework"
        );
        verifier.calls.borrow_mut().clear();

        // Verify staging was cleaned up and separate Conn Web.bundle + notices exist.
        assert!(
            is_official_slot_present(&layout, &config, policy),
            "installed official slot must be detected"
        );
        assert!(
            layout
                .conn_web_bundle(&config)
                .join("Contents/Info.plist")
                .is_file(),
            "separate Conn Web.bundle must exist"
        );
        assert!(
            layout.notices_dir(&config).join("LICENSE.txt").is_file(),
            "notices must be extracted and preserved"
        );

        // Offline reuse across Commander upgrade (renamed app bundle, same CEF pin) works without ZIP!
        fs::remove_file(&zip_path)?;
        let upgraded_exe =
            write_app_bundle(tmp.path(), "Commander.app", "conn-app", Some(&plist), true);
        let RuntimeMode::Official(upgraded_cfg) =
            resolve_runtime_mode_for_exe(&upgraded_exe, false, TEST_BOUNDS)?
        else {
            panic!("expected Official mode for upgraded app");
        };
        verify_cached_official_slot(
            &layout,
            &upgraded_cfg,
            policy,
            &verifier,
            ReuseHashMode::FullTree,
        )?;
        // Reuse checks all 4 targets individually without redundant --deep or extra -d -r- call.
        assert_eq!(
            *verifier.calls.borrow(),
            vec![
                (
                    "org.cef.framework.libcef_sandbox".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    false,
                ),
                (
                    "org.cef.framework.libvk_swiftshader".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    false,
                ),
                (
                    "org.cef.framework.libvulkan".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    false,
                ),
                (
                    "org.cef.framework".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    false,
                ),
            ],
            "reuse must verify all 4 targets without redundant --deep double-hashing or extra -d -r- calls"
        );
        verify_official_helpers(&upgraded_cfg, &verifier)?;

        // Installing another signed archive preserves the old cache slot.
        let mut alt_config = config.clone();
        alt_config.archive_sha256 = "b".repeat(64);
        let old_slot = layout.slot_dir(&config);
        let alt_slot = layout.slot_dir(&alt_config);
        assert_ne!(
            old_slot, alt_slot,
            "distinct archive hashes occupy distinct slots"
        );
        assert!(old_slot.is_dir(), "old cache slot must remain preserved");

        // Tamper detection: mutating a notice fails reuse check.
        fs::write(layout.notices_dir(&config).join("LICENSE.txt"), b"tampered")?;
        assert!(
            verify_cached_official_slot(
                &layout,
                &config,
                policy,
                &verifier,
                ReuseHashMode::SignatureBound,
            )
            .is_err(),
            "tampered notice must fail cache integrity verification"
        );

        // Restore notice, then test CDHash substitution rejection.
        fs::write(
            layout.notices_dir(&config).join("LICENSE.txt"),
            TEST_NOTICE_LICENSE,
        )?;
        let swapped_verifier = MockVerifier {
            calls: RefCell::new(Vec::new()),
            fail_identifier: None,
            override_cdhash: Some("f".repeat(40)),
        };
        assert!(
            verify_cached_official_slot(
                &layout,
                &config,
                policy,
                &swapped_verifier,
                ReuseHashMode::SignatureBound,
            )
            .is_err(),
            "CDHash mismatch must reject substituted signed framework"
        );

        // Unauthorized extra dylib inside framework fails reuse check.
        let rogue_dylib = layout
            .framework_dir(&config)
            .join("Libraries/libevil.dylib");
        fs::write(&rogue_dylib, make_thin_arm64_macho(b"evil", true))?;
        set_unix_mode(&rogue_dylib, 0o755)?;
        assert!(
            verify_cached_official_slot(
                &layout,
                &config,
                policy,
                &verifier,
                ReuseHashMode::SignatureBound,
            )
            .is_err(),
            "unauthorized extra dylib must fail native inventory check"
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn zip_extraction_rejects_symlinks_traversal_and_unexpected_files() -> Result<(), WebError> {
        let tmp = tempfile::tempdir()?;
        let notices = test_notice_specs();
        let policy = OfficialPolicy {
            bounds: TEST_BOUNDS,
            notices: &notices,
        };
        let pkg_root = package_root_name(CEF_VERSION, CEF_PLATFORM_ARM64);
        let layout = OfficialCacheLayout::new(tmp.path().join("cef-cache"));
        let verifier = MockVerifier::accepting();

        let run_case = |entries: Vec<ZipBuilderEntry>| -> Result<(), WebError> {
            let zip_bytes = build_zip(&entries);
            let zip_sha = hex(&Sha256::digest(&zip_bytes));
            let zip_path = tmp.path().join("bad.zip");
            fs::write(&zip_path, &zip_bytes)?;
            let cfg = OfficialRuntimeConfig {
                app_bundle_dir: tmp.path().join("Commander.app"),
                macos_dir: tmp.path().join("Commander.app/Contents/MacOS"),
                cef_version: CEF_VERSION.to_owned(),
                platform: CEF_PLATFORM_ARM64,
                archive_sha256: zip_sha,
                archive_bytes: zip_bytes.len() as u64,
                release_url: official_release_url(CEF_VERSION, CEF_PLATFORM_ARM64)?,
                package_root: pkg_root.clone(),
            };
            let lock = CrossProcessInstallLock::acquire(&layout, &cfg)?;
            install_official_from_zip_locked(&lock, &zip_path, &cfg, &layout, policy, &verifier)
        };

        // 1. Symlink entry rejected.
        let mut sym_entries = synthetic_valid_signed_zip_entries(&pkg_root, false);
        sym_entries.push(ZipBuilderEntry {
            name: format!("{pkg_root}/{FRAMEWORK_NAME}/Resources/link"),
            unix_mode: UNIX_S_IFLNK | 0o777,
            method: ZIP_METHOD_STORED,
            flags: 0,
            create_system: ZIP_CREATE_SYSTEM_UNIX,
            data: b"Info.plist".to_vec(),
        });
        assert!(
            run_case(sym_entries).is_err(),
            "symlink ZIP entry must be rejected"
        );

        // 2. Path traversal entry rejected.
        let mut trav_entries = synthetic_valid_signed_zip_entries(&pkg_root, false);
        trav_entries.push(ZipBuilderEntry {
            name: format!("{pkg_root}/../escape.txt"),
            unix_mode: UNIX_S_IFREG | 0o644,
            method: ZIP_METHOD_DEFLATED,
            flags: 0,
            create_system: ZIP_CREATE_SYSTEM_UNIX,
            data: b"escape".to_vec(),
        });
        assert!(
            run_case(trav_entries).is_err(),
            "path traversal ZIP entry must be rejected"
        );

        // 3. Conn Web.bundle or helper inside ZIP rejected.
        let mut extra_entries = synthetic_valid_signed_zip_entries(&pkg_root, false);
        extra_entries.push(ZipBuilderEntry {
            name: format!("{pkg_root}/Conn Web.bundle/Contents/Info.plist"),
            unix_mode: UNIX_S_IFREG | 0o644,
            method: ZIP_METHOD_DEFLATED,
            flags: 0,
            create_system: ZIP_CREATE_SYSTEM_UNIX,
            data: b"<plist/>".to_vec(),
        });
        assert!(
            run_case(extra_entries).is_err(),
            "unexpected Conn Web.bundle inside ZIP must be rejected"
        );

        // 4. Missing redistribution notice rejected.
        let mut no_notice = synthetic_valid_signed_zip_entries(&pkg_root, false);
        no_notice.retain(|e| !e.name.ends_with("CREDITS.html"));
        assert!(
            run_case(no_notice).is_err(),
            "ZIP missing redistribution notice must be rejected"
        );

        // 5. Unauthorized Mach-O disguised as resource rejected.
        let mut rogue_macho = synthetic_valid_signed_zip_entries(&pkg_root, false);
        rogue_macho.push(ZipBuilderEntry {
            name: format!("{pkg_root}/{FRAMEWORK_NAME}/Resources/sneaky.bin"),
            unix_mode: UNIX_S_IFREG | 0o644,
            method: ZIP_METHOD_DEFLATED,
            flags: 0,
            create_system: ZIP_CREATE_SYSTEM_UNIX,
            data: make_thin_arm64_macho(b"sneaky", true),
        });
        assert!(
            run_case(rogue_macho).is_err(),
            "unauthorized Mach-O disguised as resource must be rejected"
        );

        // 6. Encrypted ZIP entry rejected.
        let mut enc_entries = synthetic_valid_signed_zip_entries(&pkg_root, false);
        enc_entries.last_mut().expect("non-empty entries").flags |= ZIP_FLAG_ENCRYPTED;
        assert!(
            run_case(enc_entries).is_err(),
            "encrypted ZIP entry must be rejected"
        );

        // 7. Case-colliding ZIP entry rejected.
        let mut case_entries = synthetic_valid_signed_zip_entries(&pkg_root, false);
        case_entries.push(ZipBuilderEntry {
            name: format!("{pkg_root}/{FRAMEWORK_NAME}/Resources/ICUDTL.DAT"),
            unix_mode: UNIX_S_IFREG | 0o644,
            method: ZIP_METHOD_DEFLATED,
            flags: 0,
            create_system: ZIP_CREATE_SYSTEM_UNIX,
            data: b"dup".to_vec(),
        });
        assert!(
            run_case(case_entries).is_err(),
            "case-colliding ZIP entry must be rejected"
        );

        // 8. ZIP exceeding extracted bytes cap (zip bomb) rejected.
        let tiny_bounds_policy = OfficialPolicy {
            bounds: ZipBounds {
                max_extracted_bytes: 1024,
                ..TEST_BOUNDS
            },
            notices: &notices,
        };
        let valid_zip = build_zip(&synthetic_valid_signed_zip_entries(&pkg_root, false));
        let valid_sha = hex(&Sha256::digest(&valid_zip));
        let bomb_path = tmp.path().join("bomb.zip");
        fs::write(&bomb_path, &valid_zip)?;
        let bomb_cfg = OfficialRuntimeConfig {
            app_bundle_dir: tmp.path().join("Commander.app"),
            macos_dir: tmp.path().join("Commander.app/Contents/MacOS"),
            cef_version: CEF_VERSION.to_owned(),
            platform: CEF_PLATFORM_ARM64,
            archive_sha256: valid_sha,
            archive_bytes: valid_zip.len() as u64,
            release_url: official_release_url(CEF_VERSION, CEF_PLATFORM_ARM64)?,
            package_root: pkg_root,
        };
        let lock = CrossProcessInstallLock::acquire(&layout, &bomb_cfg)?;
        assert!(
            install_official_from_zip_locked(
                &lock,
                &bomb_path,
                &bomb_cfg,
                &layout,
                tiny_bounds_policy,
                &verifier,
            )
            .is_err(),
            "ZIP exceeding max_extracted_bytes cap must be rejected"
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn cross_process_lock_serializes_concurrent_installers() -> Result<(), WebError> {
        use std::sync::{Arc, atomic::AtomicBool};
        use std::time::Duration;

        let tmp = tempfile::tempdir()?;
        let layout = OfficialCacheLayout::new(tmp.path().join("cef-lock-test"));
        let config = OfficialRuntimeConfig {
            app_bundle_dir: tmp.path().join("Commander.app"),
            macos_dir: tmp.path().join("Commander.app/Contents/MacOS"),
            cef_version: CEF_VERSION.to_owned(),
            platform: CEF_PLATFORM_ARM64,
            archive_sha256: "c".repeat(64),
            archive_bytes: 150_000_000,
            release_url: official_release_url(CEF_VERSION, CEF_PLATFORM_ARM64)?,
            package_root: package_root_name(CEF_VERSION, CEF_PLATFORM_ARM64),
        };

        let first_lock = CrossProcessInstallLock::acquire(&layout, &config)?;
        let acquired_second = Arc::new(AtomicBool::new(false));
        let acquired_flag = Arc::clone(&acquired_second);

        let handle = std::thread::spawn(move || {
            let _second = CrossProcessInstallLock::acquire(&layout, &config)
                .expect("second lock acquisition");
            acquired_flag.store(true, Ordering::Release);
        });

        std::thread::sleep(Duration::from_millis(60));
        assert!(
            !acquired_second.load(Ordering::Acquire),
            "second installer must block while first holds cross-process lock"
        );
        drop(first_lock);
        handle.join().expect("lock thread panicked");
        assert!(
            acquired_second.load(Ordering::Acquire),
            "second installer must proceed once first releases cross-process lock"
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn private_0700_staging_symlink_hardlink_and_helper_policy_checks() -> Result<(), WebError> {
        use std::os::unix::fs::{MetadataExt as _, symlink};

        let tmp = tempfile::tempdir()?;
        let notices = test_notice_specs();
        let policy = OfficialPolicy {
            bounds: TEST_BOUNDS,
            notices: &notices,
        };
        let pkg_root = package_root_name(CEF_VERSION, CEF_PLATFORM_ARM64);
        let zip_bytes = build_zip(&synthetic_valid_signed_zip_entries(&pkg_root, false));
        let zip_sha = hex(&Sha256::digest(&zip_bytes));
        let zip_path = tmp.path().join("signed.zip");
        fs::write(&zip_path, &zip_bytes)?;

        let plist = official_info_plist(
            OFFICIAL_BUNDLE_ID,
            CEF_VERSION,
            &zip_sha,
            zip_bytes.len() as u64,
        );
        let exe = write_app_bundle(tmp.path(), "Commander.app", "conn-app", Some(&plist), true);
        let RuntimeMode::Official(config) = resolve_runtime_mode_for_exe(&exe, false, TEST_BOUNDS)?
        else {
            panic!("expected Official mode");
        };

        let layout = OfficialCacheLayout::new(tmp.path().join("cef-priv"));
        let staging = PrivateStagingDir::create(&layout)?;
        let stage_mode = fs::symlink_metadata(staging.path())?.mode() & 0o7777;
        assert_eq!(stage_mode, 0o700, "private staging dir must be mode 0700");
        drop(staging);

        let verifier = MockVerifier::accepting();
        let lock = CrossProcessInstallLock::acquire(&layout, &config)?;
        install_official_from_zip_locked(&lock, &zip_path, &config, &layout, policy, &verifier)?;
        drop(lock);

        // Fresh install runs --deep on the framework bundle and -d -r- on all 4 targets.
        assert_eq!(
            *verifier.calls.borrow(),
            vec![
                (
                    "org.cef.framework.libcef_sandbox".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    true,
                ),
                (
                    "org.cef.framework.libvk_swiftshader".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    true,
                ),
                (
                    "org.cef.framework.libvulkan".to_owned(),
                    EntitlementPolicy::None,
                    false,
                    true,
                ),
                (
                    "org.cef.framework".to_owned(),
                    EntitlementPolicy::None,
                    true,
                    true,
                ),
            ],
            "fresh install must verify all 4 targets with full requirement inspection and --deep on framework"
        );
        verifier.calls.borrow_mut().clear();

        let slot_mode = fs::symlink_metadata(layout.slot_dir(&config))?.mode() & 0o7777;
        assert_eq!(
            slot_mode, 0o700,
            "published official cache slot must be mode 0700"
        );

        // Helper verifier checks exact identifiers and entitlements (None vs AllowJitOnly).
        let helper_verifier = MockVerifier::accepting();
        let helpers = verify_official_helpers(&config, &helper_verifier)?;
        assert_eq!(
            helpers.helper_exe,
            config.helper_exe_path(),
            "base helper path must be Contents/MacOS/conn-cef-helper"
        );
        assert_eq!(
            helpers.renderer_exe,
            config.renderer_exe_path(),
            "renderer helper path must be Contents/MacOS/conn-cef-renderer"
        );
        let calls = helper_verifier.calls.borrow().clone();
        assert_eq!(
            calls,
            vec![
                (
                    OFFICIAL_HELPER_SIGNING_ID.to_owned(),
                    EntitlementPolicy::None,
                    false,
                    false,
                ),
                (
                    OFFICIAL_RENDERER_SIGNING_ID.to_owned(),
                    EntitlementPolicy::AllowJitOnly,
                    false,
                    false,
                ),
            ],
            "helper verification must check exact identifiers and entitlement policies"
        );

        // Symlinked helper binary must be refused.
        let renderer_path = config.renderer_exe_path();
        let real_copy = tmp.path().join("real-renderer");
        fs::rename(&renderer_path, &real_copy)?;
        symlink(&real_copy, &renderer_path)?;
        assert!(
            verify_official_helpers(&config, &helper_verifier).is_err(),
            "symlinked helper executable must be refused"
        );
        fs::remove_file(&renderer_path)?;
        fs::rename(&real_copy, &renderer_path)?;

        // Symlink inside cached slot must be refused on reuse.
        let link_in_slot = layout.framework_dir(&config).join("Resources/evil-link");
        symlink("Info.plist", &link_in_slot)?;
        assert!(
            verify_cached_official_slot(
                &layout,
                &config,
                policy,
                &verifier,
                ReuseHashMode::SignatureBound,
            )
            .is_err(),
            "symlink inside cached slot must fail reuse verification"
        );
        fs::remove_file(&link_in_slot)?;

        // Hardlinked file inside cached slot must be refused on reuse.
        let notice_file = layout.notices_dir(&config).join("README.txt");
        let hardlink_outside = tmp.path().join("hardlink-readme");
        fs::hard_link(&notice_file, &hardlink_outside)?;
        assert!(
            verify_cached_official_slot(
                &layout,
                &config,
                policy,
                &verifier,
                ReuseHashMode::SignatureBound,
            )
            .is_err(),
            "hardlinked file inside cached slot must fail reuse verification"
        );
        fs::remove_file(&hardlink_outside)?;

        // World-writable slot directory must be refused on reuse.
        set_unix_mode(&layout.slot_dir(&config), 0o777)?;
        assert!(
            verify_cached_official_slot(
                &layout,
                &config,
                policy,
                &verifier,
                ReuseHashMode::SignatureBound,
            )
            .is_err(),
            "group/world-writable cache slot must fail reuse verification"
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn macho_parser_and_official_default_layout_no_env_override() -> Result<(), WebError> {
        let signed = make_thin_arm64_macho(b"signed", true);
        let parsed = parse_thin_arm64_macho(&signed).expect("valid signed thin arm64 Mach-O");
        assert_eq!(parsed.filetype, MH_DYLIB, "must report MH_DYLIB filetype");
        assert!(parsed.has_code_signature, "must detect LC_CODE_SIGNATURE");

        let unsigned = make_thin_arm64_macho(b"unsigned", false);
        let parsed_u = parse_thin_arm64_macho(&unsigned).expect("valid unsigned thin arm64 Mach-O");
        assert!(
            !parsed_u.has_code_signature,
            "unsigned Mach-O must report has_code_signature=false"
        );

        assert!(
            parse_thin_arm64_macho(b"not a macho").is_none(),
            "non-Mach-O bytes must return None"
        );

        let sys_layout = OfficialCacheLayout::default_system()?;
        assert!(
            sys_layout
                .official_root()
                .ends_with("Library/Application Support/conn-gpui/cef/official"),
            "official layout must stay rooted in Application Support/conn-gpui/cef/official: {}",
            sys_layout.official_root().display()
        );
        assert!(
            sys_layout
                .profile_dir()
                .ends_with("Library/Application Support/conn-gpui/cef/profile"),
            "official profile must stay rooted in Application Support/conn-gpui/cef/profile"
        );
        Ok(())
    }
}

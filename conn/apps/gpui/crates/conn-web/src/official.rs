//! Official signed Commander bundle detection, Developer ID signature verification, the nested
//! CEF host check and the per-channel CEF paths.
//!
//! Official release builds of Commander (`Commander.app`) download a separate,
//! CEF-versioned signed runtime ZIP from GitHub Releases once per pinned CEF
//! version and architecture, extract it safely into a user-private cache with
//! a separate `Conn Web.bundle`, verify all nested Developer ID signatures and
//! redistribution notices before load, and reuse that verified cache across
//! Commander upgrades and offline launches without ad-hoc mutation, fallback,
//! or environment variable overrides. That download, extraction and cache live in
//! `official::cache` and need the `cef` feature; detection, signature checks, the nested
//! `Commander CEF Host.app` check and [`AppChannel`] paths do not.
//!
//! The nested CEF host sits at
//! `Commander.app/Contents/Helpers/Commander CEF Host.app/Contents/MacOS/conn-cef-host`, beside
//! its own `conn-cef-helper` and `conn-cef-renderer` (the layout the signing workflow accepts).

#[cfg(feature = "cef")]
mod cache;

#[cfg(feature = "cef")]
pub(crate) use cache::{
    CrossProcessInstallLock, OfficialCacheLayout, OfficialHelperPaths, OfficialPolicy,
    PrivateStagingDir, ReuseHashMode, install_official_from_zip_locked, is_official_slot_present,
    verify_cached_official_slot, verify_official_helpers,
};

use crate::{CEF_VERSION, WebError};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

/// Compile-time official release marker set by `build.rs` when
/// `CONN_WEB_OFFICIAL_RELEASE=1` is present during compilation.
pub(crate) const COMPILED_OFFICIAL_RELEASE: bool = cfg!(conn_web_official_release);

/// Trusted Apple Developer ID team identifier (`crates/proto/src/macos_signing.rs`).
pub(crate) const TRUSTED_TEAM_ID: &str = "9SVJ4SYB9B";
const DEVELOPER_ID_CA_OID: &str = "1.2.840.113635.100.6.2.6";
const DEVELOPER_ID_APPLICATION_OID: &str = "1.2.840.113635.100.6.1.13";

/// Official Commander production bundle identifier.
pub(crate) const OFFICIAL_BUNDLE_ID: &str = "com.nckrtl.conn";

/// Bundle identifier of the nested `Commander CEF Host.app`.
pub const OFFICIAL_CEF_HOST_BUNDLE_ID: &str = "com.nckrtl.conn.cef-host";
/// Code-signing identifier of the nested host bundle and its `conn-cef-host` main executable.
pub const OFFICIAL_HOST_SIGNING_ID: &str = "com.nckrtl.conn.cef-host";
/// Main executable of the nested host, in `Commander CEF Host.app/Contents/MacOS/`.
pub const OFFICIAL_HOST_BIN_NAME: &str = "conn-cef-host";
/// Directory name of the nested host bundle inside Commander's `Contents/Helpers/`.
pub const OFFICIAL_CEF_HOST_APP_NAME: &str = "Commander CEF Host.app";
/// Commander's directory for nested helper apps, relative to `Commander.app/Contents/`.
const HELPERS_DIR_NAME: &str = "Helpers";

/// Directory under the release CEF root where Commander stages the host it launches.
pub(crate) const STAGED_HOST_DIR_RELEASE: &str = "host-staged";
/// Directory under the development CEF root where Commander stages the host it launches.
pub(crate) const STAGED_HOST_DIR_DEV: &str = "host-staged-dev";

/// Environment variable overriding the development CEF root (`archive::CEF_DIR_ENV`).
const CEF_DIR_ENV: &str = "CONN_GPUI_CEF_DIR";
/// Environment variable overriding the development CEF profile (`archive::CEF_PROFILE_DIR_ENV`).
const CEF_PROFILE_DIR_ENV: &str = "CONN_GPUI_CEF_PROFILE_DIR";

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
#[cfg(feature = "cef")]
pub(crate) const MAX_OFFICIAL_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
#[cfg(feature = "cef")]
pub(crate) const MAX_OFFICIAL_ARCHIVE_ENTRIES: usize = 2048;
#[cfg(feature = "cef")]
pub(crate) const MAX_ZIP_CENTRAL_DIR_BYTES: u64 = 32 * 1024 * 1024;

/// Archive size and entry limits for official runtime ZIP verification.
///
/// Without `cef` only the archive byte range checked against `OrbitCefArchiveBytes` remains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ZipBounds {
    pub(crate) min_zip_bytes: u64,
    pub(crate) max_zip_bytes: u64,
    #[cfg(feature = "cef")]
    pub(crate) max_extracted_bytes: u64,
    #[cfg(feature = "cef")]
    pub(crate) max_entries: usize,
    #[cfg(feature = "cef")]
    pub(crate) max_central_dir_bytes: u64,
}

impl ZipBounds {
    pub(crate) const PRODUCTION: Self = Self {
        min_zip_bytes: MIN_OFFICIAL_ZIP_BYTES,
        max_zip_bytes: MAX_OFFICIAL_ZIP_BYTES,
        #[cfg(feature = "cef")]
        max_extracted_bytes: MAX_OFFICIAL_EXTRACTED_BYTES,
        #[cfg(feature = "cef")]
        max_entries: MAX_OFFICIAL_ARCHIVE_ENTRIES,
        #[cfg(feature = "cef")]
        max_central_dir_bytes: MAX_ZIP_CENTRAL_DIR_BYTES,
    };
}

/// Active runtime mode resolved for the current executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RuntimeMode {
    Dev,
    Official(OfficialRuntimeConfig),
}

/// Which official bundle the running executable belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OfficialBundle {
    /// `Commander.app` itself (`com.nckrtl.conn`).
    Commander,
    /// `Commander.app/Contents/Helpers/Commander CEF Host.app` (`com.nckrtl.conn.cef-host`).
    CefHost,
}

/// Validated metadata for an official signed Commander bundle or its nested CEF host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OfficialRuntimeConfig {
    pub(crate) bundle: OfficialBundle,
    pub(crate) app_bundle_dir: PathBuf,
    pub(crate) macos_dir: PathBuf,
    /// Non-empty `OrbitSourceCommit` of the bundle.
    pub(crate) source_commit: String,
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
    #[cfg(feature = "cef")]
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
#[cfg(feature = "cef")]
#[must_use]
pub(crate) fn should_use_renderer_binary(process_type: &str) -> bool {
    process_type == "renderer"
}

/// Validates `--type=<kind>` in helper arguments and enforces executable role isolation.
///
/// Rejects missing, empty, malformed, or duplicate `--type` flags, refuses `--type=renderer`
/// on `conn-cef-helper`, and refuses any non-renderer `--type` on `conn-cef-renderer`.
#[cfg(feature = "cef")]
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
#[cfg(feature = "cef")]
pub(crate) fn resolve_current_runtime_mode() -> Result<RuntimeMode, WebError> {
    let exe = std::env::current_exe().map_err(|err| {
        WebError::Runtime(format!("failed to resolve current executable path: {err}"))
    })?;
    resolve_runtime_mode_for_exe(&exe, COMPILED_OFFICIAL_RELEASE, ZipBounds::PRODUCTION)
}

/// Resolves official vs dev runtime mode for `exe_path`.
///
/// Two official bundle shapes are accepted: `Commander.app` itself (`com.nckrtl.conn`) and its
/// nested `Commander.app/Contents/Helpers/Commander CEF Host.app` (`com.nckrtl.conn.cef-host`),
/// each with a non-empty `OrbitSourceCommit` and valid `OrbitCef*` pins. Any other bundle that
/// carries an official marker fails closed. This only reads the nested host's own `Info.plist`;
/// Commander checks that it matches its own with [`verify_official_cef_host`].
///
/// A third place is allowed for the host: the staged copy Commander launches,
/// `<official CEF root>/host-staged/Commander CEF Host.app` ([`AppChannel::staged_host_dir`]),
/// and no other path.
pub(crate) fn resolve_runtime_mode_for_exe(
    exe_path: &Path,
    compiled_official: bool,
    bounds: ZipBounds,
) -> Result<RuntimeMode, WebError> {
    let staged_root = production_staged_root();
    resolve_runtime_mode_for_exe_in(exe_path, compiled_official, bounds, staged_root.as_deref())
}

/// The release staging directory, when the passwd home resolves.
fn production_staged_root() -> Option<PathBuf> {
    official_cef_root()
        .ok()
        .map(|root| root.join(STAGED_HOST_DIR_RELEASE))
}

/// [`resolve_runtime_mode_for_exe`] with the one allowed staging directory injected: a host
/// bundle at exactly `<staged_root>/Commander CEF Host.app` is the CEF host too.
pub(crate) fn resolve_runtime_mode_for_exe_in(
    exe_path: &Path,
    compiled_official: bool,
    bounds: ZipBounds,
    staged_root: Option<&Path>,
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

    // The bundle's place decides which identifier it must declare: the host only at
    // `<outer>.app/Contents/Helpers/Commander CEF Host.app` or at the one staged path,
    // Commander anywhere else.
    let bundle = if is_nested_cef_host_bundle(&app_bundle_dir)
        || is_staged_cef_host_bundle(&app_bundle_dir, staged_root)
    {
        OfficialBundle::CefHost
    } else {
        OfficialBundle::Commander
    };
    official_config_from_plist(dict, bundle, app_bundle_dir, macos_dir, bounds)
        .map(RuntimeMode::Official)
}

/// The validated official configuration a bundle's `Info.plist` dictionary declares, for a bundle
/// that must be `bundle`.
fn official_config_from_plist(
    dict: &plist::Dictionary,
    bundle: OfficialBundle,
    app_bundle_dir: PathBuf,
    macos_dir: PathBuf,
    bounds: ZipBounds,
) -> Result<OfficialRuntimeConfig, WebError> {
    let expected_bundle_id = match bundle {
        OfficialBundle::CefHost => OFFICIAL_CEF_HOST_BUNDLE_ID,
        OfficialBundle::Commander => OFFICIAL_BUNDLE_ID,
    };
    let bundle_id = dict
        .get(PLIST_KEY_BUNDLE_ID)
        .and_then(plist::Value::as_string);
    if bundle_id != Some(expected_bundle_id) {
        return Err(WebError::Integrity(format!(
            "official release bundle {} must declare {PLIST_KEY_BUNDLE_ID}={expected_bundle_id:?} (got {bundle_id:?})",
            app_bundle_dir.display()
        )));
    }

    let source_commit = dict
        .get(PLIST_KEY_SOURCE_COMMIT)
        .and_then(plist::Value::as_string)
        .filter(|commit| !commit.trim().is_empty())
        .ok_or_else(|| {
            WebError::Integrity(format!(
                "official release bundle {} must declare a non-empty string {PLIST_KEY_SOURCE_COMMIT}",
                app_bundle_dir.display()
            ))
        })?
        .to_owned();
    let parsed = parse_official_plist_metadata(dict, bounds)?;
    let platform = current_official_platform()?;
    let release_url = official_release_url(&parsed.cef_version, platform)?;
    let package_root = package_root_name(&parsed.cef_version, platform);

    Ok(OfficialRuntimeConfig {
        bundle,
        app_bundle_dir,
        macos_dir,
        source_commit,
        cef_version: parsed.cef_version,
        platform,
        archive_sha256: parsed.archive_sha256,
        archive_bytes: parsed.archive_bytes,
        release_url,
        package_root,
    })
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

/// Whether `app_dir` is exactly `<staged_root>/Commander CEF Host.app` (compared lexically, so
/// no other spelling of a path is accepted).
fn is_staged_cef_host_bundle(app_dir: &Path, staged_root: Option<&Path>) -> bool {
    staged_root.is_some_and(|root| {
        root.is_absolute() && app_dir == root.join(OFFICIAL_CEF_HOST_APP_NAME).as_path()
    })
}

/// Whether `app_dir` is `<outer>.app/Contents/Helpers/Commander CEF Host.app`, by path shape.
fn is_nested_cef_host_bundle(app_dir: &Path) -> bool {
    let name_is = |path: Option<&Path>, expected: &str| {
        path.and_then(Path::file_name).and_then(|n| n.to_str()) == Some(expected)
    };
    let helpers_dir = app_dir.parent();
    let contents_dir = helpers_dir.and_then(Path::parent);
    let outer = contents_dir.and_then(Path::parent);
    name_is(Some(app_dir), OFFICIAL_CEF_HOST_APP_NAME)
        && name_is(helpers_dir, HELPERS_DIR_NAME)
        && name_is(contents_dir, "Contents")
        && outer
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".app"))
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

/// Resolves the current user's home directory from the OS passwd database on Unix so
/// environment variables such as `HOME` cannot redirect the official signed CEF cache.
fn official_home_dir() -> Result<PathBuf, WebError> {
    #[cfg(unix)]
    {
        use std::ffi::CStr;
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

/// `~/Library/Application Support/conn-gpui/cef` under `home`.
fn cef_root_under(home: &Path) -> PathBuf {
    home.join("Library")
        .join("Application Support")
        .join("conn-gpui")
        .join("cef")
}

/// The release CEF root, from the OS passwd home and never from the environment.
pub(crate) fn official_cef_root() -> Result<PathBuf, WebError> {
    Ok(cef_root_under(&official_home_dir()?))
}

// ---------------------------------------------------------------------------
// Per-channel CEF paths
// ---------------------------------------------------------------------------

/// Which Commander build the CEF paths belong to, so release and development builds never share a
/// CEF profile or host socket.
///
/// These are path helpers only; `conn-cef-host` still takes its profile through `--profile-dir`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AppChannel {
    /// Official release builds. Paths come from the OS passwd home and ignore every CEF
    /// environment override.
    Release,
    /// Development builds. Paths honor `CONN_GPUI_CEF_DIR`, `CONN_GPUI_CEF_PROFILE_DIR` and
    /// `HOME`.
    Dev,
}

impl AppChannel {
    /// The channel this build was compiled for: [`AppChannel::Release`] when built with
    /// `CONN_WEB_OFFICIAL_RELEASE=1`, otherwise [`AppChannel::Dev`].
    #[must_use]
    pub const fn for_build() -> Self {
        if COMPILED_OFFICIAL_RELEASE {
            Self::Release
        } else {
            Self::Dev
        }
    }

    /// The channel of the Commander executable at `exe`: [`AppChannel::Release`] for an official
    /// bundle (its markers and pins verified), [`AppChannel::Dev`] for a development build (an
    /// unbundled binary, a `.dev` bundle, or a marker-free `com.nckrtl.conn` bundle).
    ///
    /// # Errors
    ///
    /// [`WebError::Integrity`] when the bundle carries official markers that do not verify, or
    /// this build is official and the bundle is not; there is no fallback to `Dev`.
    pub fn for_exe(exe: &Path) -> Result<Self, WebError> {
        Self::for_exe_with(exe, COMPILED_OFFICIAL_RELEASE)
    }

    /// [`AppChannel::for_exe`] with the build marker injected.
    pub(crate) fn for_exe_with(exe: &Path, compiled_official: bool) -> Result<Self, WebError> {
        match resolve_runtime_mode_for_exe(exe, compiled_official, ZipBounds::PRODUCTION) {
            Ok(RuntimeMode::Official(_)) => Ok(Self::Release),
            Ok(RuntimeMode::Dev) => Ok(Self::Dev),
            Err(WebError::Integrity(message)) => Err(WebError::Integrity(message)),
            Err(other) => Err(WebError::Integrity(other.to_string())),
        }
    }

    /// The channel name both peers put in their `HELLO`: `release` or `dev`.
    #[must_use]
    pub const fn hello_channel(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Dev => "dev",
        }
    }

    /// The CEF root directory, reading the process environment.
    ///
    /// # Errors
    ///
    /// Fails when the home directory can't be resolved.
    pub fn cef_root(self) -> Result<PathBuf, WebError> {
        self.cef_root_with(|name| std::env::var_os(name))
    }

    /// The CEF root directory, reading environment variables through `env`.
    ///
    /// Release: `<passwd home>/Library/Application Support/conn-gpui/cef`. Dev:
    /// `CONN_GPUI_CEF_DIR` when set (made absolute), else
    /// `$HOME/Library/Application Support/conn-gpui/cef`.
    ///
    /// # Errors
    ///
    /// Fails when the home directory can't be resolved, or a Dev override can't be made
    /// absolute.
    pub fn cef_root_with(
        self,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<PathBuf, WebError> {
        match self {
            Self::Release => official_cef_root(),
            Self::Dev => {
                if let Some(dir) = non_empty_env(&env, CEF_DIR_ENV) {
                    // CEF rejects relative paths.
                    return Ok(std::path::absolute(dir)?);
                }
                let home = non_empty_env(&env, "HOME").ok_or_else(|| {
                    WebError::Runtime("HOME environment variable is not set".into())
                })?;
                Ok(cef_root_under(Path::new(&home)))
            }
        }
    }

    /// The Chromium profile directory, reading the process environment.
    ///
    /// # Errors
    ///
    /// Fails when the home directory can't be resolved.
    pub fn profile_dir(self) -> Result<PathBuf, WebError> {
        self.profile_dir_with(|name| std::env::var_os(name))
    }

    /// The Chromium profile directory, reading environment variables through `env`.
    ///
    /// Release: `<release CEF root>/profile`. Dev: `CONN_GPUI_CEF_PROFILE_DIR` when set (made
    /// absolute), else `<dev CEF root>/profile-dev`.
    ///
    /// # Errors
    ///
    /// Fails when the home directory can't be resolved, or a Dev override can't be made
    /// absolute.
    pub fn profile_dir_with(
        self,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<PathBuf, WebError> {
        match self {
            Self::Release => Ok(official_cef_root()?.join("profile")),
            Self::Dev => {
                if let Some(dir) = non_empty_env(&env, CEF_PROFILE_DIR_ENV) {
                    return Ok(std::path::absolute(dir)?);
                }
                Ok(self.cef_root_with(env)?.join("profile-dev"))
            }
        }
    }

    /// Where Commander stages the `Commander CEF Host.app` it launches, reading the process
    /// environment.
    ///
    /// # Errors
    ///
    /// As [`AppChannel::staged_host_dir_with`].
    pub fn staged_host_dir(self) -> Result<PathBuf, WebError> {
        self.staged_host_dir_with(|name| std::env::var_os(name))
    }

    /// Where Commander stages the host it launches, reading environment variables through `env`:
    /// `<release CEF root>/host-staged` for Release (no override reaches it), and
    /// `<dev CEF root>/host-staged-dev` for Dev (`CONN_GPUI_CEF_DIR` and `HOME` apply).
    ///
    /// # Errors
    ///
    /// As [`AppChannel::cef_root_with`].
    pub fn staged_host_dir_with(
        self,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<PathBuf, WebError> {
        Ok(match self {
            Self::Release => official_cef_root()?.join(STAGED_HOST_DIR_RELEASE),
            Self::Dev => self.cef_root_with(env)?.join(STAGED_HOST_DIR_DEV),
        })
    }

    /// The CEF host socket directory under the process temporary directory.
    #[must_use]
    pub fn socket_dir(self) -> PathBuf {
        self.socket_dir_in(&std::env::temp_dir())
    }

    /// The CEF host socket directory under `temp_dir`: `com.nckrtl.conn.cef-host` for Release,
    /// `com.nckrtl.conn.cef-host.dev` for Dev (the names `ipc::default_socket_dir` uses).
    #[must_use]
    pub fn socket_dir_in(self, temp_dir: &Path) -> PathBuf {
        temp_dir.join(match self {
            Self::Release => "com.nckrtl.conn.cef-host",
            Self::Dev => "com.nckrtl.conn.cef-host.dev",
        })
    }
}

/// What the running executable is, as the CEF host checks its own identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeIdentity {
    /// An official bundle; its `HELLO` carries this verified `OrbitCefArchiveSha256` and the
    /// `release` channel.
    Official {
        /// The bundle's verified pinned archive digest.
        archive_sha256: String,
    },
    /// A development build; its `HELLO` carries [`crate::PINNED_CEF_ARCHIVE_SHA256`] and the
    /// `dev` channel.
    Dev,
}

/// The identity of the running executable.
///
/// # Errors
///
/// [`WebError::Integrity`] when its bundle carries official markers that do not verify (no
/// fallback to `Dev`), or [`WebError::Runtime`] when the executable cannot be found.
pub fn current_runtime_identity() -> Result<RuntimeIdentity, WebError> {
    let exe = std::env::current_exe().map_err(|err| {
        WebError::Runtime(format!("failed to resolve current executable path: {err}"))
    })?;
    runtime_identity_for_exe(&exe, COMPILED_OFFICIAL_RELEASE)
}

/// [`current_runtime_identity`] for `exe` with the build marker injected.
pub(crate) fn runtime_identity_for_exe(
    exe: &Path,
    compiled_official: bool,
) -> Result<RuntimeIdentity, WebError> {
    Ok(
        match resolve_runtime_mode_for_exe(exe, compiled_official, ZipBounds::PRODUCTION)? {
            RuntimeMode::Official(config) => RuntimeIdentity::Official {
                archive_sha256: config.archive_sha256,
            },
            RuntimeMode::Dev => RuntimeIdentity::Dev,
        },
    )
}

fn non_empty_env(env: &impl Fn(&str) -> Option<OsString>, name: &str) -> Option<OsString> {
    env(name).filter(|value| !value.is_empty())
}

#[cfg(all(unix, any(feature = "cef", test)))]
fn set_unix_mode(path: &Path, mode: u32) -> Result<(), WebError> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(all(not(unix), any(feature = "cef", test)))]
fn set_unix_mode(_path: &Path, _mode: u32) -> Result<(), WebError> {
    Ok(())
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

/// Verifies a single staged helper binary (`conn-cef-helper` or `conn-cef-renderer`).
pub(crate) fn verify_staged_helper_binary(
    exe_path: &Path,
    role: HelperBinaryRole,
    verifier: &dyn SignatureVerifier,
) -> Result<VerifiedSignature, WebError> {
    check_signed_executable_file(exe_path)?;
    let spec = SignedTargetSpec {
        identifier: role.signing_identifier(),
        entitlements: role.entitlement_policy(),
        deep: false,
        check_embedded_requirement: false,
    };
    verifier.verify_target(exe_path, &spec)
}

/// Refuses a signed executable that is missing, a symlink or not a regular file, hardlinked,
/// not executable, or writable by group or others.
fn check_signed_executable_file(exe_path: &Path) -> Result<(), WebError> {
    let meta = fs::symlink_metadata(exe_path).map_err(|err| {
        WebError::Integrity(format!(
            "missing required official binary {}: {err}",
            exe_path.display()
        ))
    })?;
    if !meta.file_type().is_file() {
        return Err(WebError::Integrity(format!(
            "official binary {} must be a regular non-symlink file",
            exe_path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() != 1 {
            return Err(WebError::Integrity(format!(
                "official binary {} must not be hardlinked",
                exe_path.display()
            )));
        }
        let perm = meta.mode() & 0o7777;
        if (perm & 0o7022) != 0 || (perm & 0o111) == 0 {
            return Err(WebError::Integrity(format!(
                "official binary {} has unsafe mode 0o{perm:o}",
                exe_path.display()
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// `Contents/MacOS/conn-panel-service`
// ---------------------------------------------------------------------------

/// The persistent web-panel service, in Commander's own `Contents/MacOS/`.
pub const OFFICIAL_PANEL_SERVICE_BIN_NAME: &str = "conn-panel-service";
/// Code-signing identifier of `Contents/MacOS/conn-panel-service` (zero entitlements).
pub const OFFICIAL_PANEL_SERVICE_SIGNING_ID: &str = crate::ipc::PANEL_SERVICE_SIGNING_ID;

/// What Commander's own `Contents/MacOS` may hold: `conn-app` (required) and these.
/// `conn-panel-service` is optional, so an older bundle without it stays valid (rollback).
const COMMANDER_MACOS_OPTIONAL_ENTRIES: &[&str] = &[
    "conn-browser-panel",
    "conn-database-helper",
    OFFICIAL_PANEL_SERVICE_BIN_NAME,
];

/// The panel service an official Commander bundle carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OfficialPanelService {
    /// A development Commander: it starts a development service of its own choosing.
    Dev,
    /// An official bundle from before the service (valid for rollback): it has none to start.
    Absent,
    /// The verified `Contents/MacOS/conn-panel-service`.
    Verified {
        /// The executable to launch.
        exe: PathBuf,
        /// SHA-256 code directory hash of its signature.
        cdhash: String,
    },
}

/// Verifies the panel service of the official Commander bundle that `commander_exe` runs from.
///
/// Commander's `Contents/MacOS` must hold `conn-app` and nothing beyond `conn-browser-panel`,
/// `conn-database-helper` and `conn-panel-service`. When `conn-panel-service` is there it must
/// be a regular, non-symlinked file with one link, that group and others can't write, signed by
/// Developer ID team `9SVJ4SYB9B` as `com.nckrtl.conn.panel-service`, with hardened runtime and
/// no entitlements at all.
///
/// # Errors
///
/// Returns [`WebError::Integrity`] when any check fails, with no fallback.
#[cfg(target_os = "macos")]
pub fn verify_official_panel_service(
    commander_exe: &Path,
) -> Result<OfficialPanelService, WebError> {
    verify_official_panel_service_for_exe(
        commander_exe,
        COMPILED_OFFICIAL_RELEASE,
        ZipBounds::PRODUCTION,
        &MacCodesignVerifier,
    )
}

/// [`verify_official_panel_service`] with the build marker, bounds and verifier injected.
pub(crate) fn verify_official_panel_service_for_exe(
    commander_exe: &Path,
    compiled_official: bool,
    bounds: ZipBounds,
    verifier: &dyn SignatureVerifier,
) -> Result<OfficialPanelService, WebError> {
    let commander = match resolve_runtime_mode_for_exe(commander_exe, compiled_official, bounds)? {
        RuntimeMode::Dev => return Ok(OfficialPanelService::Dev),
        RuntimeMode::Official(commander) => commander,
    };
    if commander.bundle != OfficialBundle::Commander {
        return Err(WebError::Integrity(format!(
            "{} is not an official Commander bundle, so it has no panel service",
            commander.app_bundle_dir.display()
        )));
    }
    let macos_dir = commander.app_bundle_dir.join("Contents").join("MacOS");
    if !check_commander_macos_entries(&macos_dir)? {
        return Ok(OfficialPanelService::Absent);
    }
    let exe = macos_dir.join(OFFICIAL_PANEL_SERVICE_BIN_NAME);
    check_signed_executable_file(&exe)?;
    let spec = SignedTargetSpec {
        identifier: OFFICIAL_PANEL_SERVICE_SIGNING_ID,
        entitlements: EntitlementPolicy::None,
        deep: false,
        check_embedded_requirement: false,
    };
    let signature = verifier.verify_target(&exe, &spec)?;
    Ok(OfficialPanelService::Verified {
        exe,
        cdhash: signature.cdhash,
    })
}

/// Checks Commander's `Contents/MacOS` entries against its allowlist; returns whether
/// `conn-panel-service` is among them.
fn check_commander_macos_entries(macos_dir: &Path) -> Result<bool, WebError> {
    let mut has_app = false;
    let mut has_service = false;
    for entry in fs::read_dir(macos_dir)? {
        let name = entry?.file_name();
        let name = name.to_str().unwrap_or_default();
        if name == "conn-app" {
            has_app = true;
        } else if name == OFFICIAL_PANEL_SERVICE_BIN_NAME {
            has_service = true;
        } else if !COMMANDER_MACOS_OPTIONAL_ENTRIES.contains(&name) {
            return Err(WebError::Integrity(format!(
                "unexpected entry {name:?} in {}",
                macos_dir.display()
            )));
        }
    }
    if !has_app {
        return Err(WebError::Integrity(format!(
            "{} holds no conn-app",
            macos_dir.display()
        )));
    }
    Ok(has_service)
}

// ---------------------------------------------------------------------------
// Nested `Commander CEF Host.app`
// ---------------------------------------------------------------------------

/// A verified nested `Commander.app/Contents/Helpers/Commander CEF Host.app`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfficialCefHost {
    /// `Commander.app/Contents/Helpers/Commander CEF Host.app`.
    pub app_bundle_dir: PathBuf,
    /// `.../Contents/MacOS/conn-cef-host`, the executable to launch.
    pub host_exe: PathBuf,
    /// `.../Contents/MacOS/conn-cef-helper`.
    pub helper_exe: PathBuf,
    /// `.../Contents/MacOS/conn-cef-renderer`.
    pub renderer_exe: PathBuf,
    /// `OrbitSourceCommit` shared by Commander and the host.
    pub source_commit: String,
    /// SHA-256 code directory hash of the host bundle's signature.
    pub host_cdhash: String,
    /// `OrbitCefArchiveSha256` shared by Commander and the host: the digest both put in `HELLO`.
    pub archive_sha256: String,
}

/// Verifies the nested CEF host of the official Commander bundle that `commander_exe` runs from.
///
/// Returns `Ok(None)` when `commander_exe` runs in development mode (no official markers), where
/// Commander uses an unbundled development `conn-cef-host`. For an official Commander it checks:
///
/// - `Contents/Helpers/Commander CEF Host.app`, its `Contents` and `Contents/MacOS` are real
///   directories that group and others can't write, and `Contents/MacOS` holds exactly
///   `conn-cef-host`, `conn-cef-helper` and `conn-cef-renderer`;
/// - the host's `Info.plist` declares `com.nckrtl.conn.cef-host`, and its `OrbitSourceCommit` and
///   `OrbitCef*` values equal Commander's;
/// - each binary is a regular, non-symlinked, non-hardlinked file that group and others can't
///   write, signed by Developer ID team `9SVJ4SYB9B` with its designated requirement, hardened
///   runtime and a secure timestamp: `conn-cef-host` (the bundle) and `conn-cef-helper` with no
///   entitlements, `conn-cef-renderer` with only `com.apple.security.cs.allow-jit`.
///
/// # Errors
///
/// Returns [`WebError::Integrity`] when any check fails, with no fallback.
#[cfg(target_os = "macos")]
pub fn verify_official_cef_host(commander_exe: &Path) -> Result<Option<OfficialCefHost>, WebError> {
    verify_official_cef_host_for_exe(
        commander_exe,
        COMPILED_OFFICIAL_RELEASE,
        ZipBounds::PRODUCTION,
        &MacCodesignVerifier,
    )
}

/// [`verify_official_cef_host`] with the build marker, bounds and signature verifier injected.
pub(crate) fn verify_official_cef_host_for_exe(
    commander_exe: &Path,
    compiled_official: bool,
    bounds: ZipBounds,
    verifier: &dyn SignatureVerifier,
) -> Result<Option<OfficialCefHost>, WebError> {
    match resolve_runtime_mode_for_exe(commander_exe, compiled_official, bounds)? {
        RuntimeMode::Dev => Ok(None),
        RuntimeMode::Official(commander) => {
            verify_nested_cef_host(&commander, bounds, verifier).map(Some)
        }
    }
}

/// Verifies the nested CEF host of the official Commander bundle described by `commander`.
pub(crate) fn verify_nested_cef_host(
    commander: &OfficialRuntimeConfig,
    bounds: ZipBounds,
    verifier: &dyn SignatureVerifier,
) -> Result<OfficialCefHost, WebError> {
    if commander.bundle != OfficialBundle::Commander {
        return Err(WebError::Integrity(format!(
            "{} is not an official Commander bundle, so it has no nested CEF host",
            commander.app_bundle_dir.display()
        )));
    }
    let helpers_dir = commander
        .app_bundle_dir
        .join("Contents")
        .join(HELPERS_DIR_NAME);
    check_bundle_dir(&helpers_dir)?;
    let app_bundle_dir = helpers_dir.join(OFFICIAL_CEF_HOST_APP_NAME);
    let host_exe = app_bundle_dir
        .join("Contents")
        .join("MacOS")
        .join(OFFICIAL_HOST_BIN_NAME);
    // The host's own runtime mode re-reads its `Info.plist` (bundle identifier, non-empty
    // `OrbitSourceCommit`, `OrbitCef*` pins), forced official so nothing falls back to Dev.
    require_host_runtime_mode(&host_exe, &app_bundle_dir, bounds, None)?;
    verify_cef_host_bundle_contents(&app_bundle_dir, commander, bounds, verifier)
}

/// What a staged copy of the host must match: the Commander it belongs to and the host it was
/// copied from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CefHostPins {
    /// The verified official Commander.
    pub(crate) commander: OfficialRuntimeConfig,
    /// The code directory hash of Commander's verified nested host.
    pub(crate) host_cdhash: String,
    /// The `OrbitCefArchiveSha256` both bundles pin.
    pub(crate) archive_sha256: String,
}

/// Verifies the nested host of the official Commander at `commander_exe` and returns it with
/// the pins its staged copies must match (`None` for a development Commander).
#[cfg(target_os = "macos")]
pub(crate) fn verify_official_cef_host_pins(
    commander_exe: &Path,
) -> Result<Option<(OfficialCefHost, CefHostPins)>, WebError> {
    match resolve_runtime_mode_for_exe(
        commander_exe,
        COMPILED_OFFICIAL_RELEASE,
        ZipBounds::PRODUCTION,
    )? {
        RuntimeMode::Dev => Ok(None),
        RuntimeMode::Official(commander) => {
            let host =
                verify_nested_cef_host(&commander, ZipBounds::PRODUCTION, &MacCodesignVerifier)?;
            let pins = CefHostPins {
                commander,
                host_cdhash: host.host_cdhash.clone(),
                archive_sha256: host.archive_sha256.clone(),
            };
            Ok(Some((host, pins)))
        }
    }
}

/// Requires `host_exe` to resolve, forced official, as the CEF host bundle `app_bundle_dir`.
fn require_host_runtime_mode(
    host_exe: &Path,
    app_bundle_dir: &Path,
    bounds: ZipBounds,
    staged_root: Option<&Path>,
) -> Result<(), WebError> {
    let RuntimeMode::Official(host) =
        resolve_runtime_mode_for_exe_in(host_exe, true, bounds, staged_root)?
    else {
        return Err(WebError::Integrity(format!(
            "CEF host {} did not resolve to an official bundle",
            app_bundle_dir.display()
        )));
    };
    if host.bundle != OfficialBundle::CefHost || host.app_bundle_dir != app_bundle_dir {
        return Err(WebError::Integrity(format!(
            "CEF host {} did not resolve as {OFFICIAL_CEF_HOST_BUNDLE_ID} at an allowed path",
            app_bundle_dir.display()
        )));
    }
    Ok(())
}

/// Verifies what a `Commander CEF Host.app` holds, wherever it is (a candidate being staged under
/// `.stage-*` too; its path is never trusted from this check): real directories group and others
/// can't write, exactly the three executables, a single-link `Info.plist` declaring
/// `com.nckrtl.conn.cef-host` with Commander's `OrbitSourceCommit` and `OrbitCef*` values, and
/// independent signature and entitlement checks of `conn-cef-host` (the bundle),
/// `conn-cef-helper` and `conn-cef-renderer`.
fn verify_cef_host_bundle_contents(
    app_bundle_dir: &Path,
    commander: &OfficialRuntimeConfig,
    bounds: ZipBounds,
    verifier: &dyn SignatureVerifier,
) -> Result<OfficialCefHost, WebError> {
    let contents_dir = app_bundle_dir.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    for dir in [app_bundle_dir, &contents_dir, &macos_dir] {
        check_bundle_dir(dir)?;
    }
    check_exact_host_executables(&macos_dir)?;

    let info_plist = contents_dir.join("Info.plist");
    check_info_plist_file(&info_plist)?;
    let value = plist::Value::from_file(&info_plist).map_err(|err| {
        WebError::Integrity(format!("failed to parse {}: {err}", info_plist.display()))
    })?;
    let dict = value.as_dictionary().ok_or_else(|| {
        WebError::Integrity(format!(
            "{} root must be a plist dictionary",
            info_plist.display()
        ))
    })?;
    let host = official_config_from_plist(
        dict,
        OfficialBundle::CefHost,
        app_bundle_dir.to_path_buf(),
        macos_dir,
        bounds,
    )?;
    let pins = [
        (
            PLIST_KEY_SOURCE_COMMIT,
            &host.source_commit,
            &commander.source_commit,
        ),
        (
            PLIST_KEY_CEF_VERSION,
            &host.cef_version,
            &commander.cef_version,
        ),
        (
            PLIST_KEY_CEF_ARCHIVE_SHA256,
            &host.archive_sha256,
            &commander.archive_sha256,
        ),
        ("release URL", &host.release_url, &commander.release_url),
        ("package root", &host.package_root, &commander.package_root),
    ];
    for (key, nested, outer) in pins {
        if nested != outer {
            return Err(WebError::Integrity(format!(
                "CEF host {key} {nested:?} does not match Commander's {outer:?}"
            )));
        }
    }
    if host.archive_bytes != commander.archive_bytes || host.platform != commander.platform {
        return Err(WebError::Integrity(format!(
            "CEF host {PLIST_KEY_CEF_ARCHIVE_BYTES} or platform does not match Commander's"
        )));
    }

    let host_exe = host.macos_dir.join(OFFICIAL_HOST_BIN_NAME);
    check_signed_executable_file(&host_exe)?;
    let host_signature = verifier.verify_target(
        app_bundle_dir,
        &SignedTargetSpec {
            identifier: OFFICIAL_HOST_SIGNING_ID,
            entitlements: EntitlementPolicy::None,
            deep: false,
            check_embedded_requirement: false,
        },
    )?;
    let helper_exe = host.helper_exe_path();
    let renderer_exe = host.renderer_exe_path();
    verify_staged_helper_binary(&helper_exe, HelperBinaryRole::Helper, verifier)?;
    verify_staged_helper_binary(&renderer_exe, HelperBinaryRole::Renderer, verifier)?;

    Ok(OfficialCefHost {
        app_bundle_dir: app_bundle_dir.to_path_buf(),
        host_exe,
        helper_exe,
        renderer_exe,
        source_commit: host.source_commit,
        host_cdhash: host_signature.cdhash,
        archive_sha256: host.archive_sha256,
    })
}

/// Requires a verified host to be exactly the one `pins` names.
fn require_pinned_host(host: &OfficialCefHost, pins: &CefHostPins) -> Result<(), WebError> {
    if host.host_cdhash != pins.host_cdhash {
        return Err(WebError::Integrity(format!(
            "CEF host {} has code directory hash {} instead of Commander's {}",
            host.app_bundle_dir.display(),
            host.host_cdhash,
            pins.host_cdhash
        )));
    }
    if host.archive_sha256 != pins.archive_sha256 {
        return Err(WebError::Integrity(format!(
            "CEF host {} pins another CEF archive",
            host.app_bundle_dir.display()
        )));
    }
    Ok(())
}

/// Verifies a candidate copy of the host at any path (a `.stage-*` directory) against `pins`:
/// its contents ([`verify_cef_host_bundle_contents`]) and exactly the pinned host's code
/// directory hash and archive digest. It does not make the path an allowed runtime location.
pub(crate) fn verify_cef_host_candidate(
    app_bundle_dir: &Path,
    pins: &CefHostPins,
    bounds: ZipBounds,
    verifier: &dyn SignatureVerifier,
) -> Result<OfficialCefHost, WebError> {
    let host = verify_cef_host_bundle_contents(app_bundle_dir, &pins.commander, bounds, verifier)?;
    require_pinned_host(&host, pins)?;
    Ok(host)
}

/// Verifies the staged host at its final path, `<staged_root>/Commander CEF Host.app`, right
/// before it is launched: `staged_root` passes the staging directory checks
/// ([`check_staging_dir`]), the host's own runtime mode resolves it as the CEF host at exactly
/// that allowed path, its contents verify, and it is exactly the pinned host.
pub(crate) fn verify_staged_official_cef_host(
    staged_root: &Path,
    pins: &CefHostPins,
    bounds: ZipBounds,
    verifier: &dyn SignatureVerifier,
) -> Result<OfficialCefHost, WebError> {
    check_staging_dir(staged_root)?;
    let app_bundle_dir = staged_root.join(OFFICIAL_CEF_HOST_APP_NAME);
    let host_exe = app_bundle_dir
        .join("Contents")
        .join("MacOS")
        .join(OFFICIAL_HOST_BIN_NAME);
    require_host_runtime_mode(&host_exe, &app_bundle_dir, bounds, Some(staged_root))?;
    verify_cef_host_candidate(&app_bundle_dir, pins, bounds, verifier)
}

// ---------------------------------------------------------------------------
// Staging directory checks
// ---------------------------------------------------------------------------

/// The effective user id.
fn effective_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// What a directory on the way to the staging directory is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DirFacts {
    pub(crate) is_symlink: bool,
    pub(crate) is_dir: bool,
    pub(crate) uid: u32,
    pub(crate) mode: u32,
}

impl DirFacts {
    fn of(path: &Path) -> Result<Self, WebError> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = fs::symlink_metadata(path)?;
        Ok(Self {
            is_symlink: meta.file_type().is_symlink(),
            is_dir: meta.file_type().is_dir(),
            uid: meta.uid(),
            mode: meta.mode() & 0o7777,
        })
    }
}

/// Whether an ancestor of the staging directory may stay on the way to it, and whether the walk
/// goes on: one of this user's real directories that group and others can't write (as existing
/// `0o755` installs are) continues; a root-owned directory ends the walk as the system's own;
/// a symlink, a non-directory, a writable one or another user's fails.
pub(crate) fn check_staging_ancestor(
    path: &Path,
    facts: DirFacts,
    euid: u32,
) -> Result<bool, WebError> {
    if facts.uid == euid {
        if facts.is_symlink || !facts.is_dir {
            return Err(WebError::Integrity(format!(
                "CEF host staging ancestor {} must be a real directory, not a symlink",
                path.display()
            )));
        }
        if facts.mode & 0o022 != 0 {
            return Err(WebError::Integrity(format!(
                "CEF host staging ancestor {} is writable by group or others (0o{:o})",
                path.display(),
                facts.mode
            )));
        }
        return Ok(true);
    }
    if facts.uid == 0 {
        return Ok(false);
    }
    Err(WebError::Integrity(format!(
        "CEF host staging ancestor {} belongs to another user",
        path.display()
    )))
}

/// Requires `dir` itself to be this user's private (`0o700`), real directory.
pub(crate) fn check_staging_dir_itself(
    dir: &Path,
    facts: DirFacts,
    euid: u32,
) -> Result<(), WebError> {
    if facts.is_symlink || !facts.is_dir {
        return Err(WebError::Integrity(format!(
            "CEF host staging directory {} must be a real directory, not a symlink",
            dir.display()
        )));
    }
    if facts.uid != euid {
        return Err(WebError::Integrity(format!(
            "CEF host staging directory {} belongs to another user",
            dir.display()
        )));
    }
    if facts.mode & 0o077 != 0 {
        return Err(WebError::Integrity(format!(
            "CEF host staging directory {} must be private (0o700), not 0o{:o}",
            dir.display(),
            facts.mode
        )));
    }
    Ok(())
}

/// Checks the staging directory `dir` (an absolute path) and the ancestors on the way to it
/// ([`check_staging_dir_itself`], [`check_staging_ancestor`]).
pub(crate) fn check_staging_dir(dir: &Path) -> Result<(), WebError> {
    if !dir.is_absolute() {
        return Err(WebError::Integrity(format!(
            "CEF host staging directory {} must be absolute",
            dir.display()
        )));
    }
    let euid = effective_uid();
    check_staging_dir_itself(dir, DirFacts::of(dir)?, euid)?;
    for ancestor in dir.ancestors().skip(1) {
        if !check_staging_ancestor(ancestor, DirFacts::of(ancestor)?, euid)? {
            break;
        }
    }
    Ok(())
}

/// Refuses a bundle directory that is a symlink, not a directory, or writable by group or others.
fn check_bundle_dir(dir: &Path) -> Result<(), WebError> {
    let meta = fs::symlink_metadata(dir).map_err(|err| {
        WebError::Integrity(format!(
            "missing nested CEF host directory {}: {err}",
            dir.display()
        ))
    })?;
    if !meta.file_type().is_dir() {
        return Err(WebError::Integrity(format!(
            "nested CEF host path {} must be a real directory, not a symlink",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let perm = meta.mode() & 0o7777;
        if (perm & 0o7022) != 0 {
            return Err(WebError::Integrity(format!(
                "nested CEF host directory {} has unsafe mode 0o{perm:o}",
                dir.display()
            )));
        }
    }
    Ok(())
}

/// Refuses an `Info.plist` that is hardlinked or writable by group or others.
/// (`resolve_runtime_mode_for_exe` already requires a regular non-symlink file.)
fn check_info_plist_file(path: &Path) -> Result<(), WebError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = fs::symlink_metadata(path)?;
        let perm = meta.mode() & 0o7777;
        if !meta.file_type().is_file() || meta.nlink() != 1 || (perm & 0o7022) != 0 {
            return Err(WebError::Integrity(format!(
                "nested CEF host {} must be a single-link regular file that group and others can't write",
                path.display()
            )));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Requires the host's `Contents/MacOS` to hold exactly its three executables.
fn check_exact_host_executables(macos_dir: &Path) -> Result<(), WebError> {
    let expected = [
        OFFICIAL_HOST_BIN_NAME,
        OFFICIAL_HELPER_BIN_NAME,
        OFFICIAL_RENDERER_BIN_NAME,
    ];
    let mut found = Vec::new();
    for entry in fs::read_dir(macos_dir)? {
        let name = entry?.file_name();
        let Some(name) = name.to_str().filter(|name| expected.contains(name)) else {
            return Err(WebError::Integrity(format!(
                "unexpected entry {name:?} in nested CEF host {}",
                macos_dir.display()
            )));
        };
        found.push(name.to_owned());
    }
    found.sort_unstable();
    let mut wanted: Vec<String> = expected.iter().map(|name| (*name).to_owned()).collect();
    wanted.sort_unstable();
    if found != wanted {
        return Err(WebError::Integrity(format!(
            "nested CEF host {} must contain exactly {expected:?} (found {found:?})",
            macos_dir.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sha2::{Digest as _, Sha256};
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    /// Accepts every signature (unless `fail_identifier` matches) and records each call.
    pub(crate) struct MockVerifier {
        pub(crate) calls: RefCell<Vec<(String, EntitlementPolicy, bool, bool)>>,
        pub(crate) fail_identifier: Option<String>,
        pub(crate) override_cdhash: Option<String>,
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    impl MockVerifier {
        pub(crate) fn accepting() -> Self {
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
                let host_exe = target
                    .join("Contents")
                    .join("MacOS")
                    .join(OFFICIAL_HOST_BIN_NAME);
                let target_bytes = if host_exe.is_file() {
                    fs::read(host_exe)?
                } else if target.is_dir() {
                    fs::read(target.join("Chromium Embedded Framework"))?
                } else {
                    fs::read(target)?
                };
                sha256_hex(&target_bytes)[..40].to_owned()
            };
            Ok(VerifiedSignature { cdhash })
        }
    }

    pub(crate) fn write_app_bundle(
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

    const TEST_SOURCE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    pub(crate) fn official_info_plist(
        bundle_id: &str,
        cef_ver: &str,
        sha256: &str,
        bytes: u64,
    ) -> String {
        info_plist_with(bundle_id, Some(TEST_SOURCE_COMMIT), cef_ver, sha256, bytes)
    }

    fn info_plist_with(
        bundle_id: &str,
        source_commit: Option<&str>,
        cef_ver: &str,
        sha256: &str,
        bytes: u64,
    ) -> String {
        let commit = source_commit.map_or_else(String::new, |commit| {
            format!("<key>OrbitSourceCommit</key><string>{commit}</string>")
        });
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>{bundle_id}</string>
  {commit}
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
    #[cfg(feature = "cef")]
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

    // -----------------------------------------------------------------------
    // Nested `Commander CEF Host.app`
    // -----------------------------------------------------------------------

    const ALLOW_JIT_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>com.apple.security.cs.allow-jit</key><true/>
</dict></plist>"#;

    /// Runs the real `codesign -dvvv` and entitlement parsers over synthesized output, so team,
    /// identifier and entitlement policy are checked as in production.
    struct FakeCodesign {
        team: &'static str,
        /// Entitlements XML per signing identifier; absent means none.
        entitlements: BTreeMap<&'static str, &'static str>,
        calls: RefCell<Vec<String>>,
    }

    impl FakeCodesign {
        fn signed_as_built() -> Self {
            Self {
                team: TRUSTED_TEAM_ID,
                entitlements: BTreeMap::from([(OFFICIAL_RENDERER_SIGNING_ID, ALLOW_JIT_XML)]),
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl SignatureVerifier for FakeCodesign {
        fn verify_target(
            &self,
            target: &Path,
            spec: &SignedTargetSpec<'_>,
        ) -> Result<VerifiedSignature, WebError> {
            self.calls.borrow_mut().push(format!(
                "{}:{}",
                spec.identifier,
                target.file_name().and_then(|n| n.to_str()).unwrap_or("")
            ));
            let team = self.team;
            let details = format!(
                "Identifier={}\nCodeDirectory v=20500 size=1 flags=0x10000(runtime) hashes=1+5 location=embedded\nCDHash=0123456789abcdef0123456789abcdef01234567\nAuthority=Developer ID Application: Hard Impact ({team})\nAuthority=Developer ID Certification Authority\nAuthority=Apple Root CA\nTimestamp=15 Dec 2026 at 12:00:00\nTeamIdentifier={team}\n",
                spec.identifier
            );
            let cdhash = verify_signature_details(&details, spec.identifier)?;
            let entitlements = self
                .entitlements
                .get(spec.identifier)
                .copied()
                .unwrap_or("");
            verify_entitlements(entitlements, spec.entitlements)?;
            Ok(VerifiedSignature { cdhash })
        }
    }

    const HOST_SHA: &str = "abababababababababababababababababababababababababababababababab";
    const HOST_BYTES: u64 = 150_000_000;

    fn commander_plist() -> String {
        official_info_plist(OFFICIAL_BUNDLE_ID, CEF_VERSION, HOST_SHA, HOST_BYTES)
    }

    pub(crate) fn host_plist() -> String {
        official_info_plist(
            OFFICIAL_CEF_HOST_BUNDLE_ID,
            CEF_VERSION,
            HOST_SHA,
            HOST_BYTES,
        )
    }

    /// Writes `<root>/Commander.app` in the nested layout and returns `conn-app`'s path.
    pub(crate) fn write_nested_commander(
        root: &Path,
        host_info_plist: &str,
    ) -> Result<PathBuf, WebError> {
        let commander_exe = write_app_bundle(
            root,
            "Commander.app",
            "conn-app",
            Some(&commander_plist()),
            false,
        );
        let helpers = root.join("Commander.app/Contents/Helpers");
        fs::create_dir_all(&helpers)?;
        set_unix_mode(&helpers, 0o755)?;
        write_host_bundle(&helpers.join(OFFICIAL_CEF_HOST_APP_NAME), host_info_plist)?;
        Ok(commander_exe)
    }

    /// Writes a `Commander CEF Host.app` at `host_app`: its three executables and `Info.plist`.
    pub(crate) fn write_host_bundle(
        host_app: &Path,
        host_info_plist: &str,
    ) -> Result<(), WebError> {
        let macos = host_app.join("Contents/MacOS");
        fs::create_dir_all(&macos)?;
        for dir in [host_app, &host_app.join("Contents"), &macos] {
            set_unix_mode(dir, 0o755)?;
        }
        for bin in [
            OFFICIAL_HOST_BIN_NAME,
            OFFICIAL_HELPER_BIN_NAME,
            OFFICIAL_RENDERER_BIN_NAME,
        ] {
            fs::write(macos.join(bin), bin.as_bytes())?;
            set_unix_mode(&macos.join(bin), 0o755)?;
        }
        let plist = host_app.join("Contents/Info.plist");
        fs::write(&plist, host_info_plist)?;
        set_unix_mode(&plist, 0o644)?;
        Ok(())
    }

    /// The pins of the verified nested host of the official Commander at `commander_exe`.
    pub(crate) fn release_pins(
        commander_exe: &Path,
        verifier: &dyn SignatureVerifier,
    ) -> Result<CefHostPins, WebError> {
        let RuntimeMode::Official(commander) =
            resolve_runtime_mode_for_exe_in(commander_exe, false, ZipBounds::PRODUCTION, None)?
        else {
            return Err(WebError::Integrity("not an official Commander".into()));
        };
        let host = verify_nested_cef_host(&commander, ZipBounds::PRODUCTION, verifier)?;
        Ok(CefHostPins {
            commander,
            host_cdhash: host.host_cdhash,
            archive_sha256: host.archive_sha256,
        })
    }

    fn host_macos(root: &Path) -> PathBuf {
        root.join("Commander.app/Contents/Helpers")
            .join(OFFICIAL_CEF_HOST_APP_NAME)
            .join("Contents/MacOS")
    }

    fn verify_with(
        commander_exe: &Path,
        verifier: &dyn SignatureVerifier,
    ) -> Result<Option<OfficialCefHost>, WebError> {
        verify_official_cef_host_for_exe(commander_exe, false, ZipBounds::PRODUCTION, verifier)
    }

    fn write_panel_service(root: &Path) -> Result<PathBuf, WebError> {
        let exe = root
            .join("Commander.app/Contents/MacOS")
            .join(OFFICIAL_PANEL_SERVICE_BIN_NAME);
        fs::write(&exe, b"service")?;
        set_unix_mode(&exe, 0o755)?;
        Ok(exe)
    }

    fn verify_service(
        commander_exe: &Path,
        verifier: &dyn SignatureVerifier,
    ) -> Result<OfficialPanelService, WebError> {
        verify_official_panel_service_for_exe(commander_exe, false, ZipBounds::PRODUCTION, verifier)
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn the_panel_service_verifies_with_zero_entitlements_and_legacy_bundles_stay_valid()
    -> Result<(), WebError> {
        let tmp = tempfile::tempdir()?;
        let commander_exe = write_nested_commander(tmp.path(), &host_plist())?;
        // A bundle from before the service is valid: there is just no service to start.
        assert_eq!(
            verify_service(&commander_exe, &FakeCodesign::signed_as_built())?,
            OfficialPanelService::Absent
        );
        let exe = write_panel_service(tmp.path())?;
        let fake = FakeCodesign::signed_as_built();
        match verify_service(&commander_exe, &fake)? {
            OfficialPanelService::Verified { exe: verified, .. } => assert_eq!(verified, exe),
            other => panic!("not verified: {other:?}"),
        }
        assert_eq!(
            fake.calls.borrow().as_slice(),
            [format!(
                "{OFFICIAL_PANEL_SERVICE_SIGNING_ID}:{OFFICIAL_PANEL_SERVICE_BIN_NAME}"
            )],
            "signed under its own identifier"
        );
        let mock = MockVerifier::accepting();
        verify_service(&commander_exe, &mock)?;
        assert_eq!(
            mock.calls.borrow().as_slice(),
            [(
                OFFICIAL_PANEL_SERVICE_SIGNING_ID.to_owned(),
                EntitlementPolicy::None,
                false,
                false
            )],
            "zero entitlements"
        );
        // A development Commander verifies nothing.
        let dev = tempfile::tempdir()?;
        let dev_exe = dev.path().join("conn-app");
        fs::write(&dev_exe, b"exe")?;
        assert_eq!(
            verify_service(&dev_exe, &MockVerifier::accepting())?,
            OfficialPanelService::Dev
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn a_tampered_linked_entitled_or_foreign_panel_service_is_refused() -> Result<(), WebError> {
        type Tamper = fn(&Path, &Path) -> std::io::Result<()>;
        let cases: [(&str, Tamper); 6] = [
            ("group-writable", |exe, _| {
                set_unix_mode(exe, 0o775).map_err(std::io::Error::other)
            }),
            ("not executable", |exe, _| {
                set_unix_mode(exe, 0o644).map_err(std::io::Error::other)
            }),
            ("hardlinked", |exe, root| {
                fs::hard_link(exe, root.join("linked"))
            }),
            ("a symlink", |exe, root| {
                let real = root.join("real-service");
                fs::rename(exe, &real)?;
                std::os::unix::fs::symlink(&real, exe)
            }),
            ("a directory", |exe, _| {
                fs::remove_file(exe)?;
                fs::create_dir(exe)
            }),
            ("beside an unknown executable", |exe, _| {
                let other = exe.with_file_name("conn-extra");
                fs::write(&other, b"x")
            }),
        ];
        for (what, tamper) in cases {
            let tmp = tempfile::tempdir()?;
            let commander_exe = write_nested_commander(tmp.path(), &host_plist())?;
            let exe = write_panel_service(tmp.path())?;
            tamper(&exe, tmp.path())?;
            assert!(
                matches!(
                    verify_service(&commander_exe, &MockVerifier::accepting()),
                    Err(WebError::Integrity(_))
                ),
                "{what} must be refused"
            );
        }

        let tmp = tempfile::tempdir()?;
        let commander_exe = write_nested_commander(tmp.path(), &host_plist())?;
        write_panel_service(tmp.path())?;
        let mut entitled = FakeCodesign::signed_as_built();
        entitled
            .entitlements
            .insert(OFFICIAL_PANEL_SERVICE_SIGNING_ID, ALLOW_JIT_XML);
        assert!(
            verify_service(&commander_exe, &entitled).is_err(),
            "any entitlement is refused"
        );
        let foreign = FakeCodesign {
            team: "AAAAAAAAAA",
            ..FakeCodesign::signed_as_built()
        };
        assert!(
            verify_service(&commander_exe, &foreign).is_err(),
            "another team"
        );
        let failing = MockVerifier {
            fail_identifier: Some(OFFICIAL_PANEL_SERVICE_SIGNING_ID.to_owned()),
            ..MockVerifier::accepting()
        };
        assert!(
            verify_service(&commander_exe, &failing).is_err(),
            "a broken signature"
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn nested_cef_host_resolves_and_verifies() -> Result<(), WebError> {
        let tmp = tempfile::tempdir()?;
        let commander_exe = write_nested_commander(tmp.path(), &host_plist())?;
        let macos = host_macos(tmp.path());

        // The host and its helpers resolve Official mode from the nested bundle.
        let RuntimeMode::Official(host) = resolve_runtime_mode_for_exe(
            &macos.join(OFFICIAL_HOST_BIN_NAME),
            false,
            ZipBounds::PRODUCTION,
        )?
        else {
            panic!("nested conn-cef-host must resolve Official mode");
        };
        assert_eq!(
            host.bundle,
            OfficialBundle::CefHost,
            "nested host bundle kind"
        );
        assert_eq!(host.source_commit, TEST_SOURCE_COMMIT, "host source commit");
        assert_eq!(
            host.macos_dir, macos,
            "host helpers sit beside conn-cef-host"
        );
        for helper in [OFFICIAL_HELPER_BIN_NAME, OFFICIAL_RENDERER_BIN_NAME] {
            assert!(
                matches!(
                    resolve_runtime_mode_for_exe(
                        &macos.join(helper),
                        false,
                        ZipBounds::PRODUCTION
                    )?,
                    RuntimeMode::Official(OfficialRuntimeConfig {
                        bundle: OfficialBundle::CefHost,
                        ..
                    })
                ),
                "{helper} inside the nested host must resolve Official mode"
            );
        }
        let RuntimeMode::Official(commander) =
            resolve_runtime_mode_for_exe(&commander_exe, false, ZipBounds::PRODUCTION)?
        else {
            panic!("nested-layout Commander must resolve Official mode");
        };
        assert_eq!(
            commander.bundle,
            OfficialBundle::Commander,
            "outer bundle kind"
        );
        assert_eq!(
            commander.source_commit, TEST_SOURCE_COMMIT,
            "Commander source commit"
        );

        let verifier = FakeCodesign::signed_as_built();
        let verified = verify_with(&commander_exe, &verifier)?.expect("official Commander");
        assert_eq!(
            verified,
            OfficialCefHost {
                app_bundle_dir: macos
                    .parent()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf)
                    .expect("host bundle dir"),
                host_exe: macos.join(OFFICIAL_HOST_BIN_NAME),
                helper_exe: macos.join(OFFICIAL_HELPER_BIN_NAME),
                renderer_exe: macos.join(OFFICIAL_RENDERER_BIN_NAME),
                source_commit: TEST_SOURCE_COMMIT.to_owned(),
                host_cdhash: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                archive_sha256: HOST_SHA.to_owned(),
            },
            "verified nested host paths"
        );
        assert_eq!(
            *verifier.calls.borrow(),
            vec![
                format!("{OFFICIAL_HOST_SIGNING_ID}:{OFFICIAL_CEF_HOST_APP_NAME}"),
                format!("{OFFICIAL_HELPER_SIGNING_ID}:{OFFICIAL_HELPER_BIN_NAME}"),
                format!("{OFFICIAL_RENDERER_SIGNING_ID}:{OFFICIAL_RENDERER_BIN_NAME}"),
            ],
            "the host bundle and both helpers are each verified"
        );

        // The injected policy is the same one `verify_staged_helper_binary` applies.
        let mock = MockVerifier::accepting();
        verify_with(&commander_exe, &mock)?;
        assert_eq!(
            mock.calls
                .borrow()
                .iter()
                .map(|(id, ent, deep, req)| (id.as_str(), *ent, *deep, *req))
                .collect::<Vec<_>>(),
            vec![
                (
                    OFFICIAL_HOST_SIGNING_ID,
                    EntitlementPolicy::None,
                    false,
                    false
                ),
                (
                    OFFICIAL_HELPER_SIGNING_ID,
                    EntitlementPolicy::None,
                    false,
                    false
                ),
                (
                    OFFICIAL_RENDERER_SIGNING_ID,
                    EntitlementPolicy::AllowJitOnly,
                    false,
                    false
                ),
            ],
            "entitlement policies for the three nested binaries"
        );

        // A development Commander has no official host to verify.
        let dev_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.conn</string>
</dict></plist>"#;
        let dev_exe = write_app_bundle(tmp.path(), "Local.app", "conn-app", Some(dev_plist), false);
        assert_eq!(verify_with(&dev_exe, &verifier)?, None, "dev Commander");
        let unbundled = tmp.path().join("conn-app");
        assert_eq!(
            verify_with(&unbundled, &verifier)?,
            None,
            "unbundled dev Commander"
        );
        // An unbundled dev host stays in Dev mode.
        assert_eq!(
            resolve_runtime_mode_for_exe(
                &tmp.path().join(OFFICIAL_HOST_BIN_NAME),
                false,
                ZipBounds::PRODUCTION
            )?,
            RuntimeMode::Dev,
            "unbundled dev conn-cef-host"
        );
        // Only Commander has a nested host.
        assert!(
            verify_nested_cef_host(&host, ZipBounds::PRODUCTION, &verifier).is_err(),
            "the nested host itself has no nested host"
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn nested_cef_host_plist_failures_fail_closed() -> Result<(), WebError> {
        let other_sha = "cd".repeat(32);
        let cases: Vec<(&str, String)> = vec![
            (
                "wrong bundle id",
                official_info_plist(OFFICIAL_BUNDLE_ID, CEF_VERSION, HOST_SHA, HOST_BYTES),
            ),
            (
                "helper bundle id",
                official_info_plist(
                    "com.nckrtl.conn.cef-helper",
                    CEF_VERSION,
                    HOST_SHA,
                    HOST_BYTES,
                ),
            ),
            (
                "missing OrbitSourceCommit",
                info_plist_with(
                    OFFICIAL_CEF_HOST_BUNDLE_ID,
                    None,
                    CEF_VERSION,
                    HOST_SHA,
                    HOST_BYTES,
                ),
            ),
            (
                "empty OrbitSourceCommit",
                info_plist_with(
                    OFFICIAL_CEF_HOST_BUNDLE_ID,
                    Some(""),
                    CEF_VERSION,
                    HOST_SHA,
                    HOST_BYTES,
                ),
            ),
            (
                "bad OrbitCefVersion",
                official_info_plist(
                    OFFICIAL_CEF_HOST_BUNDLE_ID,
                    "155.0.0+gdeadbee+chromium-155.0.0.0",
                    HOST_SHA,
                    HOST_BYTES,
                ),
            ),
            (
                "bad OrbitCefArchiveSha256",
                official_info_plist(
                    OFFICIAL_CEF_HOST_BUNDLE_ID,
                    CEF_VERSION,
                    &HOST_SHA.to_ascii_uppercase(),
                    HOST_BYTES,
                ),
            ),
            (
                "bad OrbitCefArchiveBytes",
                official_info_plist(OFFICIAL_CEF_HOST_BUNDLE_ID, CEF_VERSION, HOST_SHA, 1),
            ),
            (
                "source commit differs from Commander",
                info_plist_with(
                    OFFICIAL_CEF_HOST_BUNDLE_ID,
                    Some("fedcba9876543210fedcba9876543210fedcba98"),
                    CEF_VERSION,
                    HOST_SHA,
                    HOST_BYTES,
                ),
            ),
            (
                "archive digest differs from Commander",
                official_info_plist(
                    OFFICIAL_CEF_HOST_BUNDLE_ID,
                    CEF_VERSION,
                    &other_sha,
                    HOST_BYTES,
                ),
            ),
            (
                "archive size differs from Commander",
                official_info_plist(
                    OFFICIAL_CEF_HOST_BUNDLE_ID,
                    CEF_VERSION,
                    HOST_SHA,
                    HOST_BYTES + 1,
                ),
            ),
            ("corrupt Info.plist", "not a plist".to_owned()),
        ];
        let verifier = FakeCodesign::signed_as_built();
        for (label, plist) in cases {
            let tmp = tempfile::tempdir()?;
            let commander_exe = write_nested_commander(tmp.path(), &plist)?;
            assert!(
                verify_with(&commander_exe, &verifier).is_err(),
                "{label} must fail closed"
            );
            assert!(
                verifier.calls.borrow().is_empty(),
                "{label} must fail before any signature check"
            );
        }

        // The host identifier is only accepted at `<outer>.app/Contents/Helpers/`.
        let tmp = tempfile::tempdir()?;
        for (app_name, label) in [
            (OFFICIAL_CEF_HOST_APP_NAME, "top-level host bundle"),
            ("Other.app", "host identifier on another bundle"),
        ] {
            let exe = write_app_bundle(
                tmp.path(),
                app_name,
                OFFICIAL_HOST_BIN_NAME,
                Some(&host_plist()),
                true,
            );
            assert!(
                resolve_runtime_mode_for_exe(&exe, false, ZipBounds::PRODUCTION).is_err(),
                "{label} must fail closed"
            );
        }
        // A nested host still fails closed without official markers once compiled official.
        let tmp = tempfile::tempdir()?;
        write_nested_commander(tmp.path(), "<plist version=\"1.0\"><dict/></plist>")?;
        assert!(
            resolve_runtime_mode_for_exe(
                &host_macos(tmp.path()).join(OFFICIAL_HOST_BIN_NAME),
                true,
                ZipBounds::PRODUCTION
            )
            .is_err(),
            "compiled official host without metadata must fail closed"
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn nested_cef_host_signature_and_filesystem_failures_fail_closed() -> Result<(), WebError> {
        use std::os::unix::fs::symlink;

        // Signature policy failures.
        let extra_renderer = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>com.apple.security.cs.allow-jit</key><true/>
  <key>com.apple.security.cs.disable-library-validation</key><true/>
</dict></plist>"#;
        let mut renderer_extra = FakeCodesign::signed_as_built();
        renderer_extra
            .entitlements
            .insert(OFFICIAL_RENDERER_SIGNING_ID, extra_renderer);
        let mut host_entitled = FakeCodesign::signed_as_built();
        host_entitled
            .entitlements
            .insert(OFFICIAL_HOST_SIGNING_ID, ALLOW_JIT_XML);
        let mut helper_entitled = FakeCodesign::signed_as_built();
        helper_entitled
            .entitlements
            .insert(OFFICIAL_HELPER_SIGNING_ID, ALLOW_JIT_XML);
        let mut renderer_missing_jit = FakeCodesign::signed_as_built();
        renderer_missing_jit.entitlements.clear();
        let mut wrong_team = FakeCodesign::signed_as_built();
        wrong_team.team = "ABCDE12345";
        let host_unsigned = MockVerifier {
            calls: RefCell::new(Vec::new()),
            fail_identifier: Some(OFFICIAL_HOST_SIGNING_ID.to_owned()),
            override_cdhash: None,
        };
        let verifiers: [(&str, &dyn SignatureVerifier); 6] = [
            ("renderer with an extra entitlement", &renderer_extra),
            ("host with an entitlement", &host_entitled),
            ("helper with an entitlement", &helper_entitled),
            ("renderer without allow-jit", &renderer_missing_jit),
            ("wrong team", &wrong_team),
            ("host signature rejected", &host_unsigned),
        ];
        let tmp = tempfile::tempdir()?;
        let commander_exe = write_nested_commander(tmp.path(), &host_plist())?;
        for (label, verifier) in verifiers {
            assert!(
                verify_with(&commander_exe, verifier).is_err(),
                "{label} must fail closed"
            );
        }

        // Filesystem failures.
        let ok = FakeCodesign::signed_as_built();
        type Tamper = fn(&Path) -> Result<(), WebError>;
        let tampers: [(&str, Tamper); 7] = [
            ("symlinked renderer", |macos| {
                let renderer = macos.join(OFFICIAL_RENDERER_BIN_NAME);
                let real = macos.join("../real-renderer");
                fs::rename(&renderer, &real)?;
                symlink(&real, &renderer)?;
                Ok(())
            }),
            ("symlinked host executable", |macos| {
                let host = macos.join(OFFICIAL_HOST_BIN_NAME);
                let real = macos.join("../real-host");
                fs::rename(&host, &real)?;
                symlink(&real, &host)?;
                Ok(())
            }),
            ("hardlinked helper", |macos| {
                fs::hard_link(
                    macos.join(OFFICIAL_HELPER_BIN_NAME),
                    macos.join("../helper-link"),
                )?;
                Ok(())
            }),
            ("group-writable renderer", |macos| {
                set_unix_mode(&macos.join(OFFICIAL_RENDERER_BIN_NAME), 0o775)
            }),
            ("world-writable MacOS directory", |macos| {
                set_unix_mode(macos, 0o777)
            }),
            ("extra executable", |macos| {
                fs::write(macos.join("conn-app"), b"extra")?;
                set_unix_mode(&macos.join("conn-app"), 0o755)
            }),
            ("missing renderer", |macos| {
                fs::remove_file(macos.join(OFFICIAL_RENDERER_BIN_NAME))?;
                Ok(())
            }),
        ];
        for (label, tamper) in tampers {
            let tmp = tempfile::tempdir()?;
            let commander_exe = write_nested_commander(tmp.path(), &host_plist())?;
            verify_with(&commander_exe, &ok)?;
            tamper(&host_macos(tmp.path()))?;
            assert!(
                verify_with(&commander_exe, &ok).is_err(),
                "{label} must fail closed"
            );
        }

        // A symlinked host bundle is refused.
        let tmp = tempfile::tempdir()?;
        let commander_exe = write_nested_commander(tmp.path(), &host_plist())?;
        let host_app = tmp
            .path()
            .join("Commander.app/Contents/Helpers")
            .join(OFFICIAL_CEF_HOST_APP_NAME);
        let moved = tmp.path().join("Moved Host.app");
        fs::rename(&host_app, &moved)?;
        symlink(&moved, &host_app)?;
        assert!(
            verify_with(&commander_exe, &ok).is_err(),
            "symlinked host bundle must fail closed"
        );
        Ok(())
    }

    // -----------------------------------------------------------------------
    // AppChannel paths
    // -----------------------------------------------------------------------

    fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let vars: BTreeMap<String, OsString> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
            .collect();
        move |name| vars.get(name).cloned()
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn app_channel_release_ignores_environment() -> Result<(), WebError> {
        let hostile = env_of(&[
            ("HOME", "/hostile/home"),
            (CEF_DIR_ENV, "/hostile/cef"),
            (CEF_PROFILE_DIR_ENV, "/hostile/profile"),
        ]);
        let root = AppChannel::Release.cef_root_with(&hostile)?;
        assert_eq!(root, official_cef_root()?, "release root is the passwd one");
        assert_eq!(
            root,
            AppChannel::Release.cef_root_with(env_of(&[]))?,
            "release root doesn't depend on the environment"
        );
        assert!(
            root.ends_with("Library/Application Support/conn-gpui/cef"),
            "release root: {}",
            root.display()
        );
        let profile = AppChannel::Release.profile_dir_with(&hostile)?;
        assert_eq!(profile, root.join("profile"), "release profile");
        assert!(
            !root.starts_with("/hostile") && !profile.starts_with("/hostile"),
            "release paths ignore every override"
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn app_channel_dev_honors_overrides_and_defaults() -> Result<(), WebError> {
        let dev = AppChannel::Dev;
        let default_root = PathBuf::from("/Users/dev/Library/Application Support/conn-gpui/cef");

        let home_only = env_of(&[("HOME", "/Users/dev")]);
        assert_eq!(
            dev.cef_root_with(&home_only)?,
            default_root,
            "default dev root"
        );
        assert_eq!(
            dev.profile_dir_with(&home_only)?,
            default_root.join("profile-dev"),
            "default dev profile"
        );

        let cef_dir = env_of(&[("HOME", "/Users/dev"), (CEF_DIR_ENV, "/custom/cef")]);
        assert_eq!(
            dev.cef_root_with(&cef_dir)?,
            PathBuf::from("/custom/cef"),
            "CEF dir override"
        );
        assert_eq!(
            dev.profile_dir_with(&cef_dir)?,
            PathBuf::from("/custom/cef/profile-dev"),
            "dev profile follows the CEF dir override"
        );

        let profile = env_of(&[
            ("HOME", "/Users/dev"),
            (CEF_DIR_ENV, "/custom/cef"),
            (CEF_PROFILE_DIR_ENV, "/custom/profile"),
        ]);
        assert_eq!(
            dev.profile_dir_with(&profile)?,
            PathBuf::from("/custom/profile"),
            "profile override wins"
        );
        assert_eq!(
            dev.cef_root_with(&profile)?,
            PathBuf::from("/custom/cef"),
            "root unchanged"
        );

        // Empty overrides are ignored; relative ones become absolute.
        let empty = env_of(&[
            ("HOME", "/Users/dev"),
            (CEF_DIR_ENV, ""),
            (CEF_PROFILE_DIR_ENV, ""),
        ]);
        assert_eq!(
            dev.cef_root_with(&empty)?,
            default_root,
            "empty CEF dir ignored"
        );
        assert_eq!(
            dev.profile_dir_with(&empty)?,
            default_root.join("profile-dev"),
            "empty profile ignored"
        );
        let relative = env_of(&[(CEF_DIR_ENV, "rel/cef")]);
        let root = dev.cef_root_with(&relative)?;
        assert!(
            root.is_absolute() && root.ends_with("rel/cef"),
            "relative root: {}",
            root.display()
        );

        assert!(
            dev.cef_root_with(env_of(&[])).is_err(),
            "the dev root needs HOME or an override"
        );
        Ok(())
    }

    #[test]
    fn app_channel_socket_dirs_and_build_channel() {
        let tmp = Path::new("/private/tmp/t");
        assert_eq!(
            AppChannel::Release.socket_dir_in(tmp),
            tmp.join("com.nckrtl.conn.cef-host"),
            "release socket dir"
        );
        assert_eq!(
            AppChannel::Dev.socket_dir_in(tmp),
            tmp.join("com.nckrtl.conn.cef-host.dev"),
            "dev socket dir"
        );
        assert_eq!(
            AppChannel::for_build() == AppChannel::Release,
            COMPILED_OFFICIAL_RELEASE,
            "build channel follows CONN_WEB_OFFICIAL_RELEASE"
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            AppChannel::for_build().socket_dir(),
            crate::ipc::default_socket_dir(),
            "the channel's socket dir is the one the host IPC uses"
        );
    }

    #[test]
    #[cfg(feature = "cef")]
    fn local_pins_match_the_archive_module() {
        assert_eq!(CEF_VERSION, crate::archive::CEF_VERSION, "CEF version");
        assert_eq!(CEF_DIR_ENV, crate::archive::CEF_DIR_ENV, "CEF dir env");
        assert_eq!(
            CEF_PROFILE_DIR_ENV,
            crate::archive::CEF_PROFILE_DIR_ENV,
            "CEF profile env"
        );
        assert_eq!(
            cache::FRAMEWORK_NAME,
            crate::archive::FRAMEWORK_NAME,
            "framework name"
        );
        assert_eq!(
            cache::RUNTIME_BUNDLE_NAME,
            crate::archive::RUNTIME_BUNDLE_NAME,
            "runtime bundle name"
        );
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn app_channel_for_exe_follows_the_verified_bundle() -> Result<(), WebError> {
        let tmp = tempfile::tempdir()?;
        let sha = "c".repeat(64);
        let official = write_app_bundle(
            tmp.path(),
            "Commander.app",
            "conn-app",
            Some(&official_info_plist(
                OFFICIAL_BUNDLE_ID,
                CEF_VERSION,
                &sha,
                150_000_000,
            )),
            true,
        );
        assert_eq!(
            AppChannel::for_exe_with(&official, false)?,
            AppChannel::Release
        );
        assert_eq!(
            runtime_identity_for_exe(&official, false)?,
            RuntimeIdentity::Official {
                archive_sha256: sha
            }
        );

        let marker_free = write_app_bundle(
            tmp.path(),
            "LocalRelease.app",
            "conn-app",
            Some(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.conn</string>
</dict></plist>"#,
            ),
            false,
        );
        assert_eq!(
            AppChannel::for_exe_with(&marker_free, false)?,
            AppChannel::Dev
        );
        let dev = write_app_bundle(
            tmp.path(),
            "ConnDev.app",
            "conn-app",
            Some(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.conn.dev</string>
</dict></plist>"#,
            ),
            false,
        );
        assert_eq!(AppChannel::for_exe_with(&dev, false)?, AppChannel::Dev);
        let unbundled = tmp.path().join("conn-app");
        fs::write(&unbundled, b"bin")?;
        assert_eq!(
            AppChannel::for_exe_with(&unbundled, false)?,
            AppChannel::Dev
        );
        assert_eq!(
            runtime_identity_for_exe(&unbundled, false)?,
            RuntimeIdentity::Dev
        );
        assert_eq!(AppChannel::Dev.hello_channel(), "dev");
        assert_eq!(AppChannel::Release.hello_channel(), "release");

        // Malformed official markers fail closed as Integrity, never Dev.
        let malformed = write_app_bundle(
            tmp.path(),
            "CommitOnly.app",
            "conn-app",
            Some(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.nckrtl.conn</string>
  <key>OrbitSourceCommit</key><string>0123456789abcdef0123456789abcdef01234567</string>
</dict></plist>"#,
            ),
            false,
        );
        assert!(matches!(
            AppChannel::for_exe_with(&malformed, false),
            Err(WebError::Integrity(_))
        ));
        assert!(runtime_identity_for_exe(&malformed, false).is_err());
        // An official build outside an official bundle fails closed too.
        assert!(matches!(
            AppChannel::for_exe_with(&unbundled, true),
            Err(WebError::Integrity(_))
        ));
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Staged `Commander CEF Host.app`
    // -----------------------------------------------------------------------

    /// A private staging directory `<tmp>/cef/host-staged`.
    fn private_stage_dir(tmp: &Path) -> Result<PathBuf, WebError> {
        let stage = tmp.join("cef").join(STAGED_HOST_DIR_RELEASE);
        fs::create_dir_all(&stage)?;
        set_unix_mode(&tmp.join("cef"), 0o755)?;
        set_unix_mode(&stage, 0o700)?;
        Ok(stage)
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn app_channel_staged_host_dirs() -> Result<(), WebError> {
        let env = env_of(&[("CONN_GPUI_CEF_DIR", "/custom/cef"), ("HOME", "/home/x")]);
        assert_eq!(
            AppChannel::Dev.staged_host_dir_with(&env)?,
            PathBuf::from("/custom/cef/host-staged-dev"),
            "Dev follows CONN_GPUI_CEF_DIR"
        );
        let env = env_of(&[("HOME", "/home/x")]);
        assert_eq!(
            AppChannel::Dev.staged_host_dir_with(&env)?,
            PathBuf::from("/home/x/Library/Application Support/conn-gpui/cef/host-staged-dev"),
            "Dev defaults under HOME"
        );
        let release = AppChannel::Release
            .staged_host_dir_with(env_of(&[("CONN_GPUI_CEF_DIR", "/evil"), ("HOME", "/evil")]))?;
        assert_eq!(
            release,
            official_cef_root()?.join("host-staged"),
            "Release ignores the environment"
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn a_staged_host_resolves_only_at_the_allowed_path() -> Result<(), WebError> {
        let tmp = tempfile::tempdir()?;
        let stage = private_stage_dir(tmp.path())?;
        let staged_app = stage.join(OFFICIAL_CEF_HOST_APP_NAME);
        write_host_bundle(&staged_app, &host_plist())?;
        let macos = staged_app.join("Contents/MacOS");
        for exe in [
            OFFICIAL_HOST_BIN_NAME,
            OFFICIAL_HELPER_BIN_NAME,
            OFFICIAL_RENDERER_BIN_NAME,
        ] {
            let RuntimeMode::Official(config) = resolve_runtime_mode_for_exe_in(
                &macos.join(exe),
                false,
                ZipBounds::PRODUCTION,
                Some(&stage),
            )?
            else {
                panic!("{exe} in the staged host must resolve Official mode");
            };
            assert_eq!(config.bundle, OfficialBundle::CefHost, "{exe}");
            assert_eq!(config.app_bundle_dir, staged_app, "{exe}");
        }
        // Without the allowance, or with another one, the same bundle is not the host.
        for root in [None, Some(tmp.path().join("cef/other"))] {
            assert!(
                matches!(
                    resolve_runtime_mode_for_exe_in(
                        &macos.join(OFFICIAL_HOST_BIN_NAME),
                        false,
                        ZipBounds::PRODUCTION,
                        root.as_deref(),
                    ),
                    Err(WebError::Integrity(_))
                ),
                "{root:?}"
            );
        }
        // An arbitrary copy elsewhere, or a nested spelling of the path, is refused.
        let elsewhere = tmp
            .path()
            .join("elsewhere")
            .join(OFFICIAL_CEF_HOST_APP_NAME);
        write_host_bundle(&elsewhere, &host_plist())?;
        let dotted = stage.join(".").join(OFFICIAL_CEF_HOST_APP_NAME);
        for exe in [
            elsewhere
                .join("Contents/MacOS")
                .join(OFFICIAL_HOST_BIN_NAME),
            stage
                .join("x/..")
                .join(OFFICIAL_CEF_HOST_APP_NAME)
                .join("Contents/MacOS")
                .join(OFFICIAL_HOST_BIN_NAME),
        ] {
            assert!(
                matches!(
                    resolve_runtime_mode_for_exe_in(
                        &exe,
                        false,
                        ZipBounds::PRODUCTION,
                        Some(&stage)
                    ),
                    Err(WebError::Integrity(_))
                ),
                "{}",
                exe.display()
            );
        }
        // `.` components normalize away, so this is the allowed path itself.
        assert!(
            is_staged_cef_host_bundle(&dotted, Some(&stage)),
            "a `.` component is the same path"
        );
        assert!(
            !is_staged_cef_host_bundle(&staged_app, Some(Path::new("relative/host-staged"))),
            "a relative allowance allows nothing"
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn staged_host_candidates_and_final_paths_verify_separately() -> Result<(), WebError> {
        let tmp = tempfile::tempdir()?;
        let commander_exe = write_nested_commander(tmp.path(), &host_plist())?;
        let verifier = MockVerifier::accepting();
        let pins = release_pins(&commander_exe, &verifier)?;
        let stage = private_stage_dir(tmp.path())?;

        // A candidate verifies wherever it is, but that does not make its path a host path.
        let candidate = stage.join(".stage-1-a").join(OFFICIAL_CEF_HOST_APP_NAME);
        write_host_bundle(&candidate, &host_plist())?;
        let host = verify_cef_host_candidate(&candidate, &pins, ZipBounds::PRODUCTION, &verifier)?;
        assert_eq!(
            host.host_cdhash, pins.host_cdhash,
            "pinned code directory hash"
        );
        assert!(
            resolve_runtime_mode_for_exe_in(
                &host.host_exe,
                false,
                ZipBounds::PRODUCTION,
                Some(&stage)
            )
            .is_err(),
            "a candidate is not an allowed runtime path"
        );
        // Its three binaries are checked independently: bundle, helper and renderer.
        let calls = verifier.calls.borrow().clone();
        assert!(
            calls
                .iter()
                .any(|c| c.0 == OFFICIAL_HOST_SIGNING_ID && c.1 == EntitlementPolicy::None)
                && calls
                    .iter()
                    .any(|c| c.0 == OFFICIAL_HELPER_SIGNING_ID && c.1 == EntitlementPolicy::None)
                && calls.iter().any(|c| c.0 == OFFICIAL_RENDERER_SIGNING_ID
                    && c.1 == EntitlementPolicy::AllowJitOnly),
            "every binary is verified with its own policy: {calls:?}"
        );

        // The final path verifies in full.
        let final_app = stage.join(OFFICIAL_CEF_HOST_APP_NAME);
        assert!(
            verify_staged_official_cef_host(&stage, &pins, ZipBounds::PRODUCTION, &verifier)
                .is_err(),
            "nothing staged yet"
        );
        fs::rename(&candidate, &final_app)?;
        verify_staged_official_cef_host(&stage, &pins, ZipBounds::PRODUCTION, &verifier)?;

        // A helper whose signature does not verify fails the candidate and the final path.
        let failing = MockVerifier {
            fail_identifier: Some(OFFICIAL_RENDERER_SIGNING_ID.into()),
            ..MockVerifier::accepting()
        };
        assert!(
            verify_cef_host_candidate(&final_app, &pins, ZipBounds::PRODUCTION, &failing).is_err()
        );
        assert!(
            verify_staged_official_cef_host(&stage, &pins, ZipBounds::PRODUCTION, &failing)
                .is_err()
        );
        // Wrong renderer entitlements (real parsers) fail too.
        let no_jit = FakeCodesign {
            entitlements: BTreeMap::new(),
            ..FakeCodesign::signed_as_built()
        };
        let fake_pins = CefHostPins {
            host_cdhash: "0123456789abcdef0123456789abcdef01234567".into(),
            ..pins.clone()
        };
        verify_cef_host_candidate(
            &final_app,
            &fake_pins,
            ZipBounds::PRODUCTION,
            &FakeCodesign::signed_as_built(),
        )?;
        assert!(
            verify_cef_host_candidate(&final_app, &fake_pins, ZipBounds::PRODUCTION, &no_jit)
                .is_err(),
            "a renderer without allow-jit fails"
        );

        // Tampering with the host binary changes its code directory hash.
        let host_exe = final_app
            .join("Contents/MacOS")
            .join(OFFICIAL_HOST_BIN_NAME);
        fs::write(&host_exe, b"tampered")?;
        assert!(matches!(
            verify_staged_official_cef_host(&stage, &pins, ZipBounds::PRODUCTION, &verifier),
            Err(WebError::Integrity(_))
        ));
        fs::write(&host_exe, OFFICIAL_HOST_BIN_NAME.as_bytes())?;
        verify_staged_official_cef_host(&stage, &pins, ZipBounds::PRODUCTION, &verifier)?;

        // A hardlinked helper or Info.plist fails.
        let helper = final_app
            .join("Contents/MacOS")
            .join(OFFICIAL_HELPER_BIN_NAME);
        let link = tmp.path().join("helper-link");
        fs::hard_link(&helper, &link)?;
        assert!(
            verify_staged_official_cef_host(&stage, &pins, ZipBounds::PRODUCTION, &verifier)
                .is_err()
        );
        fs::remove_file(&link)?;
        let plist = final_app.join("Contents/Info.plist");
        fs::hard_link(&plist, &link)?;
        assert!(
            verify_cef_host_candidate(&final_app, &pins, ZipBounds::PRODUCTION, &verifier).is_err()
        );
        fs::remove_file(&link)?;

        // Another source commit fails.
        let other = info_plist_with(
            OFFICIAL_CEF_HOST_BUNDLE_ID,
            Some("ffffffffffffffffffffffffffffffffffffffff"),
            CEF_VERSION,
            HOST_SHA,
            HOST_BYTES,
        );
        fs::write(&plist, other)?;
        assert!(
            verify_cef_host_candidate(&final_app, &pins, ZipBounds::PRODUCTION, &verifier).is_err()
        );
        fs::write(&plist, host_plist())?;

        // Another archive pin fails, even with the right code directory hash.
        let other_archive = CefHostPins {
            archive_sha256: "cd".repeat(32),
            ..pins.clone()
        };
        assert!(
            verify_cef_host_candidate(&final_app, &other_archive, ZipBounds::PRODUCTION, &verifier)
                .is_err()
        );

        // A staging directory that is not private fails the final path only.
        set_unix_mode(&stage, 0o755)?;
        assert!(
            verify_staged_official_cef_host(&stage, &pins, ZipBounds::PRODUCTION, &verifier)
                .is_err()
        );
        verify_cef_host_candidate(&final_app, &pins, ZipBounds::PRODUCTION, &verifier)?;
        set_unix_mode(&stage, 0o700)?;
        verify_staged_official_cef_host(&stage, &pins, ZipBounds::PRODUCTION, &verifier)?;
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "test assertions")]
    fn staging_ancestors_and_the_staging_dir_are_checked() -> Result<(), WebError> {
        let euid = effective_uid();
        let dir = |mode| DirFacts {
            is_symlink: false,
            is_dir: true,
            uid: euid,
            mode,
        };
        let path = Path::new("/x");
        // Ancestors: this user's 0o755 and 0o700 directories continue; root ends the walk.
        assert!(
            check_staging_ancestor(path, dir(0o755), euid)?,
            "0o755 ancestor"
        );
        assert!(
            check_staging_ancestor(path, dir(0o700), euid)?,
            "0o700 ancestor"
        );
        assert!(
            !check_staging_ancestor(
                path,
                DirFacts {
                    uid: 0,
                    ..dir(0o755)
                },
                euid
            )?,
            "root ends the walk"
        );
        for (label, facts) in [
            ("group-writable", dir(0o775)),
            ("other-writable", dir(0o757)),
            (
                "symlink",
                DirFacts {
                    is_symlink: true,
                    is_dir: false,
                    ..dir(0o755)
                },
            ),
            (
                "file",
                DirFacts {
                    is_dir: false,
                    ..dir(0o755)
                },
            ),
            (
                "foreign",
                DirFacts {
                    uid: euid + 1,
                    ..dir(0o755)
                },
            ),
        ] {
            assert!(
                check_staging_ancestor(path, facts, euid).is_err(),
                "{label} ancestor"
            );
        }
        // The staging directory itself must be private.
        check_staging_dir_itself(path, dir(0o700), euid)?;
        for (label, facts) in [
            ("0o755", dir(0o755)),
            ("0o750", dir(0o750)),
            ("0o701", dir(0o701)),
            (
                "symlink",
                DirFacts {
                    is_symlink: true,
                    is_dir: false,
                    ..dir(0o700)
                },
            ),
            (
                "foreign",
                DirFacts {
                    uid: euid + 1,
                    ..dir(0o700)
                },
            ),
        ] {
            assert!(
                check_staging_dir_itself(path, facts, euid).is_err(),
                "{label} staging dir"
            );
        }

        // On disk, for both the release and the development directory names.
        for name in [STAGED_HOST_DIR_RELEASE, STAGED_HOST_DIR_DEV] {
            let tmp = tempfile::tempdir()?;
            let cef = tmp.path().join("conn-gpui").join("cef");
            fs::create_dir_all(&cef)?;
            set_unix_mode(&tmp.path().join("conn-gpui"), 0o755)?;
            set_unix_mode(&cef, 0o755)?;
            let stage = cef.join(name);
            fs::create_dir(&stage)?;
            set_unix_mode(&stage, 0o700)?;
            check_staging_dir(&stage)?;
            set_unix_mode(&stage, 0o755)?;
            assert!(
                check_staging_dir(&stage).is_err(),
                "{name}: 0o755 staging dir"
            );
            set_unix_mode(&stage, 0o700)?;
            set_unix_mode(&cef, 0o775)?;
            assert!(
                check_staging_dir(&stage).is_err(),
                "{name}: group-writable ancestor"
            );
            set_unix_mode(&cef, 0o755)?;
            // A symlinked ancestor.
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(&cef, &link)?;
            assert!(
                check_staging_dir(&link.join(name)).is_err(),
                "{name}: symlinked ancestor"
            );
            // A symlink as the staging dir.
            let staged_link = cef.join(format!("{name}-link"));
            std::os::unix::fs::symlink(&stage, &staged_link)?;
            assert!(
                check_staging_dir(&staged_link).is_err(),
                "{name}: symlinked staging dir"
            );
            assert!(
                check_staging_dir(Path::new(name)).is_err(),
                "{name}: relative"
            );
        }
        Ok(())
    }
}

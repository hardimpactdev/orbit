//! Shared protocol types, constants, validation, and policy for the `macos.app_install` action.
//!
//! `macos.app_install` lets a managed macOS Orbit agent download a signed `.app` release archive
//! directly from an allowlisted HTTPS presigned object-storage URL, cryptographically verify its
//! exact byte length, SHA-256 digest, archive containment, deep Apple Developer ID code signature,
//! bundled helpers, and optional CEF runtime binding, and atomically swap the live `.app` bundle
//! with 1-version local rollback.
//!
//! All order types use `#[serde(deny_unknown_fields)]` with zero arbitrary shell or filesystem
//! path inputs, and [`AppInstallOrder`] implements a custom [`fmt::Debug`] that always redacts
//! query parameters and credentials from `download_url`.

use std::fmt;
use std::net::IpAddr;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::macos_signing::{
    ApprovedBundle, ApprovedHelper, BundleIdentity, HelperIdentity, LEGACY_STATION_HELPERS,
    SignedCefRuntimeBinding, designated_requirement_for, is_valid_apple_team_id,
    is_valid_bundle_identifier, is_valid_source_commit,
};
pub use crate::macos_signing::{TargetId, is_valid_target_id};

/// Maximum compressed `.app` ZIP archive size accepted by `macos.app_install` (1 GiB).
pub const MAX_APP_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;

/// Maximum total uncompressed size permitted across all entries extracted from one `.app` ZIP (2 GiB).
pub const MAX_APP_EXTRACTED_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Maximum number of archive entries permitted in one `.app` ZIP.
pub const MAX_APP_ARCHIVE_ENTRIES: usize = 32_768;

/// Maximum byte length of `download_url`.
pub const MAX_DOWNLOAD_URL_BYTES: usize = 4096;

/// Maximum number of entries permitted in `allowed_download_hosts`.
pub const MAX_ALLOWED_DOWNLOAD_HOSTS: usize = 16;

/// Maximum byte length of `release_version`.
pub const MAX_RELEASE_VERSION_BYTES: usize = 64;

/// Maximum end-to-end budget for one `macos.app_install` order.
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(600);

/// TCP + TLS connect timeout for direct presigned archive download.
pub const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Per-chunk read timeout for streaming archive download.
pub const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Total HTTP download timeout budget for streaming one archive.
pub const DOWNLOAD_TOTAL_TIMEOUT: Duration = Duration::from_secs(420);

/// Exact JSON field names emitted on [`AppInstallReceipt`] when `previous_commit` is present.
pub const RECEIPT_FIELDS_WITH_PREVIOUS: &[&str] = &[
    "app",
    "outcome",
    "source_commit",
    "release_version",
    "archive_sha256",
    "install_path",
    "previous_commit",
    "running_relaunch_needed",
];

/// Exact JSON field names emitted on [`AppInstallReceipt`] when `previous_commit` is omitted.
pub const RECEIPT_FIELDS_WITHOUT_PREVIOUS: &[&str] = &[
    "app",
    "outcome",
    "source_commit",
    "release_version",
    "archive_sha256",
    "install_path",
    "running_relaunch_needed",
];

/// Stable machine-readable error codes returned by `macos.app_install`.
pub mod error_code {
    /// Order JSON or static policy validation failed before touching disk or network.
    pub const VALIDATION_FAILED: &str = "validation.failed";
    /// Action arrived on a non-macOS host or a host missing required target scope prerequisites.
    pub const HOST_REFUSED: &str = "macos_app_install.host_refused";
    /// Target bundle metadata, destination path, or policy invariants were violated.
    pub const POLICY_VIOLATION: &str = "macos_app_install.policy_violation";
    /// Streaming HTTPS download failed, timed out, returned a non-2xx status, or attempted a redirect.
    pub const DOWNLOAD_FAILED: &str = "macos_app_install.download_failed";
    /// Downloaded archive byte length or SHA-256 digest did not match the order.
    pub const DOWNLOAD_MISMATCH: &str = "macos_app_install.download_mismatch";
    /// Archive structure, entry paths, symlinks, file modes, or bounds violated containment rules.
    pub const ARCHIVE_INVALID: &str = "macos_app_install.archive_invalid";
    /// Deep `codesign`, Team ID, authority chain, helper signature, or `Info.plist` verification failed.
    pub const VERIFY_FAILED: &str = "macos_app_install.verify_failed";
    /// Atomic swap into the target Applications folder, rollback restoration, or managed service
    /// restart handover failed.
    pub const SWAP_FAILED: &str = "macos_app_install.swap_failed";
    /// Persisting local install receipt state failed.
    pub const STATE_FAILED: &str = "macos_app_install.state_failed";
}

/// Closed set of approved macOS `.app` bundles installable via `macos.app_install`.
///
/// New approved apps can be added as new variants without breaking wire compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovedMacApp {
    /// Commander desktop app (`Commander.app`, `com.nckrtl.conn`). Receivers also accept the
    /// legacy `Conn GPUI.app` name during the rename transition release; see
    /// [`ApprovedMacApp::transition_legacy_app_names`].
    Commander,
    /// Conn Agent Station (`Conn Server.app`, `com.nckrtl.conn-server`).
    Station,
    /// Orbit macOS menu-bar app (`Orbit.app`, `dev.hardimpact.orbit`).
    Orbit,
    /// Orbit Remote Control and its nested helper.
    #[serde(rename = "remote-control")]
    RemoteControl,
}

impl ApprovedMacApp {
    /// All legacy built-in installable macOS apps.
    pub const ALL: &'static [Self] = &[
        Self::Commander,
        Self::Station,
        Self::Orbit,
        Self::RemoteControl,
    ];

    /// Parses a legacy built-in app from its wire slug.
    #[must_use]
    pub fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "commander" => Some(Self::Commander),
            "station" => Some(Self::Station),
            "orbit" => Some(Self::Orbit),
            "remote-control" => Some(Self::RemoteControl),
            _ => None,
        }
    }

    /// Stable lowercase identifier used for ledger rows, local state, and rollback paths.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Commander => "commander",
            Self::Station => "station",
            Self::Orbit => "orbit",
            Self::RemoteControl => "remote-control",
        }
    }

    /// Stable lowercase identifier matching `tools.package` (`manager = "orbit"`) and wire serialization.
    #[must_use]
    pub const fn id(self) -> &'static str {
        self.slug()
    }

    /// Underlying approved signing bundle metadata for this macOS app.
    #[must_use]
    pub const fn bundle(self) -> ApprovedBundle {
        match self {
            Self::Commander => ApprovedBundle::ConnGpui,
            Self::Station => ApprovedBundle::Station,
            Self::Orbit => ApprovedBundle::Orbit,
            Self::RemoteControl => ApprovedBundle::RemoteControl,
        }
    }

    /// Exact `CFBundleIdentifier` and signed CodeDirectory identifier required for this app.
    #[must_use]
    pub const fn bundle_id(self) -> &'static str {
        self.bundle().bundle_id()
    }

    /// Exact top-level `.app` directory name inside the archive and target Applications folder.
    #[must_use]
    pub const fn app_name(self) -> &'static str {
        self.bundle().bundle_name()
    }

    /// Legacy top-level `.app` names accepted for this app during the one-release
    /// `Conn GPUI.app` → `Commander.app` rename transition (empty for every other app).
    ///
    /// Installers use this to recognize and upgrade a verified managed legacy bundle; Hubs use it
    /// to accept install receipts from Technicians that still report the legacy path.
    #[must_use]
    pub const fn transition_legacy_app_names(self) -> &'static [&'static str] {
        self.bundle().transition_legacy_bundle_names()
    }

    /// Exact `CFBundleExecutable` value expected in `Contents/Info.plist`.
    #[must_use]
    pub const fn executable_name(self) -> &'static str {
        self.bundle().executable_name()
    }

    /// Bundle-relative path of the main executable (`Contents/MacOS/<CFBundleExecutable>`).
    #[must_use]
    pub const fn main_executable_path(self) -> &'static str {
        self.bundle().main_executable_path()
    }

    /// Exact `CFBundleIconFile` base name expected in `Contents/Info.plist` (without `.icns`).
    #[must_use]
    pub const fn icon_name(self) -> &'static str {
        self.bundle().icon_name()
    }

    /// Bundle-relative path of the macOS icon file (`Contents/Resources/<icon_name>.icns`).
    #[must_use]
    pub const fn icon_relative_path(self) -> &'static str {
        self.bundle().icon_relative_path()
    }

    /// Returns whether `value` from `Contents/Info.plist`'s `CFBundleIconFile` key matches this
    /// app's expected icon (accepting either `<name>` or `<name>.icns`).
    #[must_use]
    pub fn matches_icon_plist_value(self, value: &str) -> bool {
        self.bundle().matches_icon_plist_value(value)
    }

    /// Exact `Contents/Info.plist` key carrying the immutable 40-character lowercase Git commit SHA.
    #[must_use]
    pub const fn source_commit_plist_key(self) -> &'static str {
        self.bundle().source_commit_plist_key()
    }

    /// Layouts accepted at install or rollback, including older signed Station archives.
    #[must_use]
    pub const fn helper_layouts(self) -> &'static [&'static [ApprovedHelper]] {
        match self {
            Self::Station => &[LEGACY_STATION_HELPERS, &[]],
            _ => self.bundle().helper_layouts(),
        }
    }

    /// Bind an installed app and its exact helper inventory to one known identity.
    #[must_use]
    pub fn installed_identity(
        self,
        name: &str,
        id: &str,
        executable: &str,
        helpers: &[ApprovedHelper],
    ) -> Option<(&'static BundleIdentity, Vec<HelperIdentity>)> {
        let roles = self.bundle().artifact_helper_layout(helpers).ok()?;
        let identity = self.bundle().outer_identity(name, id, executable)?;
        let helpers = roles
            .iter()
            .map(|&role| identity.resolve_helper(role))
            .collect::<Option<_>>()?;
        Some((identity, helpers))
    }

    /// Selects the helper layout an extracted or installed bundle must satisfy exactly.
    ///
    /// `path_exists` reports whether a bundle-relative path is present on disk. It is probed for
    /// every nested helper `.app` directory of every layout and, independently, for every
    /// [`ApprovedBundle::optional_helpers`] executable path (Commander's outer
    /// `Contents/MacOS/conn-panel-service`). The selected layout ships a nested helper bundle exactly
    /// when one exists and ships each optional helper exactly when it exists. Apps with a single
    /// layout always use it. The caller then verifies the selected layout exactly, so a mixed bundle
    /// (flat CEF helpers plus the nested CEF host) fails as unexpected `Contents/MacOS` entries and
    /// an empty or non-regular optional helper fails its executable checks.
    #[must_use]
    pub fn select_helper_layout(
        self,
        path_exists: impl Fn(&str) -> bool,
    ) -> &'static [ApprovedHelper] {
        let layouts = self.helper_layouts();
        if let [only] = layouts {
            return only;
        }
        let ships_nested_bundle = |layout: &[ApprovedHelper]| {
            layout
                .iter()
                .any(|helper| helper.nested_bundle_path().is_some())
        };
        // A nested host selects the nested roles under either desktop name.
        // Exact path and identifier checks use the identity of the outer app.
        let nested_present = self.bundle().identities().iter().any(|identity| {
            layouts
                .iter()
                .flat_map(|layout| layout.iter())
                .filter_map(|&role| identity.resolve_helper(role)?.nested_bundle_path)
                .any(&path_exists)
        });
        let optional = self.bundle().optional_helpers();
        let optional_present: Vec<ApprovedHelper> = optional
            .iter()
            .copied()
            .filter(|helper| path_exists(helper.relative_path()))
            .collect();
        let matches_optional = |layout: &[ApprovedHelper]| {
            optional
                .iter()
                .all(|helper| layout.contains(helper) == optional_present.contains(helper))
        };
        layouts
            .iter()
            .copied()
            .find(|layout| {
                ships_nested_bundle(layout) == nested_present && matches_optional(layout)
            })
            .unwrap_or(layouts[0])
    }

    /// Whether `expected_cef_runtime` may be supplied on an [`AppInstallOrder`] for this app.
    #[must_use]
    pub const fn allows_cef_runtime(self) -> bool {
        self.bundle().requires_signed_cef_runtime()
    }

    /// Whether `restart_if_running = true` is permitted for this app.
    ///
    /// Allowed for [`Self::Station`] so a launchd-managed `conn-server` swaps onto the new bundle
    /// before older rollback copies are pruned. Always `false` for [`Self::Commander`] and
    /// [`Self::Orbit`] so active desktop sessions and menu-bar `OrbitApp` processes are never
    /// force-killed during atomic `.app` swaps.
    #[must_use]
    pub const fn allows_restart_if_running(self) -> bool {
        match self {
            Self::Station => true,
            Self::Commander | Self::Orbit | Self::RemoteControl => false,
        }
    }

    /// Strict Apple Developer ID designated requirement for the outer `.app` bundle and `team_id`.
    #[must_use]
    pub fn designated_requirement(self, team_id: &str) -> String {
        designated_requirement_for(self.bundle_id(), team_id)
    }
}

impl fmt::Display for ApprovedMacApp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.slug())
    }
}

/// Target macOS `.app` identifier for [`AppInstallOrder`] and [`AppInstallReceipt`].
///
/// Serializes identically to legacy [`ApprovedMacApp`] wire strings (`"commander"`, `"station"`,
/// `"orbit"`) and also accepts arbitrary validated [`TargetId`] strings configured in root-owned
/// `app-install.toml`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AppInstallTarget {
    /// Legacy built-in Orbit macOS app.
    Builtin(ApprovedMacApp),
    /// Generic config-driven app target declared in local `app-install.toml`.
    Custom(TargetId),
}

impl AppInstallTarget {
    /// Parses a wire app target string into either a built-in app or a validated custom [`TargetId`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let tid = TargetId::parse(text)?;
        match ApprovedMacApp::from_slug(tid.as_str()) {
            Some(builtin) => Some(Self::Builtin(builtin)),
            None => Some(Self::Custom(tid)),
        }
    }

    /// Returns the canonical wire target string / state slug.
    #[must_use]
    pub fn slug(&self) -> &str {
        match self {
            Self::Builtin(app) => app.slug(),
            Self::Custom(id) => id.as_str(),
        }
    }

    /// Returns the canonical wire target string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.slug()
    }

    /// Returns the underlying legacy [`ApprovedMacApp`] if this is a built-in app.
    #[must_use]
    pub const fn as_builtin(&self) -> Option<ApprovedMacApp> {
        match self {
            Self::Builtin(app) => Some(*app),
            Self::Custom(_) => None,
        }
    }
}

impl fmt::Display for AppInstallTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.slug())
    }
}

impl From<ApprovedMacApp> for AppInstallTarget {
    fn from(app: ApprovedMacApp) -> Self {
        Self::Builtin(app)
    }
}

impl From<TargetId> for AppInstallTarget {
    fn from(id: TargetId) -> Self {
        match ApprovedMacApp::from_slug(id.as_str()) {
            Some(builtin) => Self::Builtin(builtin),
            None => Self::Custom(id),
        }
    }
}

impl PartialEq<ApprovedMacApp> for AppInstallTarget {
    fn eq(&self, other: &ApprovedMacApp) -> bool {
        matches!(self, Self::Builtin(app) if app == other)
    }
}

impl Serialize for AppInstallTarget {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.slug())
    }
}

impl<'de> Deserialize<'de> for AppInstallTarget {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| {
            de::Error::custom(
                "expected an approved app name or valid target_id matching ^[a-z0-9][a-z0-9._-]{0,63}$",
            )
        })
    }
}

/// Destination Applications folder scope for `macos.app_install`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MacAppInstallScope {
    /// System-wide `/Applications`.
    Applications,
    /// Per-user `~/Applications` (resolved from configured `primary_user` home directory).
    UserApplications,
}

impl MacAppInstallScope {
    /// Returns the wire snake_case string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Applications => "applications",
            Self::UserApplications => "user_applications",
        }
    }
}

impl fmt::Display for MacAppInstallScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Closed outcome reported by [`AppInstallReceipt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppInstallOutcome {
    /// Verified release archive was downloaded, checked, and atomically installed.
    Installed,
    /// Exact same release commit and archive digest were already installed and verified clean.
    Unchanged,
}

impl AppInstallOutcome {
    /// Returns the wire snake_case string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Unchanged => "unchanged",
        }
    }
}

impl fmt::Display for AppInstallOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validates a 64-character strictly lowercase hexadecimal SHA-256 digest.
#[must_use]
pub fn is_valid_sha256_hex(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validates a safe release version string (`1..=64` ASCII `[A-Za-z0-9._+-]`, starting and ending
/// with an alphanumeric character and containing no `..`).
#[must_use]
pub fn is_valid_release_version(version: &str) -> bool {
    if version.is_empty() || version.len() > MAX_RELEASE_VERSION_BYTES || version.contains("..") {
        return false;
    }
    let bytes = version.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

/// Validates a public DNS hostname suitable for `allowed_download_hosts` and HTTPS URLs.
///
/// Rejects IPv4/IPv6 literals, numeric/hex IP shorthands, single-label hostnames, `localhost`,
/// and local/private DNS suffixes (`.localhost`, `.local`, `.internal`, `.home.arpa`).
#[must_use]
pub fn is_valid_public_download_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || host.ends_with('.') || host.starts_with('.') {
        return false;
    }
    if host.parse::<IpAddr>().is_ok() {
        return false;
    }
    let lower = host.to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower.ends_with(".home.arpa")
    {
        return false;
    }
    let labels: Vec<&str> = lower.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    for label in &labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return false;
        }
    }
    // Reject all-numeric TLDs (also catches shorthand/octal/decimal IPv4 encodings).
    let Some(tld) = labels.last() else {
        return false;
    };
    if tld.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    // Reject 0x... hexadecimal IPv4 label forms.
    if labels.iter().all(|l| {
        l.bytes().all(|b| b.is_ascii_digit())
            || l.strip_prefix("0x")
                .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
    }) {
        return false;
    }
    true
}

/// Parses a strict HTTPS download URL and returns its normalized lowercase hostname.
///
/// Rejects non-HTTPS schemes, userinfo (`@`), backslashes, whitespace/control chars, fragments
/// (`#`), empty/invalid ports, IP literals, localhost, and private DNS suffixes.
pub fn parse_and_validate_https_host(url: &str) -> Result<String, String> {
    if url.is_empty() || url.len() > MAX_DOWNLOAD_URL_BYTES {
        return Err(format!(
            "download_url length must be within 1..={MAX_DOWNLOAD_URL_BYTES} bytes"
        ));
    }
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("download_url must not contain whitespace or control characters".into());
    }
    if url.contains('#') {
        return Err("download_url must not contain a URL fragment".into());
    }
    if url.contains('\\') {
        return Err("download_url must not contain backslashes".into());
    }
    let Some(after_scheme) = url.strip_prefix("https://") else {
        return Err("download_url must use the https:// scheme".into());
    };
    let authority_end = after_scheme.find(['/', '?']).unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() {
        return Err("download_url is missing a host".into());
    }
    if authority.contains('@') {
        return Err("download_url must not contain embedded userinfo credentials".into());
    }
    if authority.starts_with('[') || authority.contains(']') {
        return Err("download_url must not target an IPv6 literal".into());
    }
    let host_raw = match authority.rsplit_once(':') {
        Some((host, port_str)) => {
            if port_str.is_empty()
                || port_str.starts_with('0')
                || !port_str.bytes().all(|b| b.is_ascii_digit())
                || port_str.parse::<u16>().is_err()
            {
                return Err("download_url contains an invalid TCP port".into());
            }
            host
        }
        None => authority,
    };
    let host = host_raw.to_ascii_lowercase();
    if !is_valid_public_download_host(&host) {
        return Err(
            "download_url host must be a valid public DNS hostname (IP literals and localhost/private hosts are refused)"
                .into(),
        );
    }
    Ok(host)
}

/// Redacts query parameters, fragments, and embedded userinfo credentials from a URL so presigned
/// object-storage signatures and tokens never appear in `Debug`, logs, errors, or receipts.
#[must_use]
pub fn redact_download_url(raw: &str) -> String {
    let Some((scheme, rest)) = raw.split_once("://") else {
        return "<redacted-url>".into();
    };
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return "<redacted-url>".into();
    }
    let without_fragment = rest.split('#').next().unwrap_or(rest);
    let (before_query, has_query) = match without_fragment.split_once('?') {
        Some((prefix, _)) => (prefix, true),
        None => (without_fragment, false),
    };
    let (authority, path) = match before_query.find('/') {
        Some(idx) => (&before_query[..idx], &before_query[idx..]),
        None => (before_query, ""),
    };
    if authority.is_empty() {
        return "<redacted-url>".into();
    }
    let safe_authority = match authority.rsplit_once('@') {
        Some((_, host_port)) if !host_port.is_empty() => format!("<redacted>@{host_port}"),
        Some(_) => "<redacted>".into(),
        None => authority.to_owned(),
    };
    if has_query {
        format!("{scheme}://{safe_authority}{path}?<redacted>")
    } else {
        format!("{scheme}://{safe_authority}{path}")
    }
}

/// Server-approved sealed order payload for [`crate::action::MACOS_APP_INSTALL`].
///
/// Rejects unknown fields so callers cannot inject arbitrary paths, launchd labels, helper
/// allowlists, shell commands, or flags — all local install policy lives exclusively in
/// root-owned `app-install.toml` on the target Mac.
/// Implements a custom [`fmt::Debug`] that always redacts `download_url` query parameters and
/// credentials.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppInstallOrder {
    /// Target macOS `.app` identifier (built-in or configured in `app-install.toml`).
    #[serde(alias = "target_id")]
    pub app: AppInstallTarget,
    /// Immutable 40-character lowercase Git commit SHA of the signed release.
    pub source_commit: String,
    /// Strict safe release version string matching `CFBundleShortVersionString`.
    pub release_version: String,
    /// Presigned HTTPS download URL for the signed `.app` ZIP archive (never logged or echoed).
    pub download_url: String,
    /// Exact allowlist of permitted public DNS download hosts for `download_url`.
    pub allowed_download_hosts: Vec<String>,
    /// Exact lowercase 64-character hex SHA-256 digest of the signed `.app` ZIP archive.
    pub expected_archive_sha256: String,
    /// Exact byte length of the signed `.app` ZIP archive (`1..=MAX_APP_ARCHIVE_BYTES`).
    pub expected_archive_bytes: u64,
    /// Expected `CFBundleIdentifier` and signed CodeDirectory identifier.
    pub expected_bundle_id: String,
    /// Expected Apple Developer TeamIdentifier (`[A-Z0-9]{10}`).
    pub expected_team_id: String,
    /// Optional pinned signed CEF runtime metadata verified against `Contents/Info.plist`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_cef_runtime: Option<SignedCefRuntimeBinding>,
    /// Target Applications folder (`/Applications` or `~/Applications`).
    pub install_scope: MacAppInstallScope,
    /// Whether to restart a managed service if currently running (gated strictly by local
    /// `app-install.toml` policy or legacy built-in app rules).
    #[serde(default)]
    pub restart_if_running: bool,
}

impl fmt::Debug for AppInstallOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppInstallOrder")
            .field("app", &self.app)
            .field("source_commit", &self.source_commit)
            .field("release_version", &self.release_version)
            .field("download_url", &self.redacted_download_url())
            .field("allowed_download_hosts", &self.allowed_download_hosts)
            .field("expected_archive_sha256", &self.expected_archive_sha256)
            .field("expected_archive_bytes", &self.expected_archive_bytes)
            .field("expected_bundle_id", &self.expected_bundle_id)
            .field("expected_team_id", &self.expected_team_id)
            .field("expected_cef_runtime", &self.expected_cef_runtime)
            .field("install_scope", &self.install_scope)
            .field("restart_if_running", &self.restart_if_running)
            .finish()
    }
}

impl AppInstallOrder {
    /// Returns a redacted representation of `download_url` safe for logs and diagnostics.
    #[must_use]
    pub fn redacted_download_url(&self) -> String {
        redact_download_url(&self.download_url)
    }

    /// Validates all static fail-closed policy invariants before touching disk or network.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic (never containing `download_url` query params or
    /// credentials) when any field violates the sealed install policy.
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_source_commit(&self.source_commit) {
            return Err(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            );
        }
        if !is_valid_release_version(&self.release_version) {
            return Err(
                "release_version must be 1..=64 safe ASCII version characters ([A-Za-z0-9._+-], no '..')"
                    .into(),
            );
        }
        if !is_valid_sha256_hex(&self.expected_archive_sha256) {
            return Err(
                "expected_archive_sha256 must be a 64-character lowercase hexadecimal SHA-256 digest"
                    .into(),
            );
        }
        if self.expected_archive_bytes == 0 || self.expected_archive_bytes > MAX_APP_ARCHIVE_BYTES {
            return Err(format!(
                "expected_archive_bytes {} must be within 1..={MAX_APP_ARCHIVE_BYTES}",
                self.expected_archive_bytes
            ));
        }
        match &self.app {
            AppInstallTarget::Builtin(app) => {
                if !app.bundle().accepts_bundle_id(&self.expected_bundle_id) {
                    return Err(format!(
                        "expected_bundle_id does not match approved app {app:?}"
                    ));
                }
                if self.restart_if_running && !app.allows_restart_if_running() {
                    return Err(format!(
                        "restart_if_running must be false for approved app {app:?}"
                    ));
                }
                if let Some(cef) = &self.expected_cef_runtime {
                    if !app.allows_cef_runtime() {
                        return Err(format!(
                            "expected_cef_runtime is not permitted for approved app {app:?}"
                        ));
                    }
                    cef.validate()?;
                }
            }
            AppInstallTarget::Custom(_) => {
                if !is_valid_bundle_identifier(&self.expected_bundle_id) {
                    return Err(format!(
                        "expected_bundle_id {:?} is not a valid reverse-DNS bundle identifier",
                        self.expected_bundle_id
                    ));
                }
                if let Some(cef) = &self.expected_cef_runtime {
                    cef.validate()?;
                }
            }
        }
        if !is_valid_apple_team_id(&self.expected_team_id) {
            return Err(format!(
                "expected_team_id {:?} must be a 10-character uppercase alphanumeric Apple Team ID",
                self.expected_team_id
            ));
        }
        if self.allowed_download_hosts.is_empty()
            || self.allowed_download_hosts.len() > MAX_ALLOWED_DOWNLOAD_HOSTS
        {
            return Err(format!(
                "allowed_download_hosts must contain 1..={MAX_ALLOWED_DOWNLOAD_HOSTS} hosts"
            ));
        }
        for allowed in &self.allowed_download_hosts {
            if !is_valid_public_download_host(allowed) {
                return Err(format!(
                    "allowed_download_hosts entry {allowed:?} is not a valid public DNS hostname"
                ));
            }
        }
        let host = parse_and_validate_https_host(&self.download_url)?;
        let host_allowed = self
            .allowed_download_hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&host));
        if !host_allowed {
            return Err(format!(
                "download_url host {host:?} is not in allowed_download_hosts"
            ));
        }
        Ok(())
    }
}

/// Sanitized typed receipt returned by [`crate::action::MACOS_APP_INSTALL`].
///
/// Never carries download URLs, presigned tokens, credentials, or raw tool output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppInstallReceipt {
    /// Target macOS app that was installed or verified unchanged.
    pub app: AppInstallTarget,
    /// Closed install outcome (`"installed"` or `"unchanged"`).
    pub outcome: AppInstallOutcome,
    /// Verified 40-character lowercase Git commit SHA installed on disk.
    pub source_commit: String,
    /// Verified release version string installed on disk.
    pub release_version: String,
    /// Verified lowercase 64-hex SHA-256 digest of the installed release archive.
    pub archive_sha256: String,
    /// Canonical destination `.app` bundle path on the macOS host.
    pub install_path: String,
    /// Previously installed commit SHA recorded before this install, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_commit: Option<String>,
    /// True when the app is still running on a previous binary and requires a relaunch to pick up
    /// the new bundle (`false` when not running or when a managed service was restarted cleanly).
    pub running_relaunch_needed: bool,
}

impl AppInstallReceipt {
    /// Verifies this receipt matches the Hub-approved [`AppInstallOrder`] and static policy.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when any receipt field disagrees with `order` or
    /// violates static sanitization/path bounds.
    pub fn validate_against(&self, order: &AppInstallOrder) -> Result<(), String> {
        if self.app != order.app {
            return Err(format!(
                "receipt app {:?} does not match order app {:?}",
                self.app, order.app
            ));
        }
        if self.source_commit != order.source_commit {
            return Err("receipt source_commit does not match order".into());
        }
        if self.release_version != order.release_version {
            return Err("receipt release_version does not match order".into());
        }
        if self.archive_sha256 != order.expected_archive_sha256 {
            return Err("receipt archive_sha256 does not match order".into());
        }
        if let Some(prev) = &self.previous_commit
            && !is_valid_source_commit(prev)
        {
            return Err("receipt previous_commit must be a 40-char lowercase Git SHA".into());
        }
        let path_valid = match &order.app {
            AppInstallTarget::Builtin(app) => {
                let mut accepted_names = app
                    .bundle()
                    .identities()
                    .iter()
                    .filter(|identity| identity.bundle_id() == order.expected_bundle_id)
                    .flat_map(|identity| identity.names().iter().copied());
                let path_ok = |name: &str| {
                    let expected_suffix = format!("/Applications/{name}");
                    match order.install_scope {
                        MacAppInstallScope::Applications => self.install_path == expected_suffix,
                        MacAppInstallScope::UserApplications => {
                            self.install_path.starts_with('/')
                                && self.install_path.ends_with(&expected_suffix)
                                && !self.install_path.contains("..")
                        }
                    }
                };
                accepted_names.any(path_ok)
            }
            AppInstallTarget::Custom(_) => {
                let valid_app_dir = |name: &str| {
                    !name.is_empty()
                        && name.ends_with(".app")
                        && !name.contains('/')
                        && !name.contains('\\')
                        && !name.contains("..")
                        && !name.bytes().any(|b| b <= 0x1f || b == 0x7f)
                };
                match order.install_scope {
                    MacAppInstallScope::Applications => self
                        .install_path
                        .strip_prefix("/Applications/")
                        .is_some_and(valid_app_dir),
                    MacAppInstallScope::UserApplications => {
                        self.install_path.starts_with('/')
                            && !self.install_path.contains("..")
                            && self.install_path.rsplit_once("/Applications/").is_some_and(
                                |(prefix, name)| !prefix.is_empty() && valid_app_dir(name),
                            )
                    }
                }
            }
        };
        if !path_valid {
            return Err(format!(
                "receipt install_path is invalid for {:?} scope and the ordered identity",
                order.install_scope
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::*;
    use crate::macos_signing::{CEF_PLATFORM, CEF_VERSION, MIN_CEF_SIGNED_ZIP_BYTES, Sha256Hex};

    const SAMPLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const PREV_COMMIT: &str = "fedcba9876543210fedcba9876543210fedcba98";
    const SAMPLE_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SAMPLE_CEF_SHA: &str = "11223344556677889900aabbccddeeff00112233445566778899aabbccddeeff";
    const SECRET_SIG: &str = "SUPER_SECRET_PRESIGNED_SIGNATURE_VALUE_999";

    fn sample_order() -> AppInstallOrder {
        AppInstallOrder {
            app: ApprovedMacApp::Commander.into(),
            source_commit: SAMPLE_COMMIT.into(),
            release_version: "0.4.2-main.12".into(),
            download_url: format!(
                "https://orbit-releases.eu-central.upcloudobjects.com/commander/Conn-GPUI.zip?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Signature={SECRET_SIG}"
            ),
            allowed_download_hosts: vec!["orbit-releases.eu-central.upcloudobjects.com".into()],
            expected_archive_sha256: SAMPLE_SHA.into(),
            expected_archive_bytes: 42_000_000,
            expected_bundle_id: "com.nckrtl.conn".into(),
            expected_team_id: "TEAMID1234".into(),
            expected_cef_runtime: Some(
                SignedCefRuntimeBinding::new(
                    CEF_VERSION,
                    CEF_PLATFORM,
                    Sha256Hex::parse(SAMPLE_CEF_SHA).expect("cef sha"),
                    MIN_CEF_SIGNED_ZIP_BYTES,
                )
                .expect("cef binding"),
            ),
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: false,
        }
    }

    #[test]
    fn valid_order_round_trips_and_validates() {
        let order = sample_order();
        order.validate().expect("valid order");

        let wire = serde_json::to_value(&order).expect("serialize");
        assert_eq!(wire["app"], json!("commander"));
        assert_eq!(wire["install_scope"], json!("applications"));
        assert_eq!(wire["restart_if_running"], json!(false));

        let decoded: AppInstallOrder = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(decoded, order);
        decoded.validate().expect("decoded order valid");
    }

    #[test]
    fn debug_and_redaction_never_expose_presigned_query_or_credentials() {
        let order = sample_order();
        let debug_str = format!("{order:?}");
        assert!(
            !debug_str.contains(SECRET_SIG),
            "Debug must never expose presigned signature: {debug_str}"
        );
        assert!(
            !debug_str.contains("X-Amz-Signature"),
            "Debug must never expose query parameter names: {debug_str}"
        );
        assert!(
            debug_str.contains("https://orbit-releases.eu-central.upcloudobjects.com/commander/Conn-GPUI.zip?<redacted>"),
            "Debug must show redacted URL: {debug_str}"
        );

        assert_eq!(
            redact_download_url("https://user:supersecret@example.com/a/b.zip?token=xyz#frag"),
            "https://<redacted>@example.com/a/b.zip?<redacted>"
        );
        assert_eq!(
            redact_download_url("https://example.com/a/b.zip"),
            "https://example.com/a/b.zip"
        );
        assert_eq!(redact_download_url("not a url"), "<redacted-url>");
    }

    #[test]
    fn rejects_unknown_fields_and_invalid_policy_inputs() {
        let base_wire = serde_json::to_value(sample_order()).expect("serialize");

        for extra_key in ["shell", "install_dir", "script", "extra"] {
            let mut wire = base_wire.clone();
            wire[extra_key] = json!("injected");
            assert!(
                serde_json::from_value::<AppInstallOrder>(wire).is_err(),
                "unknown field {extra_key} must be rejected"
            );
        }

        // Invalid target_id values rejected at deserialization.
        for bad_target in ["", "../evil", "UPPER", "a..b", "-bad", "has space"] {
            let mut bad_app = base_wire.clone();
            bad_app["app"] = json!(bad_target);
            assert!(
                serde_json::from_value::<AppInstallOrder>(bad_app).is_err(),
                "invalid target_id {bad_target:?} must be rejected"
            );
        }

        // Uppercase or short commit rejected.
        let mut bad_commit = sample_order();
        bad_commit.source_commit = SAMPLE_COMMIT.to_ascii_uppercase();
        assert!(bad_commit.validate().is_err());
        bad_commit.source_commit = "0123456".into();
        assert!(bad_commit.validate().is_err());

        // Bad release_version rejected.
        for bad_ver in ["", "../1.0", "1.0;rm", "1.0 2.0", "-1.0", "1.0-", "1..0"] {
            let mut order = sample_order();
            order.release_version = bad_ver.into();
            assert!(
                order.validate().is_err(),
                "bad release_version {bad_ver:?} must fail"
            );
        }

        // Uppercase or short SHA-256 rejected.
        let mut bad_sha = sample_order();
        bad_sha.expected_archive_sha256 = SAMPLE_SHA.to_ascii_uppercase();
        assert!(bad_sha.validate().is_err());
        bad_sha.expected_archive_sha256 = "abcd".into();
        assert!(bad_sha.validate().is_err());

        // Zero or oversized archive bytes rejected.
        let mut bad_bytes = sample_order();
        bad_bytes.expected_archive_bytes = 0;
        assert!(bad_bytes.validate().is_err());
        bad_bytes.expected_archive_bytes = MAX_APP_ARCHIVE_BYTES + 1;
        assert!(bad_bytes.validate().is_err());

        // Mismatched bundle_id or team_id rejected.
        let mut bad_bundle = sample_order();
        bad_bundle.expected_bundle_id = "com.evil.app".into();
        assert!(bad_bundle.validate().is_err());

        let mut bad_team = sample_order();
        bad_team.expected_team_id = "bad-team".into();
        assert!(bad_team.validate().is_err());

        // Commander must never allow restart_if_running = true.
        let mut bad_restart = sample_order();
        bad_restart.restart_if_running = true;
        assert!(bad_restart.validate().is_err());
    }

    #[test]
    fn rejects_non_https_private_ip_localhost_and_unlisted_download_urls() {
        let bad_urls = [
            "http://orbit-releases.eu-central.upcloudobjects.com/app.zip",
            "file:///tmp/app.zip",
            "https://127.0.0.1/app.zip",
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.1/app.zip",
            "https://[::1]/app.zip",
            "https://localhost/app.zip",
            "https://sub.localhost/app.zip",
            "https://workstation.local/app.zip",
            "https://service.internal/app.zip",
            "https://user:pass@orbit-releases.eu-central.upcloudobjects.com/app.zip",
            "https://orbit-releases.eu-central.upcloudobjects.com/app.zip#frag",
            "https://orbit-releases.eu-central.upcloudobjects.com\\evil.com/app.zip",
            "https://orbit-releases.eu-central.upcloudobjects.com:0/app.zip",
            "https://evil.example.com/app.zip",
        ];

        for url in bad_urls {
            let mut order = sample_order();
            order.download_url = url.into();
            assert!(order.validate().is_err(), "URL {url:?} must be rejected");
        }

        // Empty or private allowlist entries rejected.
        let mut empty_allow = sample_order();
        empty_allow.allowed_download_hosts.clear();
        assert!(empty_allow.validate().is_err());

        for bad_host in [
            "127.0.0.1",
            "localhost",
            "workstation.local",
            "*.example.com",
            "singlelabel",
        ] {
            let mut order = sample_order();
            order.allowed_download_hosts = vec![bad_host.into()];
            assert!(
                order.validate().is_err(),
                "allowlist host {bad_host:?} must be rejected"
            );
        }
    }

    #[test]
    fn receipt_round_trips_validates_and_carries_no_urls_or_secrets() {
        let order = sample_order();
        let receipt = AppInstallReceipt {
            app: ApprovedMacApp::Commander.into(),
            outcome: AppInstallOutcome::Installed,
            source_commit: SAMPLE_COMMIT.into(),
            release_version: "0.4.2-main.12".into(),
            archive_sha256: SAMPLE_SHA.into(),
            install_path: "/Applications/Commander.app".into(),
            previous_commit: Some(PREV_COMMIT.into()),
            running_relaunch_needed: true,
        };
        receipt.validate_against(&order).expect("valid receipt");

        // Transition: a Technician that still installs the legacy name reports a valid receipt.
        let legacy_receipt = AppInstallReceipt {
            install_path: "/Applications/Conn GPUI.app".into(),
            ..receipt.clone()
        };
        legacy_receipt
            .validate_against(&order)
            .expect("legacy Conn GPUI.app receipt accepted during rename transition");

        let conn_order = AppInstallOrder {
            expected_bundle_id: "dev.hardimpact.conn".into(),
            ..order.clone()
        };
        conn_order.validate().unwrap();
        let conn = AppInstallReceipt {
            install_path: "/Applications/Conn.app".into(),
            ..receipt.clone()
        };
        conn.validate_against(&conn_order).unwrap();
        assert!(receipt.validate_against(&conn_order).is_err());
        assert!(legacy_receipt.validate_against(&conn_order).is_err());
        assert!(conn.validate_against(&order).is_err());

        let wire = serde_json::to_value(&receipt).expect("serialize");
        let keys: BTreeSet<&str> = wire
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, RECEIPT_FIELDS_WITH_PREVIOUS.iter().copied().collect());
        assert_eq!(wire["outcome"], json!("installed"));
        let serialized_text = serde_json::to_string(&receipt).expect("json");
        assert!(!serialized_text.contains("https://"));
        assert!(!serialized_text.contains(SECRET_SIG));

        let decoded: AppInstallReceipt = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(decoded, receipt);

        // Receipt without previous_commit omits the optional key.
        let unchanged = AppInstallReceipt {
            outcome: AppInstallOutcome::Unchanged,
            previous_commit: None,
            running_relaunch_needed: false,
            ..receipt.clone()
        };
        unchanged.validate_against(&order).expect("valid unchanged");
        let wire2 = serde_json::to_value(&unchanged).expect("serialize");
        let keys2: BTreeSet<&str> = wire2
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys2,
            RECEIPT_FIELDS_WITHOUT_PREVIOUS.iter().copied().collect()
        );

        // Mismatched receipt fields fail validation.
        let mut wrong_path = receipt;
        wrong_path.install_path = "/tmp/Commander.app".into();
        assert!(wrong_path.validate_against(&order).is_err());
        for bad in [
            "/tmp/Conn GPUI.app",
            "/Applications/Commander Dev.app",
            "/Applications/Conn.app",
        ] {
            let mut bad_receipt = wrong_path.clone();
            bad_receipt.install_path = bad.into();
            assert!(bad_receipt.validate_against(&order).is_err(), "{bad}");
        }
    }

    #[test]
    fn approved_commander_metadata_matches_signing_policy() {
        let app = ApprovedMacApp::Commander;
        assert_eq!(app.slug(), "commander");
        assert_eq!(app.id(), "commander");
        assert_eq!(app.bundle(), ApprovedBundle::ConnGpui);
        assert_eq!(app.bundle_id(), "com.nckrtl.conn");
        assert_eq!(app.app_name(), "Commander.app");
        assert_eq!(app.transition_legacy_app_names(), &["Conn GPUI.app"]);
        assert_eq!(app.executable_name(), "conn-app");
        assert_eq!(app.main_executable_path(), "Contents/MacOS/conn-app");
        assert_eq!(app.icon_name(), "Conn");
        assert_eq!(app.icon_relative_path(), "Contents/Resources/Conn.icns");
        assert!(app.matches_icon_plist_value("Conn"));
        assert!(app.matches_icon_plist_value("Conn.icns"));
        assert!(!app.matches_icon_plist_value("AppIcon"));
        assert_eq!(app.source_commit_plist_key(), "OrbitSourceCommit");
        assert_eq!(app.helper_layouts().len(), 4);
        const HOST: &str = "Contents/Helpers/Commander CEF Host.app";
        const PANEL: &str = "Contents/MacOS/conn-panel-service";
        assert_eq!(
            app.select_helper_layout(|_| false),
            crate::macos_signing::COMMANDER_FLAT_CEF_HELPERS
        );
        assert_eq!(
            app.select_helper_layout(|path| path == PANEL),
            crate::macos_signing::COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS
        );
        assert_eq!(
            app.select_helper_layout(|path| path == HOST),
            crate::macos_signing::COMMANDER_NESTED_CEF_HOST_HELPERS
        );
        assert_eq!(
            app.select_helper_layout(|path| path == HOST || path == PANEL),
            crate::macos_signing::COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS
        );
        assert_eq!(
            app.select_helper_layout(
                |path| path == "Contents/Helpers/Conn CEF Host.app" || path == PANEL
            ),
            crate::macos_signing::COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS
        );
        // A misplaced panel service inside the nested host is not the outer optional helper.
        assert_eq!(
            app.select_helper_layout(|path| path == HOST
                || path
                    == "Contents/Helpers/Commander CEF Host.app/Contents/MacOS/conn-panel-service"),
            crate::macos_signing::COMMANDER_NESTED_CEF_HOST_HELPERS
        );
        // Mixed flat + nested selects the nested layout; exact inventory verification then
        // rejects the stray flat CEF helpers.
        assert_eq!(
            app.select_helper_layout(|path| path == HOST
                || path == "Contents/MacOS/conn-cef-helper"
                || path == "Contents/MacOS/conn-cef-renderer"),
            crate::macos_signing::COMMANDER_NESTED_CEF_HOST_HELPERS
        );
        assert_eq!(
            app.select_helper_layout(|path| path == "Contents/Helpers/Factory Portal.app"),
            crate::macos_signing::COMMANDER_FLAT_CEF_HELPERS
        );
        assert!(app.allows_cef_runtime());
        assert!(!app.allows_restart_if_running());
    }

    #[test]
    fn approved_station_metadata_matches_signing_policy() {
        let app = ApprovedMacApp::Station;
        assert_eq!(app.slug(), "station");
        assert_eq!(app.id(), "station");
        assert_eq!(app.bundle(), ApprovedBundle::Station);
        assert_eq!(app.bundle_id(), "com.nckrtl.conn-server");
        assert_eq!(app.app_name(), "Conn Server.app");
        assert!(app.transition_legacy_app_names().is_empty());
        assert_eq!(app.executable_name(), "conn-server");
        assert_eq!(app.main_executable_path(), "Contents/MacOS/conn-server");
        assert_eq!(app.icon_name(), "AppIcon");
        assert_eq!(app.icon_relative_path(), "Contents/Resources/AppIcon.icns");
        assert!(app.matches_icon_plist_value("AppIcon"));
        assert!(app.matches_icon_plist_value("AppIcon.icns"));
        assert!(!app.matches_icon_plist_value("Conn"));
        assert_eq!(app.source_commit_plist_key(), "ConnServerCommit");
        assert_eq!(
            app.helper_layouts(),
            &[&[ApprovedHelper::FactoryPortal][..], &[]]
        );
        assert_eq!(
            app.select_helper_layout(|path| path == "Contents/Helpers/Factory Portal.app"),
            &[ApprovedHelper::FactoryPortal]
        );
        assert!(app.select_helper_layout(|_| false).is_empty());
        let legacy: Vec<ApprovedHelper> = serde_json::from_str(r#"["factory_portal"]"#).unwrap();
        let (_, inventory) = app
            .installed_identity(
                app.app_name(),
                app.bundle_id(),
                app.executable_name(),
                &legacy,
            )
            .unwrap();
        assert_eq!(inventory[0].identifier, "com.nckrtl.conn-screen");
        assert!(app.bundle().helper_layout(&legacy).is_err());
        assert!(
            app.installed_identity(
                app.app_name(),
                app.bundle_id(),
                app.executable_name(),
                &[legacy[0], legacy[0]]
            )
            .is_none()
        );
        assert!(!app.allows_cef_runtime());
        assert!(app.allows_restart_if_running());
    }

    #[test]
    fn approved_orbit_metadata_and_order_validation_match_signing_policy() {
        let app = ApprovedMacApp::Orbit;
        assert_eq!(app.slug(), "orbit");
        assert_eq!(app.id(), "orbit");
        assert_eq!(app.bundle(), ApprovedBundle::Orbit);
        assert_eq!(app.bundle_id(), "dev.hardimpact.orbit");
        assert_eq!(app.app_name(), "Orbit.app");
        assert_eq!(app.executable_name(), "OrbitApp");
        assert_eq!(app.main_executable_path(), "Contents/MacOS/OrbitApp");
        assert_eq!(app.icon_name(), "Orbit");
        assert_eq!(app.icon_relative_path(), "Contents/Resources/Orbit.icns");
        assert!(app.matches_icon_plist_value("Orbit"));
        assert!(app.matches_icon_plist_value("Orbit.icns"));
        assert!(!app.matches_icon_plist_value("AppIcon"));
        assert_eq!(app.source_commit_plist_key(), "OrbitAppCommit");
        assert!(app.select_helper_layout(|_| true).is_empty());
        assert!(!app.allows_cef_runtime());
        assert!(!app.allows_restart_if_running());

        let orbit_order = AppInstallOrder {
            app: ApprovedMacApp::Orbit.into(),
            source_commit: SAMPLE_COMMIT.into(),
            release_version: "0.1.0".into(),
            download_url: format!(
                "https://orbit-releases.eu-central.upcloudobjects.com/macos/orbit/{SAMPLE_COMMIT}/orbit-macos-arm64.zip?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Signature={SECRET_SIG}"
            ),
            allowed_download_hosts: vec!["orbit-releases.eu-central.upcloudobjects.com".into()],
            expected_archive_sha256: SAMPLE_SHA.into(),
            expected_archive_bytes: 3_500_000,
            expected_bundle_id: "dev.hardimpact.orbit".into(),
            expected_team_id: "TEAMID1234".into(),
            expected_cef_runtime: None,
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: false,
        };
        orbit_order.validate().expect("valid orbit install order");
        assert_eq!(
            serde_json::to_value(ApprovedMacApp::Orbit).unwrap(),
            serde_json::json!("orbit")
        );

        let mut with_restart = orbit_order.clone();
        with_restart.restart_if_running = true;
        assert!(with_restart.validate().is_err());

        let mut with_cef = orbit_order.clone();
        with_cef.expected_cef_runtime = sample_order().expected_cef_runtime;
        assert!(with_cef.validate().is_err());
    }

    #[test]
    fn valid_station_order_and_receipt_round_trip_and_allow_restart_while_rejecting_cef() {
        let station_order = AppInstallOrder {
            app: ApprovedMacApp::Station.into(),
            source_commit: SAMPLE_COMMIT.into(),
            release_version: "0.8.1".into(),
            download_url: format!(
                "https://orbit-releases.eu-central.upcloudobjects.com/macos/station/{SAMPLE_COMMIT}/conn-station-macos-arm64.zip?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Signature={SECRET_SIG}"
            ),
            allowed_download_hosts: vec!["orbit-releases.eu-central.upcloudobjects.com".into()],
            expected_archive_sha256: SAMPLE_SHA.into(),
            expected_archive_bytes: 18_500_000,
            expected_bundle_id: "com.nckrtl.conn-server".into(),
            expected_team_id: "TEAMID1234".into(),
            expected_cef_runtime: None,
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: false,
        };
        station_order.validate().expect("valid station order");

        let wire = serde_json::to_value(&station_order).expect("serialize");
        assert_eq!(wire["app"], json!("station"));
        assert!(wire.get("expected_cef_runtime").is_none());
        let decoded: AppInstallOrder = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(decoded, station_order);
        decoded.validate().expect("decoded station order valid");

        // UserApplications scope is also valid for Station.
        let mut user_scope_order = station_order.clone();
        user_scope_order.install_scope = MacAppInstallScope::UserApplications;
        user_scope_order
            .validate()
            .expect("station user_applications scope valid");

        // Station must reject expected_cef_runtime.
        let mut with_cef = station_order.clone();
        with_cef.expected_cef_runtime = sample_order().expected_cef_runtime;
        assert!(
            with_cef.validate().is_err(),
            "Station must reject expected_cef_runtime"
        );

        // Station must reject Commander bundle ID.
        let mut wrong_bundle = station_order.clone();
        wrong_bundle.expected_bundle_id = "com.nckrtl.conn".into();
        assert!(wrong_bundle.validate().is_err());

        // Station allows restart_if_running = true so launchd-managed services swap cleanly.
        let mut with_restart = station_order.clone();
        with_restart.restart_if_running = true;
        with_restart
            .validate()
            .expect("Station must allow restart_if_running = true");

        // Valid Station receipt matches /Applications/Conn Server.app and rejects Commander path.
        let receipt = AppInstallReceipt {
            app: ApprovedMacApp::Station.into(),
            outcome: AppInstallOutcome::Installed,
            source_commit: SAMPLE_COMMIT.into(),
            release_version: "0.8.1".into(),
            archive_sha256: SAMPLE_SHA.into(),
            install_path: "/Applications/Conn Server.app".into(),
            previous_commit: Some(PREV_COMMIT.into()),
            running_relaunch_needed: true,
        };
        receipt
            .validate_against(&station_order)
            .expect("valid station receipt");

        for commander_path in ["/Applications/Commander.app", "/Applications/Conn GPUI.app"] {
            let mut wrong_path = receipt.clone();
            wrong_path.install_path = commander_path.into();
            assert!(wrong_path.validate_against(&station_order).is_err());
        }

        let user_receipt = AppInstallReceipt {
            install_path: "/Users/operator/Applications/Conn Server.app".into(),
            ..receipt
        };
        user_receipt
            .validate_against(&user_scope_order)
            .expect("valid user_applications station receipt");
    }

    #[test]
    fn custom_target_id_app_install_order_and_receipt_round_trip() {
        let custom_id = TargetId::parse("acme-app").expect("valid target_id");
        let order = AppInstallOrder {
            app: AppInstallTarget::Custom(custom_id),
            source_commit: SAMPLE_COMMIT.into(),
            release_version: "1.2.0".into(),
            download_url: "https://releases.example.com/macos/acme-app/acme.zip?sig=secret".into(),
            allowed_download_hosts: vec!["releases.example.com".into()],
            expected_archive_sha256: SAMPLE_SHA.into(),
            expected_archive_bytes: 12_345_678,
            expected_bundle_id: "com.example.acme".into(),
            expected_team_id: "TEAM123456".into(),
            expected_cef_runtime: None,
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: true,
        };
        order.validate().expect("custom target order valid");

        let wire = serde_json::to_value(&order).expect("serialize");
        assert_eq!(wire["app"], json!("acme-app"));
        let decoded: AppInstallOrder = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(decoded, order);

        // target_id alias also accepted on wire.
        let mut aliased = serde_json::to_value(&order).expect("serialize");
        let app_val = aliased.as_object_mut().expect("obj").remove("app").unwrap();
        aliased["target_id"] = app_val;
        let decoded_alias: AppInstallOrder =
            serde_json::from_value(aliased).expect("deserialize alias");
        assert_eq!(decoded_alias, order);

        let receipt = AppInstallReceipt {
            app: order.app.clone(),
            outcome: AppInstallOutcome::Installed,
            source_commit: SAMPLE_COMMIT.into(),
            release_version: "1.2.0".into(),
            archive_sha256: SAMPLE_SHA.into(),
            install_path: "/Applications/Acme.app".into(),
            previous_commit: None,
            running_relaunch_needed: false,
        };
        receipt
            .validate_against(&order)
            .expect("custom app receipt valid");

        let mut bad_path = receipt;
        bad_path.install_path = "/tmp/Acme.app".into();
        assert!(bad_path.validate_against(&order).is_err());
    }
}

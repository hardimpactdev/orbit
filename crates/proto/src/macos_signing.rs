//! Shared protocol types, constants, and policy for the `macos.app_sign` action.
//!
//! Supports three closed release signing target families on a configured signing Mac over the
//! shared JetStream object channels:
//!
//! 1. **macOS `.app` bundles** ([`AppSignOrder`] -> [`AppSignReceipt`]): an unsigned `.app` ZIP
//!    naming a closed [`ApprovedBundle`], its exact [`ApprovedHelper`] set, input digest/size,
//!    release metadata, and out-bucket key.
//! 2. **Standalone arm64 executables** ([`BinarySignOrder`] -> [`BinarySignReceipt`]): a bounded
//!    single-file `tar.gz` naming a closed [`ApprovedBinary`] (Darwin Agent `orbit-agent`),
//!    its expected signing identifier, immutable source commit SHA, input digest/size, and
//!    out-bucket key (no invented `Info.plist`).
//! 3. **Standalone Chromium (CEF) runtime frameworks** ([`ChromiumSignOrder`] ->
//!    [`ChromiumSignReceipt`]): the pinned upstream CEF `macosarm64_minimal.tar.bz2` staged by
//!    the Hub, signed via the embedded trusted `conn/apps/gpui/scripts/mini_sign_chromium_runtime.py`
//!    (`python3 -I` via root-owned `/Library/Developer/CommandLineTools/usr/bin/python3` 3.9.6
//!    with `--cef-archive`, `--output-zip`, and optional `--receipt-json`), and returned as a
//!    single verified signed ZIP rooted at
//!    `conn-cef-156.0.26+g8ea0c73+chromium-156.0.8078.88-macosarm64/` containing only
//!    `Chromium Embedded Framework.framework/` and `notices/{LICENSE.txt,CREDITS.html,README.txt}`,
//!    independent of Conn/Orbit changes.
//!
//! All targets enforce Developer ID Application signing (hardened runtime + secure timestamp,
//! macOS Library Validation kept enabled everywhere) using the signing node's configured Apple
//! Team ID, strict designated requirements, fresh re-extraction, and original-vs-stripped thin
//! arm64 Mach-O verification.

use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::bulk::Carrier;
use crate::object;

/// Node capability advertised by a macOS agent with a valid root-owned `apple-signing.toml`.
pub const MACOS_APP_SIGN_CAPABILITY: &str = "macos.app_sign";

/// Node capability advertised by a macOS agent with a valid root-owned `app-install.toml`
/// (or a verified Developer ID self-signature Team ID during rolling upgrade).
pub const MACOS_APP_INSTALL_CAPABILITY: &str = "macos.app_install";

/// Node capability advertised by a macOS agent whose root-owned `app-install.toml` enables
/// Team-ID trust-anchor installs (`allow_team_signed_apps = true`).
pub const MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY: &str = "macos.app_install.team_anchor";

/// Node capability advertised by a macOS agent whose `NodeState.tools["orbit"]` includes a live
/// on-disk `/Applications` scan of Orbit-managed `.app` bundles, allowing the Hub to detect
/// on-disk deletion drift without false positives from older agents.
pub const MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY: &str = "macos.app_install.drift_scan";

/// Validates an Apple Developer TeamIdentifier (strictly 10 ASCII uppercase alphanumeric
/// characters, `[A-Z0-9]{10}`).
#[must_use]
pub fn is_valid_apple_team_id(team_id: &str) -> bool {
    team_id.len() == 10
        && team_id
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Validates a generic macOS signing/install target identifier:
/// `^[a-z0-9][a-z0-9._-]{0,63}$`, disallowing `..`.
#[must_use]
pub fn is_valid_target_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
        && !id.contains("..")
}

/// Validates a macOS reverse-DNS bundle or code-signing identifier (e.g. `com.example.acme`).
#[must_use]
pub fn is_valid_bundle_identifier(id: &str) -> bool {
    (1..=255).contains(&id.len())
        && id.contains('.')
        && !id.starts_with('.')
        && !id.ends_with('.')
        && !id.contains("..")
        && id.split('.').all(|seg| {
            !seg.is_empty()
                && seg.as_bytes()[0].is_ascii_alphanumeric()
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
}

/// Validates a standalone binary filename inside a `tar.gz` archive (single safe filename).
#[must_use]
pub fn is_valid_binary_filename(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && !matches!(name, "." | "..")
        && !name.contains("..")
        && !name.contains('/')
        && !name.contains('\\')
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// A validated generic target identifier (`^[a-z0-9][a-z0-9._-]{0,63}$`, no `..`) used to
/// reference signing bundles, helpers, standalone binaries, and installable macOS apps defined
/// in root-owned local policy files.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct TargetId(String);

impl TargetId {
    /// Parses and validates a target identifier.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        is_valid_target_id(text).then(|| Self(text.to_owned()))
    }

    /// Validates this target identifier against the `TargetId` grammar.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic if the identifier violates the grammar.
    pub fn validate(&self) -> Result<(), String> {
        if is_valid_target_id(&self.0) {
            Ok(())
        } else {
            Err(format!(
                "invalid target_id {:?} (expected ^[a-z0-9][a-z0-9._-]{{0,63}}$ without '..')",
                self.0
            ))
        }
    }

    /// Returns the validated target identifier string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TargetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for TargetId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl PartialEq<str> for TargetId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for TargetId {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl<'de> Deserialize<'de> for TargetId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| {
            de::Error::custom(
                "expected a valid target_id matching ^[a-z0-9][a-z0-9._-]{0,63}$ without '..'",
            )
        })
    }
}

/// Apple Developer ID Certification Authority intermediate OID.
pub const DEVELOPER_ID_CA_OID: &str = "1.2.840.113635.100.6.2.6";

/// Apple Developer ID Application leaf certificate OID.
pub const DEVELOPER_ID_APPLICATION_OID: &str = "1.2.840.113635.100.6.1.13";

/// The sole approved source repository for signed release artifacts and official CEF distribution.
pub const APPROVED_SIGNING_REPOSITORY: &str = "hardimpactdev/orbit";

/// The sole hardened-runtime entitlement permitted in the closed signing policy — restricted
/// exclusively to [`ApprovedHelper::ConnCefRenderer`] for arm64 V8 `MAP_JIT`. Every other signed
/// target gets zero entitlements, and macOS Library Validation is never disabled.
pub const ALLOW_JIT_ENTITLEMENT: &str = "com.apple.security.cs.allow-jit";

/// Maximum compressed ZIP size accepted for input or produced for output (512 MiB).
pub const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum total uncompressed size allowed across all members of an input or output ZIP (1 GiB).
pub const MAX_EXTRACTED_BYTES: u64 = 1024 * 1024 * 1024;

/// Maximum number of entries allowed in an input or output ZIP.
pub const MAX_ARCHIVE_ENTRIES: usize = 32_768;

/// Exact filename of the standalone Darwin Agent binary inside its `tar.gz` archive.
pub const ORBIT_AGENT_BINARY_NAME: &str = "orbit-agent";

/// Primary launchd and code-signing identifier for the Darwin Agent.
pub const ORBIT_AGENT_IDENTIFIER: &str = "dev.hardimpact.orbit.agent";

/// The earlier identifier of the standalone Orbit Agent and the Orbit Agent bundle, still accepted
/// for upgrades and rollback.
const RETAINED_AGENT_IDENTIFIER: &str = "dev.hardimpact.orbit-agent";

/// Maximum compressed `tar.gz` size accepted for input or produced for output (256 MiB).
pub const MAX_BINARY_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum uncompressed standalone executable size allowed inside a `tar.gz` archive (256 MiB).
pub const MAX_BINARY_EXTRACTED_BYTES: u64 = 256 * 1024 * 1024;

/// Exact JSON field names permitted on [`BinarySignReceipt`].
pub const BINARY_RECEIPT_FIELDS: &[&str] = &[
    "binary",
    "binary_name",
    "identifier",
    "team_id",
    "source_commit",
    "binary_sha256",
    "binary_bytes",
    "sha256",
    "bytes",
    "output",
];

/// Pinned upstream CEF build version matching `conn-web::CEF_VERSION` and `cef = "=156.4.0"`.
pub const CEF_VERSION: &str = "156.0.26+g8ea0c73+chromium-156.0.8078.88";

/// Pinned upstream CEF platform identifier for Apple Silicon macOS.
pub const CEF_PLATFORM: &str = "macosarm64";

/// Exact pinned upstream minimal CEF tarball filename.
pub const CEF_UPSTREAM_ARCHIVE_FILE: &str =
    "cef_binary_156.0.26+g8ea0c73+chromium-156.0.8078.88_macosarm64_minimal.tar.bz2";

/// Official Spotify CEF CDN URL for [`CEF_UPSTREAM_ARCHIVE_FILE`] (`+` percent-encoded as `%2B`).
pub const CEF_UPSTREAM_URL: &str = "https://cef-builds.spotifycdn.com/cef_binary_156.0.26%2Bg8ea0c73%2Bchromium-156.0.8078.88_macosarm64_minimal.tar.bz2";

/// Exact pinned SHA-1 digest of [`CEF_UPSTREAM_ARCHIVE_FILE`] (lowercase hex).
pub const CEF_UPSTREAM_SHA1: &str = "ca4fafe7a9c52d9f28200bb8713971a9662b891c";

/// Exact pinned SHA-256 digest of [`CEF_UPSTREAM_ARCHIVE_FILE`] (lowercase hex).
pub const CEF_UPSTREAM_SHA256: &str =
    "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6";

/// Exact pinned byte size of [`CEF_UPSTREAM_ARCHIVE_FILE`].
pub const CEF_UPSTREAM_BYTES: u64 = 134_979_837;

/// Official GitHub Release tag under `hardimpactdev/orbit` publishing the signed CEF runtime ZIP
/// for [`CEF_VERSION`] (independent of Conn/Orbit commits).
pub const CEF_RELEASE_TAG: &str = "cef-156.0.26-g8ea0c73";

/// Official GitHub Release asset filename for the signed CEF runtime ZIP for [`CEF_VERSION`] and
/// [`CEF_PLATFORM`].
pub const CEF_ASSET_NAME: &str = "conn-cef-macos-arm64.zip";

/// Static official GitHub Release download URL derived from [`APPROVED_SIGNING_REPOSITORY`],
/// [`CEF_RELEASE_TAG`], and [`CEF_ASSET_NAME`].
pub const CEF_SIGNED_RELEASE_URL: &str = "https://github.com/hardimpactdev/orbit/releases/download/cef-156.0.26-g8ea0c73/conn-cef-macos-arm64.zip";

/// Exact top-level directory root inside the signed CEF runtime ZIP.
///
/// Contains strictly `Chromium Embedded Framework.framework/` and
/// `notices/{LICENSE.txt,CREDITS.html,README.txt}` — no `Conn Web.bundle`, no helper executables,
/// and no product release metadata.
pub const CEF_PACKAGE_ROOT_NAME: &str =
    "conn-cef-156.0.26+g8ea0c73+chromium-156.0.8078.88-macosarm64";

/// Exact framework directory name inside [`CEF_PACKAGE_ROOT_NAME`].
pub const CEF_FRAMEWORK_NAME: &str = "Chromium Embedded Framework.framework";

/// Exact upstream redistribution notice files packaged alongside [`CEF_FRAMEWORK_NAME`] inside
/// [`CEF_PACKAGE_ROOT_NAME`].
pub const CEF_REDISTRIBUTION_NOTICES: &[&str] = &[
    "notices/LICENSE.txt",
    "notices/CREDITS.html",
    "notices/README.txt",
];

/// Exact `CFBundleIdentifier` and outer CodeDirectory identifier for [`CEF_FRAMEWORK_NAME`].
pub const CEF_FRAMEWORK_IDENTIFIER: &str = "org.cef.framework";

/// Exact signed native Mach-O CodeDirectory identifiers inside [`CEF_FRAMEWORK_NAME`] in
/// deterministic inside-out signing order (all signed with zero entitlements and library
/// validation enabled).
pub const CEF_FRAMEWORK_NATIVE_IDENTIFIERS: &[&str] = &[
    "org.cef.framework.libcef_sandbox",
    "org.cef.framework.libvk_swiftshader",
    "org.cef.framework.libvulkan",
    "org.cef.framework",
];

/// Maximum compressed `.tar.bz2` size accepted for pinned CEF upstream input (256 MiB).
pub const MAX_CEF_UPSTREAM_BYTES: u64 = 256 * 1024 * 1024;

/// Minimum compressed signed CEF runtime ZIP size enforced by the Chromium signing script (140 MB).
pub const MIN_CEF_SIGNED_ZIP_BYTES: u64 = 140_000_000;

/// Maximum compressed signed CEF runtime ZIP size accepted for output (256 MiB).
pub const MAX_CEF_SIGNED_ZIP_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum total uncompressed size allowed for the extracted CEF runtime tree (512 MiB).
pub const MAX_CEF_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum number of archive entries allowed in the signed CEF runtime ZIP.
pub const MAX_CEF_ARCHIVE_ENTRIES: usize = 2_048;

/// Repository path of the trusted embedded Chromium signing script executed under `python3 -I`.
pub const CEF_SIGN_SCRIPT_REL_PATH: &str = "conn/apps/gpui/scripts/mini_sign_chromium_runtime.py";

/// Root-owned Apple Command Line Tools Python 3 interpreter required on the signing Mac (`python3 -I`).
pub const CEF_PYTHON_EXECUTABLE: &str = "/Library/Developer/CommandLineTools/usr/bin/python3";

/// Exact expected version string of [`CEF_PYTHON_EXECUTABLE`] on the signing Mac.
pub const CEF_PYTHON_EXPECTED_VERSION: &str = "3.9.6";

/// Exact JSON field names permitted on [`ChromiumSignReceipt`].
pub const CHROMIUM_RECEIPT_FIELDS: &[&str] = &[
    "chromium",
    "cef_version",
    "platform",
    "package_root_name",
    "framework_name",
    "identifier",
    "team_id",
    "signed_identifiers",
    "upstream_sha256",
    "sha256",
    "bytes",
    "output",
];

/// `Contents/Info.plist` string key on signed Conn release builds pinning [`CEF_VERSION`].
pub const ORBIT_CEF_VERSION_PLIST_KEY: &str = "OrbitCefVersion";

/// `Contents/Info.plist` string key on signed Conn release builds pinning the SHA-256 hex
/// digest of the official signed CEF runtime ZIP.
pub const ORBIT_CEF_ARCHIVE_SHA256_PLIST_KEY: &str = "OrbitCefArchiveSha256";

/// `Contents/Info.plist` integer key on signed Conn release builds pinning the exact byte
/// count of the official signed CEF runtime ZIP.
pub const ORBIT_CEF_ARCHIVE_BYTES_PLIST_KEY: &str = "OrbitCefArchiveBytes";

/// Maximum time allowed to download the input archive or upload the signed archive via NATS
/// object channels.
pub const TRANSFER_TIMEOUT: Duration = Duration::from_secs(180);

/// Maximum end-to-end budget for one `macos.app_sign` order.
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(600);

/// Stable machine-readable error codes returned by `macos.app_sign`.
pub mod error_code {
    /// Order JSON or static policy validation failed before touching host tools or object storage.
    pub const VALIDATION_FAILED: &str = "validation.failed";
    /// Action arrived on a non-macOS host or a node without a valid root-owned `apple-signing.toml`.
    pub const HOST_REFUSED: &str = "macos_signing.host_refused";
    /// Configured `primary_user` is missing, root, or not the active logged-in GUI console user.
    pub const SESSION_UNAVAILABLE: &str = "macos_signing.session_unavailable";
    /// No unambiguous valid Developer ID Application identity for the configured Team ID is available.
    pub const IDENTITY_UNAVAILABLE: &str = "macos_signing.identity_unavailable";
    /// Input archive could not be read from the node's in-bucket.
    pub const INPUT_UNAVAILABLE: &str = "macos_signing.input_unavailable";
    /// Downloaded input archive size or SHA-256 did not match the Hub-approved order.
    pub const INPUT_MISMATCH: &str = "macos_signing.input_mismatch";
    /// Archive structure, entry paths, entry types, modes, or bounds violated containment rules.
    pub const ARCHIVE_INVALID: &str = "macos_signing.archive_invalid";
    /// Bundle metadata, executables, helpers, or entitlements violated approved app policy.
    pub const POLICY_VIOLATION: &str = "macos_signing.policy_violation";
    /// `codesign` or packaging via `ditto` failed.
    pub const SIGN_FAILED: &str = "macos_signing.sign_failed";
    /// Re-extraction or strict signature/requirement/entitlement/diff verification failed.
    pub const VERIFY_FAILED: &str = "macos_signing.verify_failed";
    /// Uploading the verified signed archive to the node's out-bucket failed.
    pub const OUTPUT_FAILED: &str = "macos_signing.output_failed";
}

/// A validated lowercase 64-character hexadecimal SHA-256 digest.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct Sha256Hex(String);

impl Sha256Hex {
    /// Parses a 64-character ASCII hex SHA-256 digest and normalizes it to lowercase.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        (text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| Self(text.to_ascii_lowercase()))
    }

    /// Returns the normalized lowercase hex digest string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Sha256Hex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Sha256Hex {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text)
            .ok_or_else(|| de::Error::custom("expected a 64-character hex SHA-256 digest"))
    }
}

/// A validated JetStream object key (`8..=64` ASCII `[A-Za-z0-9_-]` characters, one subject token).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct ObjectKey(String);

impl ObjectKey {
    /// Parses a valid JetStream object key per [`object::is_out_name`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        object::is_out_name(text).then(|| Self(text.to_owned()))
    }

    /// Returns the validated object key string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ObjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ObjectKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text)
            .ok_or_else(|| de::Error::custom("expected an 8..=64 char [A-Za-z0-9_-] object key"))
    }
}

/// Exact JSON field names permitted on [`SignedCefRuntimeBinding`].
pub const SIGNED_CEF_RUNTIME_BINDING_FIELDS: &[&str] =
    &["cef_version", "platform", "archive_sha256", "archive_bytes"];

/// Exact JSON field names permitted on a Conn Server [`AppSignReceipt`] (`signed_cef_runtime` omitted).
pub const APP_RECEIPT_FIELDS: &[&str] = &[
    "bundle",
    "bundle_id",
    "team_id",
    "signed_helpers",
    "sha256",
    "bytes",
    "output",
];

/// Exact JSON field names permitted on a Conn [`AppSignReceipt`] (`signed_cef_runtime` required).
pub const CONN_MAC_APP_RECEIPT_FIELDS: &[&str] = &[
    "bundle",
    "bundle_id",
    "team_id",
    "signed_helpers",
    "signed_cef_runtime",
    "sha256",
    "bytes",
    "output",
];

/// `Contents/Info.plist` keys pinning official signed Chromium (CEF) runtime distribution on
/// signed Conn release builds (never used for dev builds).
///
/// The GitHub Release download URL is derived statically from compile-time [`CEF_VERSION`] and
/// architecture ([`CEF_PLATFORM`]) via [`cef_signed_release_url`], never from an untrusted plist
/// URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CefDistributionPlistKeys {
    /// String key naming the exact pinned CEF version (`OrbitCefVersion`).
    pub version: &'static str,
    /// String key naming the exact signed CEF runtime ZIP SHA-256 (`OrbitCefArchiveSha256`).
    pub archive_sha256: &'static str,
    /// Integer key naming the exact signed CEF runtime ZIP byte length (`OrbitCefArchiveBytes`).
    pub archive_bytes: &'static str,
}

/// Exact `Contents/Info.plist` CEF runtime pin keys required for official signed Conn builds.
pub const CONN_MAC_CEF_PLIST_KEYS: CefDistributionPlistKeys = CefDistributionPlistKeys {
    version: ORBIT_CEF_VERSION_PLIST_KEY,
    archive_sha256: ORBIT_CEF_ARCHIVE_SHA256_PLIST_KEY,
    archive_bytes: ORBIT_CEF_ARCHIVE_BYTES_PLIST_KEY,
};

/// Hub-verified binding to the official signed standalone Chromium (CEF) runtime ZIP.
///
/// Carried exclusively on Conn ([`ApprovedBundle::ConnGpui`]) signing orders, receipts,
/// fingerprints, SQLite Operation records, and private retention bindings. Must be omitted on
/// every other target.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedCefRuntimeBinding {
    /// Exact pinned upstream CEF version (must match [`CEF_VERSION`]).
    pub cef_version: String,
    /// Exact pinned CEF platform (must match [`CEF_PLATFORM`]).
    pub platform: String,
    /// Exact lowercase 64-hex SHA-256 of the verified signed CEF runtime ZIP.
    pub archive_sha256: Sha256Hex,
    /// Exact byte size of the verified signed CEF runtime ZIP
    /// ([`MIN_CEF_SIGNED_ZIP_BYTES`]..=[`MAX_CEF_SIGNED_ZIP_BYTES`]).
    pub archive_bytes: u64,
}

impl SignedCefRuntimeBinding {
    /// Constructs and validates a signed CEF runtime binding against the compiled-in CEF pin and
    /// signed ZIP size bounds.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic if the version, platform, digest, or byte length
    /// violates static signed CEF runtime policy.
    pub fn new(
        cef_version: impl Into<String>,
        platform: impl Into<String>,
        archive_sha256: Sha256Hex,
        archive_bytes: u64,
    ) -> Result<Self, String> {
        let binding = Self {
            cef_version: cef_version.into(),
            platform: platform.into(),
            archive_sha256,
            archive_bytes,
        };
        binding.validate()?;
        Ok(binding)
    }

    /// Constructs and validates a signed CEF runtime binding for the compiled-in [`CEF_VERSION`]
    /// and [`CEF_PLATFORM`].
    ///
    /// # Errors
    /// Returns a human-readable diagnostic if the digest or byte length violates static signed
    /// CEF runtime policy.
    pub fn for_pinned(archive_sha256: Sha256Hex, archive_bytes: u64) -> Result<Self, String> {
        Self::new(CEF_VERSION, CEF_PLATFORM, archive_sha256, archive_bytes)
    }

    /// Validates all static fail-closed invariants on this signed CEF runtime binding.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic if the version or platform disagrees with compiled-in
    /// constants, the static release URL is unavailable, the digest equals [`CEF_UPSTREAM_SHA256`]
    /// or a uniform placeholder, or `archive_bytes` falls outside
    /// [`MIN_CEF_SIGNED_ZIP_BYTES`]..=[`MAX_CEF_SIGNED_ZIP_BYTES`].
    pub fn validate(&self) -> Result<(), String> {
        if self.cef_version != CEF_VERSION {
            return Err(format!(
                "signed_cef_runtime.cef_version {:?} does not match pinned {CEF_VERSION:?}",
                self.cef_version
            ));
        }
        if self.platform != CEF_PLATFORM {
            return Err(format!(
                "signed_cef_runtime.platform {:?} does not match pinned {CEF_PLATFORM:?}",
                self.platform
            ));
        }
        if self.signed_release_url().is_none() {
            return Err(
                "signed_cef_runtime version/platform has no static official GitHub release URL"
                    .into(),
            );
        }
        let digest = self.archive_sha256.as_str();
        if digest == CEF_UPSTREAM_SHA256 {
            return Err(
                "signed_cef_runtime.archive_sha256 must be the signed ZIP digest, not the unsigned upstream CEF tarball digest"
                    .into(),
            );
        }
        if digest
            .as_bytes()
            .first()
            .is_some_and(|first| digest.as_bytes().iter().all(|b| b == first))
        {
            return Err(
                "signed_cef_runtime.archive_sha256 must not be a uniform placeholder digest".into(),
            );
        }
        if !(MIN_CEF_SIGNED_ZIP_BYTES..=MAX_CEF_SIGNED_ZIP_BYTES).contains(&self.archive_bytes) {
            return Err(format!(
                "signed_cef_runtime.archive_bytes {} must be within {MIN_CEF_SIGNED_ZIP_BYTES}..={MAX_CEF_SIGNED_ZIP_BYTES}",
                self.archive_bytes
            ));
        }
        Ok(())
    }

    /// Returns the static official GitHub Release download URL for this binding's version and
    /// platform, if approved.
    #[must_use]
    pub fn signed_release_url(&self) -> Option<String> {
        cef_signed_release_url(
            APPROVED_SIGNING_REPOSITORY,
            &self.cef_version,
            &self.platform,
        )
    }
}

/// The directory name `Commander.app` shipped under before it. Accepted as an alias of the
/// retained `com.nckrtl.conn` identity only.
pub const LEGACY_CONN_GPUI_BUNDLE_NAME: &str = "Conn GPUI.app";

/// Bundle-relative path of the sealed nested CEF host bundle in `Conn.app`.
pub const CONN_MAC_CEF_HOST_BUNDLE_PATH: &str = "Contents/Helpers/Conn CEF Host.app";

/// Legacy (rollback-compatible) Conn helper layout: four flat helpers under
/// `Contents/MacOS/`, no nested CEF host bundle.
pub const CONN_MAC_FLAT_CEF_HELPERS: &[ApprovedHelper] = &[
    ApprovedHelper::ConnBrowserPanel,
    ApprovedHelper::ConnDatabaseHelper,
    ApprovedHelper::ConnCefHelper,
    ApprovedHelper::ConnCefRenderer,
];

/// Legacy flat Conn helper layout plus the optional outer `Contents/MacOS/conn-panel-service`
/// daemon. Listed in inside-out signing order.
pub const CONN_MAC_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS: &[ApprovedHelper] = &[
    ApprovedHelper::ConnBrowserPanel,
    ApprovedHelper::ConnDatabaseHelper,
    ApprovedHelper::ConnCefHelper,
    ApprovedHelper::ConnCefRenderer,
    ApprovedHelper::ConnPanelService,
];

/// Nested CEF host Conn helper layout: `conn-browser-panel` and `conn-database-helper` under
/// `Contents/MacOS/`, and the sealed [`CONN_MAC_CEF_HOST_BUNDLE_PATH`] holding `conn-cef-host`,
/// `conn-cef-helper`, and `conn-cef-renderer`. Listed in inside-out signing order.
pub const CONN_MAC_NESTED_CEF_HOST_HELPERS: &[ApprovedHelper] = &[
    ApprovedHelper::ConnBrowserPanel,
    ApprovedHelper::ConnDatabaseHelper,
    ApprovedHelper::ConnCefHostHelper,
    ApprovedHelper::ConnCefHostRenderer,
    ApprovedHelper::ConnCefHost,
];

/// Nested CEF host Conn helper layout plus the optional outer
/// `Contents/MacOS/conn-panel-service` daemon. Listed in inside-out signing order: the outer flat
/// helpers (including `conn-panel-service`) before the nested host's helpers and sealed bundle.
pub const CONN_MAC_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS: &[ApprovedHelper] = &[
    ApprovedHelper::ConnBrowserPanel,
    ApprovedHelper::ConnDatabaseHelper,
    ApprovedHelper::ConnPanelService,
    ApprovedHelper::ConnCefHostHelper,
    ApprovedHelper::ConnCefHostRenderer,
    ApprovedHelper::ConnCefHost,
];

/// Closed set of approved macOS `.app` bundles in the `macos.app_sign` schema.
///
/// [`Self::ConnServer`], [`Self::ConnGpui`], and [`Self::OrbitAgent`] are operable `.app` release
/// signing targets. [`Self::ConnGpui`] requires exactly one of its helper layouts
/// ([`CONN_MAC_FLAT_CEF_HELPERS`], [`CONN_MAC_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS`],
/// [`CONN_MAC_NESTED_CEF_HOST_HELPERS`], or
/// [`CONN_MAC_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS`]) and a Hub-verified
/// [`SignedCefRuntimeBinding`]. Standalone Chromium (CEF)
/// runtime signing is gated separately via [`ApprovedChromium`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovedBundle {
    /// Conn Server (`Conn Server.app`, `dev.hardimpact.conn.server`) — operable `.app` signing target.
    #[serde(rename = "conn_server", alias = "station")]
    ConnServer,
    /// Standalone Orbit Remote Control service.
    RemoteControl,
    /// Conn desktop release bundle (`Conn.app`, `dev.hardimpact.conn`) — operable `.app` signing
    /// target gated on a Hub-verified [`SignedCefRuntimeBinding`]. The variant keeps its historical
    /// `conn_gpui` wire name. `Commander.app` (`com.nckrtl.conn`), its identity before the rename,
    /// stays approved for rollback.
    ConnGpui,
    /// Orbit Agent Darwin Agent bundle (`Orbit Agent.app`, `dev.hardimpact.orbit.agent`) —
    /// operable `.app` signing target (zero helpers, zero entitlements).
    OrbitAgent,
    /// Orbit macOS menu-bar app (`Orbit.app`, `dev.hardimpact.orbit`, 0 helpers, 0 entitlements) —
    /// operable `.app` signing target.
    Orbit,
}

/// Nested helper roles recorded in signing orders and receipts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovedHelper {
    /// Conn declarative browser panel helper (`Contents/MacOS/conn-browser-panel`, 0 entitlements).
    ConnBrowserPanel,
    /// Conn database helper (`Contents/MacOS/conn-database-helper`, 0 entitlements).
    ConnDatabaseHelper,
    /// Standalone `conn-web` CEF non-renderer helper (`Contents/MacOS/conn-cef-helper`, identical
    /// pre-sign bytes to [`Self::ConnCefRenderer`], 0 entitlements).
    ConnCefHelper,
    /// Standalone `conn-web` CEF renderer helper (`Contents/MacOS/conn-cef-renderer`, identical
    /// pre-sign bytes to [`Self::ConnCefHelper`], ONLY `com.apple.security.cs.allow-jit=true`).
    ConnCefRenderer,
    /// Optional Conn panel service daemon (`Contents/MacOS/conn-panel-service`,
    /// `dev.hardimpact.conn.panel-service`, hardened runtime, 0 entitlements). Declared between the
    /// flat CEF renderer and the nested host helpers so the derived `Ord` matches the documented
    /// inside-out signing order of every Conn layout.
    ConnPanelService,
    /// CEF non-renderer helper inside the nested CEF host bundle
    /// (`Contents/Helpers/Conn CEF Host.app/Contents/MacOS/conn-cef-helper`, identical
    /// pre-sign bytes to [`Self::ConnCefHostRenderer`], 0 entitlements).
    ConnCefHostHelper,
    /// CEF renderer helper inside the nested CEF host bundle
    /// (`Contents/Helpers/Conn CEF Host.app/Contents/MacOS/conn-cef-renderer`, identical
    /// pre-sign bytes to [`Self::ConnCefHostHelper`], ONLY `com.apple.security.cs.allow-jit=true`).
    ConnCefHostRenderer,
    /// Sealed nested Conn CEF host bundle (`Contents/Helpers/Conn CEF Host.app`,
    /// main executable `conn-cef-host`, `dev.hardimpact.conn.cef-host`, hardened runtime, 0
    /// entitlements). Signed after [`Self::ConnCefHostHelper`] and [`Self::ConnCefHostRenderer`].
    ConnCefHost,
    /// Screen helper sealed inside Orbit Remote Control.app.
    RemoteControlHelper,
}

impl ApprovedHelper {
    /// Wire snake_case identifier for this legacy built-in helper.
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::ConnBrowserPanel => "conn_browser_panel",
            Self::ConnDatabaseHelper => "conn_database_helper",
            Self::ConnCefHelper => "conn_cef_helper",
            Self::ConnCefRenderer => "conn_cef_renderer",
            Self::ConnPanelService => "conn_panel_service",
            Self::ConnCefHostHelper => "conn_cef_host_helper",
            Self::ConnCefHostRenderer => "conn_cef_host_renderer",
            Self::ConnCefHost => "conn_cef_host",
            Self::RemoteControlHelper => "remote_control_helper",
        }
    }

    /// Parses a legacy built-in helper from its wire snake_case name.
    #[must_use]
    pub fn from_wire_name(name: &str) -> Option<Self> {
        match name {
            "conn_browser_panel" => Some(Self::ConnBrowserPanel),
            "conn_database_helper" => Some(Self::ConnDatabaseHelper),
            "conn_cef_helper" => Some(Self::ConnCefHelper),
            "conn_cef_renderer" => Some(Self::ConnCefRenderer),
            "conn_panel_service" => Some(Self::ConnPanelService),
            "conn_cef_host_helper" => Some(Self::ConnCefHostHelper),
            "conn_cef_host_renderer" => Some(Self::ConnCefHostRenderer),
            "conn_cef_host" => Some(Self::ConnCefHost),
            "remote_control_helper" => Some(Self::RemoteControlHelper),
            _ => None,
        }
    }

    /// Bundle-relative path of the helper executable inside the outer `.app` directory.
    #[must_use]
    pub const fn relative_path(self) -> &'static str {
        match self {
            Self::ConnBrowserPanel => "Contents/MacOS/conn-browser-panel",
            Self::ConnDatabaseHelper => "Contents/MacOS/conn-database-helper",
            Self::ConnCefHelper => "Contents/MacOS/conn-cef-helper",
            Self::ConnCefRenderer => "Contents/MacOS/conn-cef-renderer",
            Self::ConnPanelService => "Contents/MacOS/conn-panel-service",
            Self::ConnCefHostHelper => {
                "Contents/Helpers/Conn CEF Host.app/Contents/MacOS/conn-cef-helper"
            }
            Self::ConnCefHostRenderer => {
                "Contents/Helpers/Conn CEF Host.app/Contents/MacOS/conn-cef-renderer"
            }
            Self::ConnCefHost => "Contents/Helpers/Conn CEF Host.app/Contents/MacOS/conn-cef-host",
            Self::RemoteControlHelper => {
                "Contents/Helpers/Orbit Remote Control Helper.app/Contents/MacOS/orbit-remote-control-helper"
            }
        }
    }

    /// Bundle-relative path of the nested `.app` directory when this helper is a nested app bundle,
    /// or `None` for flat helper executables under `Contents/MacOS/`.
    #[must_use]
    pub const fn nested_bundle_path(self) -> Option<&'static str> {
        match self {
            Self::ConnBrowserPanel
            | Self::ConnDatabaseHelper
            | Self::ConnCefHelper
            | Self::ConnCefRenderer
            | Self::ConnPanelService
            | Self::ConnCefHostHelper
            | Self::ConnCefHostRenderer => None,
            Self::ConnCefHost => Some(CONN_MAC_CEF_HOST_BUNDLE_PATH),
            Self::RemoteControlHelper => Some("Contents/Helpers/Orbit Remote Control Helper.app"),
        }
    }

    /// Bundle-relative path of the nested `.app` directory that contains this flat helper
    /// executable, or `None` when the helper lives directly in the outer `Contents/MacOS/` or is
    /// itself a nested bundle.
    #[must_use]
    pub const fn containing_bundle_path(self) -> Option<&'static str> {
        match self {
            Self::ConnCefHostHelper | Self::ConnCefHostRenderer => {
                Some(CONN_MAC_CEF_HOST_BUNDLE_PATH)
            }
            Self::ConnBrowserPanel
            | Self::ConnDatabaseHelper
            | Self::ConnCefHelper
            | Self::ConnCefRenderer
            | Self::ConnPanelService
            | Self::ConnCefHost
            | Self::RemoteControlHelper => None,
        }
    }

    /// Whether this nested helper bundle is a launchd-managed helper app whose
    /// `Contents/Info.plist` pins the release version and which ships its launchd plist at
    /// `Contents/Resources/<identifier>.plist`.
    #[must_use]
    pub const fn is_launchd_helper_bundle(self) -> bool {
        matches!(self, Self::RemoteControlHelper)
    }

    /// Exact code-signing identifier embedded when signing this helper.
    #[must_use]
    pub const fn identifier(self) -> &'static str {
        match self {
            Self::ConnBrowserPanel => "dev.hardimpact.conn.browser-panel",
            Self::ConnDatabaseHelper => "dev.hardimpact.conn.database-helper",
            Self::ConnCefHelper | Self::ConnCefHostHelper => "dev.hardimpact.conn.cef-helper",
            Self::ConnCefRenderer | Self::ConnCefHostRenderer => "dev.hardimpact.conn.cef-renderer",
            Self::ConnPanelService => "dev.hardimpact.conn.panel-service",
            Self::ConnCefHost => "dev.hardimpact.conn.cef-host",
            Self::RemoteControlHelper => "dev.hardimpact.orbit.remote-control.helper",
        }
    }

    /// Exact hardened-runtime entitlement keys permitted for this helper.
    ///
    /// Only the CEF renderers ([`Self::ConnCefRenderer`], [`Self::ConnCefHostRenderer`]) receive
    /// [`ALLOW_JIT_ENTITLEMENT`]; every other helper, including [`Self::ConnCefHost`], gets zero
    /// entitlements, and macOS Library Validation stays enabled everywhere.
    #[must_use]
    pub const fn allowed_entitlements(self) -> &'static [&'static str] {
        match self {
            Self::ConnBrowserPanel
            | Self::ConnDatabaseHelper
            | Self::ConnCefHelper
            | Self::ConnPanelService
            | Self::ConnCefHostHelper
            | Self::ConnCefHost
            | Self::RemoteControlHelper => &[],
            Self::ConnCefRenderer | Self::ConnCefHostRenderer => &[ALLOW_JIT_ENTITLEMENT],
        }
    }

    /// Strict Apple Developer ID designated requirement for this helper and `team_id`.
    #[must_use]
    pub fn designated_requirement(self, team_id: &str) -> String {
        designated_requirement_for(self.identifier(), team_id)
    }
}

/// LaunchAgent templates rendered by the Remote Control installer.
#[cfg(feature = "macos-signing-plist")]
#[derive(Debug, Clone, Copy)]
pub enum RemoteControlLaunchAgent {
    Service,
    Helper,
}

#[cfg(feature = "macos-signing-plist")]
impl RemoteControlLaunchAgent {
    /// Bound XML decoding independently of the executable archive size.
    pub const MAX_BYTES: u64 = 4096;

    /// Validate the template before launchd can resolve an alternate command. The installer
    /// replaces the service executable directly and only the app directory for the helper.
    /// Never return parser errors containing untrusted plist data.
    #[must_use]
    pub fn accepts(self, xml: &[u8]) -> bool {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Template {
            label: String,
            associated_bundle_identifiers: Vec<String>,
            program_arguments: Vec<String>,
            #[serde(alias = "BundleProgram")]
            program: Option<String>,
        }
        if xml.len() as u64 > Self::MAX_BYTES {
            return false;
        }
        let Ok(xml) = std::str::from_utf8(xml) else {
            return false;
        };
        let (id, placeholder, suffix, trailing): (_, _, _, &[&str]) = match self {
            Self::Service => (
                ApprovedBundle::RemoteControl.bundle_id(),
                "__EXECUTABLE_PATH__",
                "",
                &["serve"],
            ),
            Self::Helper => (
                ApprovedHelper::RemoteControlHelper.identifier(),
                "__APP_PATH__",
                "/Contents/MacOS/orbit-remote-control-helper",
                &[],
            ),
        };
        // The installer substitutes raw text before XML decoding. An entity-encoded
        // placeholder can decode correctly but never be replaced on installation.
        let matches = |source: &str, path: &str| {
            let Ok(template) = plist::from_reader_xml::<_, Template>(source.as_bytes()) else {
                return false;
            };
            template.label == id
                && template.associated_bundle_identifiers == [id]
                && template.program.is_none()
                && template
                    .program_arguments
                    .split_first()
                    .is_some_and(|(exe, args)| {
                        exe.strip_prefix(path) == Some(suffix) && args == trailing
                    })
        };
        matches(xml, placeholder) && matches(&xml.replace(placeholder, "/probe"), "/probe")
    }
}

/// Validates a LaunchAgent XML plist template against a policy's expected `label`, `placeholder`,
/// `suffix`, and `trailing_args`.
///
/// Enforces `RemoteControlLaunchAgent::MAX_BYTES` (`4096`), strict `Program == None` and
/// `BundleProgram == None`, and raw-string + `/probe` double-parse validation so XML entities
/// cannot smuggle placeholders.
#[cfg(feature = "macos-signing-plist")]
#[must_use]
pub fn validate_launch_agent_template_xml(
    xml: &[u8],
    label: &str,
    placeholder: &str,
    suffix: &str,
    trailing_args: &[String],
) -> bool {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Template {
        label: String,
        associated_bundle_identifiers: Vec<String>,
        program_arguments: Vec<String>,
        #[serde(default)]
        program: Option<String>,
        #[serde(default)]
        bundle_program: Option<String>,
    }
    if xml.len() as u64 > RemoteControlLaunchAgent::MAX_BYTES {
        return false;
    }
    let Ok(xml) = std::str::from_utf8(xml) else {
        return false;
    };
    let matches = |source: &str, path: &str| {
        let Ok(template) = plist::from_reader_xml::<_, Template>(source.as_bytes()) else {
            return false;
        };
        template.label == label
            && template.associated_bundle_identifiers == [label]
            && template.program.is_none()
            && template.bundle_program.is_none()
            && template
                .program_arguments
                .split_first()
                .is_some_and(|(exe, args)| {
                    exe.strip_prefix(path) == Some(suffix) && args == trailing_args
                })
    };
    matches(xml, placeholder) && matches(&xml.replace(placeholder, "/probe"), "/probe")
}

/// One approved combination of archive root, plist identity and helper policy.
/// The wire bundle and helper roles stay stable across renames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundleIdentity {
    bundle: ApprovedBundle,
    names: &'static [&'static str],
    identifier: &'static str,
    executable: &'static str,
    executable_path: &'static str,
}

/// The exact code identity of a helper in its enclosing app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelperIdentity {
    /// Executable path relative to the outer app.
    pub relative_path: &'static str,
    /// CodeDirectory identifier, also used for a nested app's Info.plist.
    pub identifier: &'static str,
    /// Nested app sealed by this role, if any.
    pub nested_bundle_path: Option<&'static str>,
    /// Nested app containing a flat helper, if any.
    pub containing_bundle_path: Option<&'static str>,
}

impl BundleIdentity {
    /// Equivalent archive roots for this identity, preferred name first.
    #[must_use]
    pub const fn names(self) -> &'static [&'static str] {
        self.names
    }

    /// The exact plist and CodeDirectory identifier.
    #[must_use]
    pub const fn bundle_id(self) -> &'static str {
        self.identifier
    }

    /// The only permitted CFBundleExecutable for this identity.
    #[must_use]
    pub const fn executable_name(self) -> &'static str {
        self.executable
    }

    /// Main executable relative to the app root.
    #[must_use]
    pub const fn main_executable_path(self) -> &'static str {
        self.executable_path
    }

    /// Approved layouts in inside-out signing order for this identity.
    #[must_use]
    pub const fn helper_layouts(self) -> &'static [&'static [ApprovedHelper]] {
        self.bundle.helper_layouts()
    }

    /// Matches the entire inventory of signed (executable path, identifier) pairs.
    /// A duplicate, a different host path or a foreign identifier invalidates the layout.
    #[must_use]
    pub fn signed_helper_layout(
        self,
        signed: &[(&str, &str)],
    ) -> Option<&'static [ApprovedHelper]> {
        self.helper_layouts().iter().copied().find(|layout| {
            layout.len() == signed.len()
                && layout.iter().all(|&role| {
                    self.helper(role).is_some_and(|helper| {
                        signed.contains(&(helper.relative_path, helper.identifier))
                    })
                })
        })
    }

    /// Resolves a helper role only within this app's naming scheme.
    #[must_use]
    pub fn helper(self, role: ApprovedHelper) -> Option<HelperIdentity> {
        if !self.bundle.permitted_helpers().contains(&role) {
            return None;
        }
        self.resolve_helper(role)
    }

    /// Resolve a role after the caller has verified the complete layout.
    pub(crate) fn resolve_helper(self, role: ApprovedHelper) -> Option<HelperIdentity> {
        let mut helper = HelperIdentity {
            relative_path: role.relative_path(),
            identifier: role.identifier(),
            nested_bundle_path: role.nested_bundle_path(),
            containing_bundle_path: role.containing_bundle_path(),
        };
        if self.identifier == RETAINED_CONN_MAC_IDENTIFIER {
            const HOST: &str = "Contents/Helpers/Commander CEF Host.app";
            helper.identifier = match role {
                ApprovedHelper::ConnBrowserPanel => "com.nckrtl.conn.browser-panel",
                ApprovedHelper::ConnDatabaseHelper => "com.nckrtl.conn.database-helper",
                ApprovedHelper::ConnPanelService => "com.nckrtl.conn.panel-service",
                ApprovedHelper::ConnCefHelper | ApprovedHelper::ConnCefHostHelper => {
                    "com.nckrtl.conn.cef-helper"
                }
                ApprovedHelper::ConnCefRenderer | ApprovedHelper::ConnCefHostRenderer => {
                    "com.nckrtl.conn.cef-renderer"
                }
                ApprovedHelper::ConnCefHost => "com.nckrtl.conn.cef-host",
                _ => return None,
            };
            match role {
                ApprovedHelper::ConnCefHost => {
                    helper.nested_bundle_path = Some(HOST);
                    helper.relative_path =
                        "Contents/Helpers/Commander CEF Host.app/Contents/MacOS/conn-cef-host";
                }
                ApprovedHelper::ConnCefHostHelper => {
                    helper.containing_bundle_path = Some(HOST);
                    helper.relative_path =
                        "Contents/Helpers/Commander CEF Host.app/Contents/MacOS/conn-cef-helper";
                }
                ApprovedHelper::ConnCefHostRenderer => {
                    helper.containing_bundle_path = Some(HOST);
                    helper.relative_path =
                        "Contents/Helpers/Commander CEF Host.app/Contents/MacOS/conn-cef-renderer";
                }
                _ => {}
            }
        }
        Some(helper)
    }
}

/// Identifier of the desktop app before it shipped as `Conn.app`, retained for rollback.
const RETAINED_CONN_MAC_IDENTIFIER: &str = "com.nckrtl.conn";
/// Earlier identifier of `Conn Server.app`, retained for rollback and earlier receipts.
const RETAINED_CONN_SERVER_IDENTIFIER: &str = "com.nckrtl.conn-server";

impl ApprovedBundle {
    /// All legacy built-in bundles.
    pub const ALL: &'static [Self] = &[
        Self::ConnServer,
        Self::RemoteControl,
        Self::ConnGpui,
        Self::OrbitAgent,
        Self::Orbit,
    ];

    /// Wire snake_case identifier for this built-in bundle.
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::ConnServer => "conn_server",
            Self::RemoteControl => "remote_control",
            Self::ConnGpui => "conn_gpui",
            Self::OrbitAgent => "orbit_agent",
            Self::Orbit => "orbit",
        }
    }

    /// The wire name before the rename. An agent that does not announce [`crate::PRESENT_NAMES_CAPABILITY`] knows no
    /// other, and the fingerprint of a signing request keeps it, so a request already signed is recognized.
    #[must_use]
    pub const fn former_wire_name(self) -> &'static str {
        match self {
            Self::ConnServer => "station",
            _ => self.wire_name(),
        }
    }

    /// Parses a built-in bundle from its wire snake_case name, present or former.
    #[must_use]
    pub fn from_wire_name(name: &str) -> Option<Self> {
        match name {
            "conn_server" | "station" => Some(Self::ConnServer),
            "remote_control" => Some(Self::RemoteControl),
            "conn_gpui" => Some(Self::ConnGpui),
            "orbit_agent" => Some(Self::OrbitAgent),
            "orbit" => Some(Self::Orbit),
            _ => None,
        }
    }

    /// Complete approved identities. The first is the default for new signing orders.
    #[must_use]
    pub const fn identities(self) -> &'static [BundleIdentity] {
        match self {
            Self::ConnServer => &[
                BundleIdentity {
                    bundle: Self::ConnServer,
                    names: &["Conn Server.app"],
                    identifier: "dev.hardimpact.conn.server",
                    executable: "conn-server",
                    executable_path: "Contents/MacOS/conn-server",
                },
                BundleIdentity {
                    bundle: Self::ConnServer,
                    names: &["Conn Server.app"],
                    identifier: RETAINED_CONN_SERVER_IDENTIFIER,
                    executable: "conn-server",
                    executable_path: "Contents/MacOS/conn-server",
                },
            ],
            Self::ConnGpui => &[
                BundleIdentity {
                    bundle: Self::ConnGpui,
                    names: &["Conn.app"],
                    identifier: "dev.hardimpact.conn",
                    executable: "conn",
                    executable_path: "Contents/MacOS/conn",
                },
                BundleIdentity {
                    bundle: Self::ConnGpui,
                    names: &["Commander.app", LEGACY_CONN_GPUI_BUNDLE_NAME],
                    identifier: RETAINED_CONN_MAC_IDENTIFIER,
                    executable: "conn-app",
                    executable_path: "Contents/MacOS/conn-app",
                },
            ],
            Self::OrbitAgent => &[
                BundleIdentity {
                    bundle: Self::OrbitAgent,
                    names: &["Orbit Agent.app"],
                    identifier: ORBIT_AGENT_IDENTIFIER,
                    executable: ORBIT_AGENT_BINARY_NAME,
                    executable_path: "Contents/MacOS/orbit-agent",
                },
                BundleIdentity {
                    bundle: Self::OrbitAgent,
                    names: &["Orbit Agent.app"],
                    identifier: RETAINED_AGENT_IDENTIFIER,
                    executable: ORBIT_AGENT_BINARY_NAME,
                    executable_path: "Contents/MacOS/orbit-agent",
                },
            ],
            Self::Orbit => &[
                BundleIdentity {
                    bundle: Self::Orbit,
                    names: &["Orbit.app"],
                    identifier: "dev.hardimpact.orbit",
                    executable: "Orbit",
                    executable_path: "Contents/MacOS/Orbit",
                },
                BundleIdentity {
                    bundle: Self::Orbit,
                    names: &["Orbit.app"],
                    identifier: "dev.hardimpact.orbit",
                    executable: "OrbitApp",
                    executable_path: "Contents/MacOS/OrbitApp",
                },
            ],
            Self::RemoteControl => &[BundleIdentity {
                bundle: Self::RemoteControl,
                names: &["Orbit Remote Control.app"],
                identifier: "dev.hardimpact.orbit.remote-control",
                executable: "orbit-remote-control",
                executable_path: "Contents/MacOS/orbit-remote-control",
            }],
        }
    }

    /// Resolves all observed bundle fields together, including the exact helper set.
    #[must_use]
    pub fn identity(
        self,
        name: &str,
        id: &str,
        executable: &str,
        helpers: &[ApprovedHelper],
    ) -> Option<&'static BundleIdentity> {
        self.helper_layout(helpers).ok()?;
        self.outer_identity(name, id, executable)
    }

    pub(crate) fn outer_identity(
        self,
        name: &str,
        id: &str,
        executable: &str,
    ) -> Option<&'static BundleIdentity> {
        self.identities().iter().find(|identity| {
            identity.names.contains(&name)
                && identity.identifier == id
                && identity.executable == executable
        })
    }

    /// Tests the identifier field available on an order. Archive verification must also
    /// resolve the name, executable and helpers together with [`Self::identity`].
    #[must_use]
    pub fn accepts_bundle_id(self, id: &str) -> bool {
        self.identities()
            .iter()
            .any(|identity| identity.identifier == id)
    }

    /// Default top-level directory emitted by the Hub.
    #[must_use]
    pub const fn bundle_name(self) -> &'static str {
        self.identities()[0].names[0]
    }

    /// Whether this is an approved archive root. Use [`Self::identity`] to check its metadata.
    #[must_use]
    pub fn accepts_bundle_name(self, name: &str) -> bool {
        self.identities()
            .iter()
            .any(|identity| identity.names.contains(&name))
    }

    /// Primary CFBundleIdentifier and CodeDirectory identifier.
    #[must_use]
    pub const fn bundle_id(self) -> &'static str {
        self.identities()[0].identifier
    }

    /// The identifier of a release whose published manifest does not record one. Such manifests
    /// predate the current identifiers of the desktop app, Conn Server and Orbit Agent, so for those this
    /// is not the primary identity.
    #[must_use]
    pub const fn unrecorded_bundle_id(self) -> &'static str {
        match self {
            Self::ConnGpui => RETAINED_CONN_MAC_IDENTIFIER,
            Self::ConnServer => RETAINED_CONN_SERVER_IDENTIFIER,
            Self::OrbitAgent => RETAINED_AGENT_IDENTIFIER,
            _ => self.bundle_id(),
        }
    }

    /// Primary CFBundleExecutable.
    #[must_use]
    pub const fn executable_name(self) -> &'static str {
        self.identities()[0].executable
    }

    /// Bundle-relative path of the primary executable.
    #[must_use]
    pub const fn main_executable_path(self) -> &'static str {
        self.identities()[0].executable_path
    }

    /// Exact `CFBundleIconFile` base name expected in `Contents/Info.plist` (without `.icns`).
    #[must_use]
    pub const fn icon_name(self) -> &'static str {
        match self {
            Self::ConnServer => "AppIcon",
            Self::ConnGpui => "Conn",
            Self::RemoteControl | Self::OrbitAgent | Self::Orbit => "Orbit",
        }
    }

    /// Bundle-relative path of the macOS icon file (`Contents/Resources/<icon_name>.icns`).
    #[must_use]
    pub const fn icon_relative_path(self) -> &'static str {
        match self {
            Self::ConnServer => "Contents/Resources/AppIcon.icns",
            Self::ConnGpui => "Contents/Resources/Conn.icns",
            Self::RemoteControl | Self::OrbitAgent | Self::Orbit => "Contents/Resources/Orbit.icns",
        }
    }

    /// Returns whether `value` from `Contents/Info.plist`'s `CFBundleIconFile` key matches this
    /// bundle's expected icon (accepting either `<name>` or `<name>.icns`, matching Apple's
    /// `CFBundleIconFile` resolution semantics).
    #[must_use]
    pub fn matches_icon_plist_value(self, value: &str) -> bool {
        let normalized = value.strip_suffix(".icns").unwrap_or(value);
        normalized == self.icon_name()
    }

    /// Exact `Contents/Info.plist` key carrying the immutable 40-character lowercase Git commit SHA.
    #[must_use]
    pub const fn source_commit_plist_key(self) -> &'static str {
        match self {
            Self::ConnServer => "ConnServerCommit",
            Self::RemoteControl | Self::ConnGpui => "OrbitSourceCommit",
            Self::OrbitAgent => "OrbitAgentCommit",
            Self::Orbit => "OrbitAppCommit",
        }
    }

    /// Every nested helper that may appear in some approved layout of this bundle.
    #[must_use]
    pub const fn permitted_helpers(self) -> &'static [ApprovedHelper] {
        match self {
            Self::RemoteControl => &[ApprovedHelper::RemoteControlHelper],
            Self::ConnServer | Self::OrbitAgent | Self::Orbit => &[],
            Self::ConnGpui => &[
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::ConnPanelService,
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
                ApprovedHelper::ConnCefHost,
            ],
        }
    }

    /// Outer flat helpers whose presence is optional: each appears in some approved layouts and is
    /// absent from otherwise-identical ones. Installers probe these on disk (alongside nested
    /// helper bundles) to select the exact layout an extracted or installed bundle must satisfy.
    #[must_use]
    pub const fn optional_helpers(self) -> &'static [ApprovedHelper] {
        match self {
            Self::ConnServer | Self::RemoteControl | Self::OrbitAgent | Self::Orbit => &[],
            Self::ConnGpui => &[ApprovedHelper::ConnPanelService],
        }
    }

    /// Exact nested helper layouts approved for new signing orders.
    #[must_use]
    pub const fn helper_layouts(self) -> &'static [&'static [ApprovedHelper]] {
        match self {
            Self::RemoteControl => &[&[ApprovedHelper::RemoteControlHelper]],
            Self::ConnServer | Self::OrbitAgent | Self::Orbit => &[&[]],
            Self::ConnGpui => &[
                CONN_MAC_FLAT_CEF_HELPERS,
                CONN_MAC_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
                CONN_MAC_NESTED_CEF_HOST_HELPERS,
                CONN_MAC_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS,
            ],
        }
    }

    /// Returns the approved layout whose exact helper set equals `helpers` (order-insensitive).
    ///
    /// # Errors
    /// Returns a diagnostic when `helpers` lists a duplicate or unpermitted helper, or does not
    /// equal exactly one approved layout (including mixed layouts).
    pub fn helper_layout(
        self,
        helpers: &[ApprovedHelper],
    ) -> Result<&'static [ApprovedHelper], String> {
        let permitted = self.permitted_helpers();
        let mut seen = BTreeSet::new();
        for &helper in helpers {
            if !permitted.contains(&helper) {
                return Err(format!(
                    "helper {helper:?} is not permitted for bundle {self:?}"
                ));
            }
            if !seen.insert(helper) {
                return Err(format!("duplicate helper {helper:?} for bundle {self:?}"));
            }
        }
        self.helper_layouts()
            .iter()
            .copied()
            .find(|layout| {
                layout.len() == seen.len() && layout.iter().all(|helper| seen.contains(helper))
            })
            .ok_or_else(|| {
                format!(
                    "helpers {seen:?} do not match exactly one approved helper layout for bundle {self:?}"
                )
            })
    }

    /// Pairs of flat helper executables that must have identical pre-sign bytes (sourced from a
    /// single standalone `conn-web` binary before per-helper signing), across all layouts. Use
    /// [`Self::identical_presign_helper_pairs_in`] for the pairs of one layout.
    #[must_use]
    pub const fn identical_presign_helper_pairs(
        self,
    ) -> &'static [(ApprovedHelper, ApprovedHelper)] {
        match self {
            Self::ConnServer | Self::RemoteControl | Self::OrbitAgent | Self::Orbit => &[],
            Self::ConnGpui => &[
                (
                    ApprovedHelper::ConnCefHelper,
                    ApprovedHelper::ConnCefRenderer,
                ),
                (
                    ApprovedHelper::ConnCefHostHelper,
                    ApprovedHelper::ConnCefHostRenderer,
                ),
            ],
        }
    }

    /// Identical pre-sign helper pairs whose both members are in `helpers` (one layout).
    pub fn identical_presign_helper_pairs_in<'a>(
        self,
        helpers: &'a [ApprovedHelper],
    ) -> impl Iterator<Item = (ApprovedHelper, ApprovedHelper)> + 'a {
        self.identical_presign_helper_pairs()
            .iter()
            .copied()
            .filter(|(first, second)| helpers.contains(first) && helpers.contains(second))
    }

    /// Exact hardened-runtime entitlements permitted on the outer `.app` bundle (always zero;
    /// library validation stays enabled).
    #[must_use]
    pub const fn allowed_entitlements(self) -> &'static [&'static str] {
        &[]
    }

    /// `Contents/Info.plist` keys pinning official signed CEF runtime distribution, if applicable
    /// to this bundle.
    #[must_use]
    pub const fn cef_distribution_plist_keys(self) -> Option<CefDistributionPlistKeys> {
        match self {
            Self::ConnServer | Self::RemoteControl | Self::OrbitAgent | Self::Orbit => None,
            Self::ConnGpui => Some(CONN_MAC_CEF_PLIST_KEYS),
        }
    }

    /// Whether signing orders and receipts for this bundle require a Hub-verified
    /// [`SignedCefRuntimeBinding`].
    #[must_use]
    pub const fn requires_signed_cef_runtime(self) -> bool {
        matches!(self, Self::ConnGpui)
    }

    /// Whether `.app` release signing execution is currently enabled for this bundle.
    ///
    /// Conn Server ([`Self::ConnServer`]), Conn ([`Self::ConnGpui`], gated on a Hub-verified
    /// [`SignedCefRuntimeBinding`]), Orbit Agent ([`Self::OrbitAgent`]), and Orbit ([`Self::Orbit`])
    /// are enabled. Standalone Chromium runtime signing remains gated separately via
    /// [`ApprovedChromium`].
    #[must_use]
    pub const fn is_release_signing_enabled(self) -> bool {
        matches!(
            self,
            Self::ConnServer
                | Self::RemoteControl
                | Self::ConnGpui
                | Self::OrbitAgent
                | Self::Orbit
        )
    }

    /// Strict Apple Developer ID designated requirement for this bundle and `team_id`.
    #[must_use]
    pub fn designated_requirement(self, team_id: &str) -> String {
        designated_requirement_for(self.bundle_id(), team_id)
    }
}

/// Closed set of approved standalone macOS arm64 executables for signing on a configured signing Mac.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovedBinary {
    /// Darwin Agent standalone arm64 `orbit-agent` executable (`dev.hardimpact.orbit.agent`).
    #[serde(rename = "darwin_agent", alias = "darwin_technician")]
    DarwinAgent,
}

impl ApprovedBinary {
    /// All legacy built-in standalone binaries.
    pub const ALL: &'static [Self] = &[Self::DarwinAgent];

    /// Wire snake_case identifier for this built-in standalone binary.
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::DarwinAgent => "darwin_agent",
        }
    }

    /// The wire name before the rename, kept as [`ApprovedBundle::former_wire_name`] is.
    #[must_use]
    pub const fn former_wire_name(self) -> &'static str {
        match self {
            Self::DarwinAgent => "darwin_technician",
        }
    }

    /// Parses a built-in standalone binary from its wire snake_case name, present or former.
    #[must_use]
    pub fn from_wire_name(name: &str) -> Option<Self> {
        match name {
            "darwin_agent" | "darwin_technician" => Some(Self::DarwinAgent),
            _ => None,
        }
    }

    /// Exact archive entry filename inside the input and output `tar.gz` archives.
    #[must_use]
    pub const fn binary_name(self) -> &'static str {
        match self {
            Self::DarwinAgent => ORBIT_AGENT_BINARY_NAME,
        }
    }

    /// Approved CodeDirectory identifiers, primary first.
    #[must_use]
    pub const fn identifiers(self) -> &'static [&'static str] {
        match self {
            Self::DarwinAgent => &[ORBIT_AGENT_IDENTIFIER, RETAINED_AGENT_IDENTIFIER],
        }
    }

    /// Primary CodeDirectory identifier for new signing orders.
    #[must_use]
    pub const fn identifier(self) -> &'static str {
        self.identifiers()[0]
    }

    /// Exact hardened-runtime entitlements permitted for this binary (always zero).
    #[must_use]
    pub const fn allowed_entitlements(self) -> &'static [&'static str] {
        &[]
    }

    /// Whether release signing execution is currently enabled for this standalone binary.
    #[must_use]
    pub const fn is_release_signing_enabled(self) -> bool {
        match self {
            Self::DarwinAgent => true,
        }
    }

    /// Strict Apple Developer ID designated requirement for this standalone executable and `team_id`.
    #[must_use]
    pub fn designated_requirement(self, team_id: &str) -> String {
        designated_requirement_for(self.identifier(), team_id)
    }
}

/// Closed set of approved standalone macOS Chromium (CEF) runtime frameworks for signing on
/// a configured signing Mac, independent of Conn/Orbit application releases and separate from
/// Conn `.app` activation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovedChromium {
    /// Pinned Apple Silicon minimal CEF framework (`Chromium Embedded Framework.framework`,
    /// `org.cef.framework`, `macosarm64`, zero entitlements, library validation enabled).
    CefFrameworkArm64,
}

impl ApprovedChromium {
    /// Exact pinned upstream CEF version string.
    #[must_use]
    pub const fn cef_version(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_VERSION,
        }
    }

    /// Exact pinned upstream CEF platform identifier (`macosarm64`).
    #[must_use]
    pub const fn platform(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_PLATFORM,
        }
    }

    /// Exact pinned upstream minimal tarball filename.
    #[must_use]
    pub const fn upstream_archive_file(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_UPSTREAM_ARCHIVE_FILE,
        }
    }

    /// Exact pinned upstream Spotify CDN download URL.
    #[must_use]
    pub const fn upstream_url(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_UPSTREAM_URL,
        }
    }

    /// Exact pinned upstream tarball SHA-1 digest.
    #[must_use]
    pub const fn upstream_sha1(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_UPSTREAM_SHA1,
        }
    }

    /// Exact pinned upstream tarball SHA-256 digest.
    #[must_use]
    pub const fn upstream_sha256(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_UPSTREAM_SHA256,
        }
    }

    /// Exact pinned upstream tarball byte length.
    #[must_use]
    pub const fn upstream_bytes(self) -> u64 {
        match self {
            Self::CefFrameworkArm64 => CEF_UPSTREAM_BYTES,
        }
    }

    /// Exact top-level root directory name inside the signed ZIP
    /// (`conn-cef-156.0.26+g8ea0c73+chromium-156.0.8078.88-macosarm64`).
    #[must_use]
    pub const fn package_root_name(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_PACKAGE_ROOT_NAME,
        }
    }

    /// Exact framework directory name inside [`Self::package_root_name`]
    /// (`Chromium Embedded Framework.framework`).
    #[must_use]
    pub const fn framework_name(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_FRAMEWORK_NAME,
        }
    }

    /// Exact upstream redistribution notice paths packaged inside [`Self::package_root_name`].
    #[must_use]
    pub const fn redistribution_notices(self) -> &'static [&'static str] {
        match self {
            Self::CefFrameworkArm64 => CEF_REDISTRIBUTION_NOTICES,
        }
    }

    /// Exact outer framework CodeDirectory identifier (`org.cef.framework`).
    #[must_use]
    pub const fn identifier(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_FRAMEWORK_IDENTIFIER,
        }
    }

    /// Exact signed native Mach-O identifiers inside the framework in deterministic inside-out
    /// signing order.
    #[must_use]
    pub const fn signed_identifiers(self) -> &'static [&'static str] {
        match self {
            Self::CefFrameworkArm64 => CEF_FRAMEWORK_NATIVE_IDENTIFIERS,
        }
    }

    /// Official GitHub Release tag publishing the signed CEF runtime ZIP.
    #[must_use]
    pub const fn release_tag(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_RELEASE_TAG,
        }
    }

    /// Official GitHub Release asset name for the signed CEF runtime ZIP.
    #[must_use]
    pub const fn asset_name(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_ASSET_NAME,
        }
    }

    /// Static official GitHub Release download URL for the signed CEF runtime ZIP.
    #[must_use]
    pub const fn signed_release_url(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_SIGNED_RELEASE_URL,
        }
    }

    /// Exact hardened-runtime entitlements permitted on the framework and its dylibs (always zero;
    /// library validation stays enabled).
    #[must_use]
    pub const fn allowed_entitlements(self) -> &'static [&'static str] {
        &[]
    }

    /// Whether standalone Chromium runtime signing execution is enabled (independent of Conn
    /// `.app` signing gate).
    #[must_use]
    pub const fn is_release_signing_enabled(self) -> bool {
        match self {
            Self::CefFrameworkArm64 => true,
        }
    }

    /// Strict Apple Developer ID designated requirement for the outer framework bundle and `team_id`.
    #[must_use]
    pub fn designated_requirement(self, team_id: &str) -> String {
        designated_requirement_for(self.identifier(), team_id)
    }
}

/// Derives the official GitHub Release download URL for the signed standalone CEF runtime ZIP
/// statically from the approved repository, compile-time [`CEF_VERSION`], and architecture
/// ([`CEF_PLATFORM`]).
///
/// Returns `None` for any unapproved repository, CEF version, or platform so callers never
/// construct download URLs from untrusted metadata.
#[must_use]
pub fn cef_signed_release_url(
    repository: &str,
    cef_version: &str,
    platform: &str,
) -> Option<String> {
    if repository == APPROVED_SIGNING_REPOSITORY
        && cef_version == CEF_VERSION
        && platform == CEF_PLATFORM
    {
        Some(CEF_SIGNED_RELEASE_URL.to_owned())
    } else {
        None
    }
}

/// Validates a semantic release version (`MAJOR.MINOR.PATCH` with optional `-PRERELEASE`, 1..=64 chars).
#[must_use]
pub fn is_valid_release_version(version: &str) -> bool {
    if version.is_empty() || version.len() > 64 {
        return false;
    }
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };
    let mut parts = core.split('.');
    let valid_num = |s: &str| {
        !s.is_empty()
            && s.bytes().all(|b| b.is_ascii_digit())
            && (s.len() == 1 || !s.starts_with('0'))
    };
    let core_ok = matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(major), Some(minor), Some(patch), None)
            if valid_num(major) && valid_num(minor) && valid_num(patch)
    );
    if !core_ok {
        return false;
    }
    match pre {
        None => true,
        Some(pre) => {
            !pre.is_empty()
                && pre.split('.').all(|id| {
                    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
        }
    }
}

/// Validates a full 40-character lowercase hexadecimal Git commit SHA.
#[must_use]
pub fn is_valid_source_commit(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Builds the strict Apple Developer ID designated requirement for `identifier` and `team_id`,
/// matching Conn Server's `conn/apps/server/tools/release/release-lib.mjs`.
#[must_use]
pub fn designated_requirement_for(identifier: &str, team_id: &str) -> String {
    format!(
        r#"anchor apple generic and identifier "{identifier}" and certificate 1[field.{DEVELOPER_ID_CA_OID}] exists and certificate leaf[field.{DEVELOPER_ID_APPLICATION_OID}] exists and certificate leaf[subject.OU] = "{team_id}""#
    )
}

/// Immutable input archive reference staged by the Hub in `<prefix>-in-<node>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputArchive {
    /// Object key in the node's in-bucket.
    pub object: ObjectKey,
    /// Immutable SHA-256 digest of the unsigned input archive.
    pub sha256: Sha256Hex,
    /// Exact byte size of the unsigned input archive.
    pub bytes: u64,
    /// How the input and the signed output move. The Hub names the bulk lane only to an agent that announces it.
    #[serde(default, skip_serializing_if = "Carrier::is_nats")]
    pub carrier: Carrier,
}

/// Target `.app` bundle identifier for [`AppSignOrder`] and [`AppSignReceipt`].
///
/// Serializes identically to built-in [`ApprovedBundle`] wire strings (`"conn_server"`, `"conn_gpui"`,
/// `"orbit"`, `"orbit_agent"`, `"remote_control"`) and also accepts arbitrary validated
/// [`TargetId`] strings configured in root-owned `apple-signing.toml`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SignBundleTarget {
    /// Legacy built-in Orbit bundle target.
    Builtin(ApprovedBundle),
    /// Generic config-driven target declared in local `apple-signing.toml`.
    Custom(TargetId),
}

impl SignBundleTarget {
    /// Parses a wire target string into either a built-in bundle or a validated custom [`TargetId`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let tid = TargetId::parse(text)?;
        match ApprovedBundle::from_wire_name(tid.as_str()) {
            Some(builtin) => Some(Self::Builtin(builtin)),
            None => Some(Self::Custom(tid)),
        }
    }

    /// Returns the canonical wire target string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Builtin(b) => b.wire_name(),
            Self::Custom(id) => id.as_str(),
        }
    }

    /// Returns the underlying legacy [`ApprovedBundle`] if this is a built-in target.
    #[must_use]
    pub const fn as_builtin(&self) -> Option<ApprovedBundle> {
        match self {
            Self::Builtin(b) => Some(*b),
            Self::Custom(_) => None,
        }
    }

    /// Whether release signing execution is enabled at the protocol layer (custom targets are
    /// gated fail-closed by the signing node's root-owned `apple-signing.toml`).
    #[must_use]
    pub const fn is_release_signing_enabled(&self) -> bool {
        match self {
            Self::Builtin(b) => b.is_release_signing_enabled(),
            Self::Custom(_) => true,
        }
    }

    /// Whether this target requires a Hub-verified [`SignedCefRuntimeBinding`] at the protocol layer.
    #[must_use]
    pub const fn requires_signed_cef_runtime(&self) -> bool {
        match self {
            Self::Builtin(b) => b.requires_signed_cef_runtime(),
            Self::Custom(_) => false,
        }
    }
}

impl fmt::Display for SignBundleTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<ApprovedBundle> for SignBundleTarget {
    fn from(bundle: ApprovedBundle) -> Self {
        Self::Builtin(bundle)
    }
}

impl From<TargetId> for SignBundleTarget {
    fn from(id: TargetId) -> Self {
        match ApprovedBundle::from_wire_name(id.as_str()) {
            Some(builtin) => Self::Builtin(builtin),
            None => Self::Custom(id),
        }
    }
}

impl PartialEq<ApprovedBundle> for SignBundleTarget {
    fn eq(&self, other: &ApprovedBundle) -> bool {
        matches!(self, Self::Builtin(b) if b == other)
    }
}

impl Serialize for SignBundleTarget {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SignBundleTarget {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| {
            de::Error::custom(
                "expected an approved bundle name or valid target_id matching ^[a-z0-9][a-z0-9._-]{0,63}$",
            )
        })
    }
}

/// Whether two signing target IDs name one target. A built-in target has a present and a former name, and a node's
/// `apple-signing.toml`, its reports and a release pipeline may each use either.
#[must_use]
pub fn same_signing_target(a: &str, b: &str) -> bool {
    a == b
        || SignBundleTarget::parse(a).is_some_and(|target| {
            target.as_builtin().is_some() && SignBundleTarget::parse(b) == Some(target)
        })
        || SignBinaryTarget::parse(a).is_some_and(|target| {
            target.as_builtin().is_some() && SignBinaryTarget::parse(b) == Some(target)
        })
}

/// Target nested helper identifier for [`AppSignOrder`] and [`AppSignReceipt`].
///
/// Serializes identically to legacy [`ApprovedHelper`] wire strings and also accepts arbitrary
/// validated [`TargetId`] strings configured in root-owned `apple-signing.toml`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SignHelperTarget {
    /// Legacy built-in Orbit helper target.
    Builtin(ApprovedHelper),
    /// Generic config-driven helper ID declared in local `apple-signing.toml`.
    Custom(TargetId),
}

impl SignHelperTarget {
    /// Parses a wire helper string into either a built-in helper or a validated custom [`TargetId`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let tid = TargetId::parse(text)?;
        match ApprovedHelper::from_wire_name(tid.as_str()) {
            Some(builtin) => Some(Self::Builtin(builtin)),
            None => Some(Self::Custom(tid)),
        }
    }

    /// Returns the canonical wire helper string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Builtin(h) => h.wire_name(),
            Self::Custom(id) => id.as_str(),
        }
    }

    /// Returns the underlying legacy [`ApprovedHelper`] if this is a built-in helper.
    #[must_use]
    pub const fn as_builtin(&self) -> Option<ApprovedHelper> {
        match self {
            Self::Builtin(h) => Some(*h),
            Self::Custom(_) => None,
        }
    }
}

impl fmt::Display for SignHelperTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<ApprovedHelper> for SignHelperTarget {
    fn from(helper: ApprovedHelper) -> Self {
        Self::Builtin(helper)
    }
}

impl From<TargetId> for SignHelperTarget {
    fn from(id: TargetId) -> Self {
        match ApprovedHelper::from_wire_name(id.as_str()) {
            Some(builtin) => Self::Builtin(builtin),
            None => Self::Custom(id),
        }
    }
}

impl PartialEq<ApprovedHelper> for SignHelperTarget {
    fn eq(&self, other: &ApprovedHelper) -> bool {
        matches!(self, Self::Builtin(h) if h == other)
    }
}

impl Serialize for SignHelperTarget {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SignHelperTarget {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| {
            de::Error::custom(
                "expected an approved helper name or valid target_id matching ^[a-z0-9][a-z0-9._-]{0,63}$",
            )
        })
    }
}

/// Target standalone macOS arm64 binary identifier for [`BinarySignOrder`] and
/// [`BinarySignReceipt`].
///
/// Serializes identically to legacy [`ApprovedBinary`] wire strings (`"darwin_agent"`) and
/// also accepts arbitrary validated [`TargetId`] strings configured in root-owned
/// `apple-signing.toml`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SignBinaryTarget {
    /// Legacy built-in Orbit binary target.
    Builtin(ApprovedBinary),
    /// Generic config-driven binary target declared in local `apple-signing.toml`.
    Custom(TargetId),
}

impl SignBinaryTarget {
    /// Parses a wire binary target string into either a built-in binary or a validated custom
    /// [`TargetId`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let tid = TargetId::parse(text)?;
        match ApprovedBinary::from_wire_name(tid.as_str()) {
            Some(builtin) => Some(Self::Builtin(builtin)),
            None => Some(Self::Custom(tid)),
        }
    }

    /// Returns the canonical wire target string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Builtin(b) => b.wire_name(),
            Self::Custom(id) => id.as_str(),
        }
    }

    /// Returns the underlying legacy [`ApprovedBinary`] if this is a built-in target.
    #[must_use]
    pub const fn as_builtin(&self) -> Option<ApprovedBinary> {
        match self {
            Self::Builtin(b) => Some(*b),
            Self::Custom(_) => None,
        }
    }

    /// Whether release signing execution is enabled at the protocol layer (custom targets are
    /// gated fail-closed by the signing node's root-owned `apple-signing.toml`).
    #[must_use]
    pub const fn is_release_signing_enabled(&self) -> bool {
        match self {
            Self::Builtin(b) => b.is_release_signing_enabled(),
            Self::Custom(_) => true,
        }
    }
}

impl fmt::Display for SignBinaryTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<ApprovedBinary> for SignBinaryTarget {
    fn from(binary: ApprovedBinary) -> Self {
        Self::Builtin(binary)
    }
}

impl From<TargetId> for SignBinaryTarget {
    fn from(id: TargetId) -> Self {
        match ApprovedBinary::from_wire_name(id.as_str()) {
            Some(builtin) => Self::Builtin(builtin),
            None => Self::Custom(id),
        }
    }
}

impl PartialEq<ApprovedBinary> for SignBinaryTarget {
    fn eq(&self, other: &ApprovedBinary) -> bool {
        matches!(self, Self::Builtin(b) if b == other)
    }
}

impl Serialize for SignBinaryTarget {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SignBinaryTarget {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| {
            de::Error::custom(
                "expected an approved binary name or valid target_id matching ^[a-z0-9][a-z0-9._-]{0,63}$",
            )
        })
    }
}

/// Server-approved order payload for [`crate::action::MACOS_APP_SIGN`] targeting a macOS `.app`.
///
/// Rejects unknown fields so callers cannot inject paths, credentials, entitlements, Team IDs,
/// provisioning profiles, or signing flags — all security policy lives exclusively in root-owned
/// local `apple-signing.toml` on the signing Mac.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppSignOrder {
    /// Target macOS app bundle ID to sign (one app per order).
    #[serde(alias = "target_id")]
    pub bundle: SignBundleTarget,
    /// Exact nested helper IDs expected in the bundle and signed inside-out before the bundle.
    #[serde(default)]
    pub helpers: Vec<SignHelperTarget>,
    /// Exact approved `CFBundleIdentifier` selected for this order.
    pub expected_bundle_id: String,
    /// Immutable release semantic version; must match `CFBundleShortVersionString` in `Info.plist`.
    pub release_version: String,
    /// Immutable 40-character lowercase Git commit SHA; must match `bundle.source_commit_plist_key()`.
    pub source_commit: String,
    /// Hub-verified signed standalone CEF runtime binding. Required when the target requires CEF;
    /// must be omitted (`None`) otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_cef_runtime: Option<SignedCefRuntimeBinding>,
    /// Immutable unsigned input ZIP reference in the node's in-bucket.
    pub input: InputArchive,
    /// Hub-chosen output object key in the node's out-bucket.
    pub output_object: ObjectKey,
}

impl AppSignOrder {
    /// Validates static policy invariants before downloading or executing any tool.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when the order violates static app/helper policy,
    /// release metadata invariants, signed CEF runtime binding requirements, or archive size
    /// bounds.
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_release_version(&self.release_version) {
            return Err("release_version must be a valid semantic version".into());
        }
        if !is_valid_source_commit(&self.source_commit) {
            return Err(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            );
        }
        if self.input.bytes == 0 || self.input.bytes > MAX_ARCHIVE_BYTES {
            return Err(format!(
                "input.bytes {} must be within 1..={MAX_ARCHIVE_BYTES}",
                self.input.bytes
            ));
        }
        match &self.bundle {
            SignBundleTarget::Builtin(bundle) => {
                if !bundle.accepts_bundle_id(&self.expected_bundle_id) {
                    return Err(format!(
                        "expected_bundle_id does not match approved bundle {bundle:?}"
                    ));
                }
                let mut builtin_helpers = Vec::with_capacity(self.helpers.len());
                for helper in &self.helpers {
                    let Some(h) = helper.as_builtin() else {
                        return Err(format!(
                            "helper {:?} is not permitted for built-in bundle {bundle:?}",
                            helper.as_str()
                        ));
                    };
                    builtin_helpers.push(h);
                }
                bundle.helper_layout(&builtin_helpers)?;
                match (
                    bundle.requires_signed_cef_runtime(),
                    &self.signed_cef_runtime,
                ) {
                    (true, Some(cef)) => cef.validate()?,
                    (true, None) => {
                        return Err(format!(
                            "signed_cef_runtime is required for bundle {bundle:?}"
                        ));
                    }
                    (false, None) => {}
                    (false, Some(_)) => {
                        return Err(format!(
                            "signed_cef_runtime is not permitted for bundle {bundle:?}"
                        ));
                    }
                }
            }
            SignBundleTarget::Custom(_) => {
                if !is_valid_bundle_identifier(&self.expected_bundle_id) {
                    return Err(format!(
                        "expected_bundle_id {:?} is not a valid reverse-DNS bundle identifier",
                        self.expected_bundle_id
                    ));
                }
                let mut seen = BTreeSet::new();
                for helper in &self.helpers {
                    if !seen.insert(helper.as_str()) {
                        return Err(format!(
                            "duplicate helper {:?} for bundle {:?}",
                            helper.as_str(),
                            self.bundle.as_str()
                        ));
                    }
                }
                if let Some(cef) = &self.signed_cef_runtime {
                    cef.validate()?;
                }
            }
        }
        Ok(())
    }
}

/// Location of the verified signed archive in the signing node's JetStream out-bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputObjectRef {
    /// JetStream object store bucket (`<prefix>-out-<node>`).
    pub bucket: String,
    /// Hub-selected object key inside `bucket`.
    pub object: ObjectKey,
}

/// Small typed receipt returned by [`crate::action::MACOS_APP_SIGN`] after verification and upload
/// of a signed macOS `.app` ZIP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSignReceipt {
    /// Target app bundle ID that was signed.
    pub bundle: SignBundleTarget,
    /// Verified `CFBundleIdentifier` and signed CodeDirectory identifier.
    pub bundle_id: String,
    /// Verified Apple Developer ID TeamIdentifier (`[A-Z0-9]{10}`).
    pub team_id: String,
    /// Nested helper IDs signed and verified, in deterministic signing order.
    pub signed_helpers: Vec<SignHelperTarget>,
    /// Verified signed standalone CEF runtime binding matched against `Info.plist`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_cef_runtime: Option<SignedCefRuntimeBinding>,
    /// Final signed ZIP SHA-256 digest (lowercase hex).
    pub sha256: Sha256Hex,
    /// Final signed ZIP size in bytes.
    pub bytes: u64,
    /// Out-bucket reference where the final signed ZIP was stored.
    pub output: OutputObjectRef,
}

impl AppSignReceipt {
    /// Verifies this receipt matches the Hub-approved [`AppSignOrder`], static target policy,
    /// trusted team ID, exact helper set, signed CEF runtime binding, bounds, and expected
    /// out-bucket.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when any receipt field violates the sent order or
    /// static signing policy.
    pub fn validate_against(
        &self,
        order: &AppSignOrder,
        expected_out_bucket: &str,
        expected_team_id: Option<&str>,
    ) -> Result<(), String> {
        if self.bundle != order.bundle {
            return Err(format!(
                "receipt bundle {:?} does not match approved bundle {:?}",
                self.bundle, order.bundle
            ));
        }
        if self.bundle_id != order.expected_bundle_id {
            return Err("receipt bundle_id does not match the ordered app identity".into());
        }
        if !is_valid_apple_team_id(&self.team_id) {
            return Err(format!(
                "receipt team_id {:?} is not a valid 10-character Apple Team ID",
                self.team_id
            ));
        }
        if let Some(want_team) = expected_team_id
            && (!is_valid_apple_team_id(want_team) || self.team_id != want_team)
        {
            return Err(format!(
                "receipt team_id {:?} does not match trusted team {want_team:?}",
                self.team_id
            ));
        }
        match &order.bundle {
            SignBundleTarget::Builtin(bundle) => {
                if !bundle.accepts_bundle_id(&self.bundle_id) {
                    return Err("receipt bundle_id does not match the ordered app identity".into());
                }
                let order_helpers: Vec<ApprovedHelper> = order
                    .helpers
                    .iter()
                    .map(|h| {
                        h.as_builtin()
                            .ok_or_else(|| "order contains non-builtin helper".to_owned())
                    })
                    .collect::<Result<_, _>>()?;
                let receipt_helpers: Vec<ApprovedHelper> = self
                    .signed_helpers
                    .iter()
                    .map(|h| {
                        h.as_builtin()
                            .ok_or_else(|| "receipt contains non-builtin helper".to_owned())
                    })
                    .collect::<Result<_, _>>()?;
                let requested = bundle.helper_layout(&order_helpers)?;
                if bundle.helper_layout(&receipt_helpers)? != requested {
                    return Err("receipt signed_helpers do not match approved helpers".into());
                }
                match (
                    bundle.requires_signed_cef_runtime(),
                    &order.signed_cef_runtime,
                    &self.signed_cef_runtime,
                ) {
                    (true, Some(expected_cef), Some(got_cef)) => {
                        got_cef.validate()?;
                        if got_cef != expected_cef {
                            return Err(
                                "receipt signed_cef_runtime does not match Hub-approved binding"
                                    .into(),
                            );
                        }
                    }
                    (true, None, _) => {
                        return Err(format!(
                            "order missing required signed_cef_runtime for bundle {bundle:?}"
                        ));
                    }
                    (true, Some(_), None) => {
                        return Err(format!(
                            "receipt missing required signed_cef_runtime for bundle {bundle:?}"
                        ));
                    }
                    (false, None, None) => {}
                    (false, Some(_), _) => {
                        return Err(format!(
                            "order carries disallowed signed_cef_runtime for bundle {bundle:?}"
                        ));
                    }
                    (false, None, Some(_)) => {
                        return Err(format!(
                            "receipt carries disallowed signed_cef_runtime for bundle {bundle:?}"
                        ));
                    }
                }
            }
            SignBundleTarget::Custom(_) => {
                if !is_valid_bundle_identifier(&self.bundle_id) {
                    return Err("receipt bundle_id is not a valid bundle identifier".into());
                }
                let mut order_set = BTreeSet::new();
                for h in &order.helpers {
                    order_set.insert(h.as_str());
                }
                let mut receipt_set = BTreeSet::new();
                for h in &self.signed_helpers {
                    if !receipt_set.insert(h.as_str()) {
                        return Err("receipt signed_helpers contains duplicate helper IDs".into());
                    }
                }
                if receipt_set != order_set {
                    return Err("receipt signed_helpers do not match ordered helpers".into());
                }
                if self.signed_cef_runtime != order.signed_cef_runtime {
                    return Err(
                        "receipt signed_cef_runtime does not match Hub-approved binding".into(),
                    );
                }
                if let Some(cef) = &self.signed_cef_runtime {
                    cef.validate()?;
                }
            }
        }
        if self.bytes == 0 || self.bytes > MAX_ARCHIVE_BYTES {
            return Err(format!(
                "receipt bytes {} must be within 1..={MAX_ARCHIVE_BYTES}",
                self.bytes
            ));
        }
        if self.output.bucket != expected_out_bucket {
            return Err(format!(
                "receipt output bucket {:?} does not match expected {expected_out_bucket:?}",
                self.output.bucket
            ));
        }
        if self.output.object != order.output_object {
            return Err(format!(
                "receipt output object {:?} does not match Hub-assigned {:?}",
                self.output.object.as_str(),
                order.output_object.as_str()
            ));
        }
        Ok(())
    }
}

/// Server-approved order payload for signing one standalone arm64 executable `tar.gz` over
/// [`crate::action::MACOS_APP_SIGN`].
///
/// Rejects unknown fields so callers cannot inject paths, credentials, plists, helpers, or
/// signing flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BinarySignOrder {
    /// Target standalone macOS arm64 binary ID to sign (one binary per order).
    #[serde(alias = "target_id")]
    pub binary: SignBinaryTarget,
    /// Exact approved CodeDirectory identifier selected for this order.
    pub expected_identifier: String,
    /// Immutable 40-character lowercase Git commit SHA identifying the build being signed.
    pub source_commit: String,
    /// Immutable unsigned input `tar.gz` reference in the node's in-bucket.
    pub input: InputArchive,
    /// Hub-chosen output object key in the node's out-bucket.
    pub output_object: ObjectKey,
}

impl BinarySignOrder {
    /// Validates static policy invariants before downloading or executing any tool.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when the order violates static binary policy,
    /// source commit format, or archive size bounds.
    pub fn validate(&self) -> Result<(), String> {
        match &self.binary {
            SignBinaryTarget::Builtin(binary) => {
                if !binary
                    .identifiers()
                    .contains(&self.expected_identifier.as_str())
                {
                    return Err(format!(
                        "expected_identifier does not match approved binary {binary:?}"
                    ));
                }
            }
            SignBinaryTarget::Custom(_) => {
                if !is_valid_bundle_identifier(&self.expected_identifier) {
                    return Err(format!(
                        "expected_identifier {:?} is not a valid reverse-DNS signing identifier",
                        self.expected_identifier
                    ));
                }
            }
        }
        if !is_valid_source_commit(&self.source_commit) {
            return Err(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            );
        }
        if self.input.bytes == 0 || self.input.bytes > MAX_BINARY_ARCHIVE_BYTES {
            return Err(format!(
                "input.bytes {} must be within 1..={MAX_BINARY_ARCHIVE_BYTES}",
                self.input.bytes
            ));
        }
        Ok(())
    }
}

/// Small typed receipt returned by [`crate::action::MACOS_APP_SIGN`] after verifying and uploading
/// a signed standalone arm64 executable `tar.gz`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinarySignReceipt {
    /// Target standalone binary ID that was signed.
    pub binary: SignBinaryTarget,
    /// Verified executable filename inside the signed `tar.gz`.
    pub binary_name: String,
    /// Verified signed CodeDirectory identifier.
    pub identifier: String,
    /// Verified Apple Developer ID TeamIdentifier (`[A-Z0-9]{10}`).
    pub team_id: String,
    /// Immutable 40-character lowercase Git commit SHA bound by the signing order.
    pub source_commit: String,
    /// Verified SHA-256 digest of the extracted signed executable binary (lowercase hex).
    pub binary_sha256: Sha256Hex,
    /// Verified size in bytes of the extracted signed executable binary.
    pub binary_bytes: u64,
    /// Final signed `tar.gz` SHA-256 digest (lowercase hex).
    pub sha256: Sha256Hex,
    /// Final signed `tar.gz` size in bytes.
    pub bytes: u64,
    /// Out-bucket reference where the final signed `tar.gz` was stored.
    pub output: OutputObjectRef,
}

impl BinarySignReceipt {
    /// Verifies this receipt matches the Hub-approved [`BinarySignOrder`], static target policy,
    /// trusted team ID, bounds, and expected out-bucket.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when any receipt field violates the sent order or
    /// static signing policy.
    pub fn validate_against(
        &self,
        order: &BinarySignOrder,
        expected_out_bucket: &str,
        expected_team_id: Option<&str>,
    ) -> Result<(), String> {
        if self.binary != order.binary {
            return Err(format!(
                "receipt binary {:?} does not match approved binary {:?}",
                self.binary, order.binary
            ));
        }
        if self.identifier != order.expected_identifier {
            return Err("receipt identifier does not match the ordered binary identity".into());
        }
        match &order.binary {
            SignBinaryTarget::Builtin(binary) => {
                if self.binary_name != binary.binary_name() {
                    return Err(format!(
                        "receipt binary_name {:?} does not match expected {:?}",
                        self.binary_name,
                        binary.binary_name()
                    ));
                }
                if !binary.identifiers().contains(&self.identifier.as_str()) {
                    return Err(
                        "receipt identifier does not match the ordered binary identity".into(),
                    );
                }
            }
            SignBinaryTarget::Custom(_) => {
                if !is_valid_binary_filename(&self.binary_name) {
                    return Err(format!(
                        "receipt binary_name {:?} is not a valid binary filename",
                        self.binary_name
                    ));
                }
                if !is_valid_bundle_identifier(&self.identifier) {
                    return Err("receipt identifier is not a valid signing identifier".into());
                }
            }
        }
        if !is_valid_apple_team_id(&self.team_id) {
            return Err(format!(
                "receipt team_id {:?} is not a valid 10-character Apple Team ID",
                self.team_id
            ));
        }
        if let Some(want_team) = expected_team_id
            && (!is_valid_apple_team_id(want_team) || self.team_id != want_team)
        {
            return Err(format!(
                "receipt team_id {:?} does not match trusted team {want_team:?}",
                self.team_id
            ));
        }
        if self.source_commit != order.source_commit {
            return Err("receipt source_commit does not match order".into());
        }
        if self.binary_bytes == 0 || self.binary_bytes > MAX_BINARY_EXTRACTED_BYTES {
            return Err(format!(
                "receipt binary_bytes {} must be within 1..={MAX_BINARY_EXTRACTED_BYTES}",
                self.binary_bytes
            ));
        }
        if self.bytes == 0 || self.bytes > MAX_BINARY_ARCHIVE_BYTES {
            return Err(format!(
                "receipt bytes {} must be within 1..={MAX_BINARY_ARCHIVE_BYTES}",
                self.bytes
            ));
        }
        if self.output.bucket != expected_out_bucket {
            return Err(format!(
                "receipt output bucket {:?} does not match expected {expected_out_bucket:?}",
                self.output.bucket
            ));
        }
        if self.output.object != order.output_object {
            return Err(format!(
                "receipt output object {:?} does not match Hub-assigned {:?}",
                self.output.object.as_str(),
                order.output_object.as_str()
            ));
        }
        Ok(())
    }
}

/// Server-approved order payload for signing one pinned standalone macOS Chromium (CEF) runtime
/// framework `.tar.bz2` -> signed `.zip` over [`crate::action::MACOS_APP_SIGN`].
///
/// Rejects unknown fields so callers cannot inject URLs, scripts, entitlements, helper lists, or
/// signing flags. On the signing Mac, the agent runs only its trusted embedded script from
/// `conn/apps/gpui/scripts/mini_sign_chromium_runtime.py` under `python3 -I` via root-owned
/// [`CEF_PYTHON_EXECUTABLE`] (`3.9.6`) as `primary_user`, keeping library validation enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChromiumSignOrder {
    /// Approved standalone Chromium (CEF) runtime framework target (one framework per order).
    pub chromium: ApprovedChromium,
    /// Exact pinned upstream CEF version; must match `chromium.cef_version()`.
    pub cef_version: String,
    /// Exact pinned upstream CEF platform (`"macosarm64"`); must match `chromium.platform()`.
    pub platform: String,
    /// Expected framework code-signing identifier (`"org.cef.framework"`); must match
    /// `chromium.identifier()`.
    pub expected_identifier: String,
    /// Immutable 40-character lowercase Git commit SHA recording audit provenance of the Hub
    /// request (idempotency and retention are keyed by `cef_version` + `platform`).
    pub source_commit: String,
    /// Immutable pinned upstream `.tar.bz2` archive reference in the node's in-bucket.
    pub input: InputArchive,
    /// Hub-chosen output object key in the node's out-bucket for the single verified signed ZIP.
    pub output_object: ObjectKey,
}

impl ChromiumSignOrder {
    /// Validates static policy invariants against the compiled-in pinned upstream CEF archive
    /// digest and byte size before downloading or executing any tool.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when the order violates the closed Chromium policy,
    /// pinned upstream digest/length, or commit format.
    pub fn validate(&self) -> Result<(), String> {
        self.validate_with_upstream(
            self.chromium.upstream_sha256(),
            self.chromium.upstream_bytes(),
        )
    }

    /// Validates static Chromium policy invariants against an explicit expected upstream archive
    /// SHA-256 and byte length (used internally by [`Self::validate`] with the compiled-in pin,
    /// and by deterministic in-process tests with synthetic `.tar.bz2` fixtures).
    ///
    /// # Errors
    /// Returns a human-readable diagnostic on any static policy, metadata, or digest/size
    /// violation.
    pub fn validate_with_upstream(
        &self,
        expected_upstream_sha256: &str,
        expected_upstream_bytes: u64,
    ) -> Result<(), String> {
        if self.cef_version != self.chromium.cef_version() {
            return Err(format!(
                "cef_version {:?} does not match pinned {:?}",
                self.cef_version,
                self.chromium.cef_version()
            ));
        }
        if self.platform != self.chromium.platform() {
            return Err(format!(
                "platform {:?} does not match pinned {:?}",
                self.platform,
                self.chromium.platform()
            ));
        }
        let want_id = self.chromium.identifier();
        if self.expected_identifier != want_id {
            return Err(format!(
                "expected_identifier does not match approved chromium target {:?} ({want_id})",
                self.chromium
            ));
        }
        if !is_valid_source_commit(&self.source_commit) {
            return Err(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            );
        }
        if expected_upstream_bytes == 0 || expected_upstream_bytes > MAX_CEF_UPSTREAM_BYTES {
            return Err(format!(
                "expected upstream bytes {expected_upstream_bytes} must be within 1..={MAX_CEF_UPSTREAM_BYTES}"
            ));
        }
        if self.input.bytes == 0 || self.input.bytes > MAX_CEF_UPSTREAM_BYTES {
            return Err(format!(
                "input.bytes {} must be within 1..={MAX_CEF_UPSTREAM_BYTES}",
                self.input.bytes
            ));
        }
        if self.input.bytes != expected_upstream_bytes {
            return Err(format!(
                "input.bytes {} does not match pinned upstream size {expected_upstream_bytes}",
                self.input.bytes
            ));
        }
        if self.input.sha256.as_str() != expected_upstream_sha256 {
            return Err(format!(
                "input.sha256 {} does not match pinned upstream SHA-256 {expected_upstream_sha256}",
                self.input.sha256
            ));
        }
        Ok(())
    }
}

/// Small typed receipt returned by [`crate::action::MACOS_APP_SIGN`] after verifying and uploading
/// a signed standalone Chromium (CEF) runtime framework ZIP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChromiumSignReceipt {
    /// Approved standalone Chromium runtime framework target that was signed.
    pub chromium: ApprovedChromium,
    /// Verified pinned CEF version string.
    pub cef_version: String,
    /// Verified pinned CEF platform (`"macosarm64"`).
    pub platform: String,
    /// Verified top-level ZIP root directory
    /// (`"conn-cef-156.0.26+g8ea0c73+chromium-156.0.8078.88-macosarm64"`).
    pub package_root_name: String,
    /// Verified framework directory name (`"Chromium Embedded Framework.framework"`).
    pub framework_name: String,
    /// Verified outer signed CodeDirectory identifier (`"org.cef.framework"`).
    pub identifier: String,
    /// Verified Apple Developer ID TeamIdentifier (`[A-Z0-9]{10}`).
    pub team_id: String,
    /// Verified signed native Mach-O identifiers inside the framework, in deterministic inside-out
    /// signing order.
    pub signed_identifiers: Vec<String>,
    /// Verified pinned upstream `.tar.bz2` SHA-256 digest (lowercase hex).
    pub upstream_sha256: Sha256Hex,
    /// Final signed framework ZIP SHA-256 digest (lowercase hex).
    pub sha256: Sha256Hex,
    /// Final signed framework ZIP size in bytes.
    pub bytes: u64,
    /// Out-bucket reference where the final signed framework ZIP was stored.
    pub output: OutputObjectRef,
}

impl ChromiumSignReceipt {
    /// Verifies this receipt matches the Hub-approved [`ChromiumSignOrder`], compiled-in pinned
    /// upstream digest, static target policy, trusted team ID, bounds, and expected out-bucket.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when any receipt field violates the sent order or
    /// static signing policy.
    pub fn validate_against(
        &self,
        order: &ChromiumSignOrder,
        expected_out_bucket: &str,
        expected_team_id: Option<&str>,
    ) -> Result<(), String> {
        self.validate_against_with_upstream(
            order,
            expected_out_bucket,
            order.chromium.upstream_sha256(),
            expected_team_id,
        )
    }

    /// Verifies this receipt against `order` and an explicit expected upstream SHA-256 (used
    /// internally by [`Self::validate_against`] with the compiled-in pin, and by deterministic
    /// in-process tests with synthetic `.tar.bz2` fixtures).
    ///
    /// # Errors
    /// Returns a human-readable diagnostic on any receipt mismatch.
    pub fn validate_against_with_upstream(
        &self,
        order: &ChromiumSignOrder,
        expected_out_bucket: &str,
        expected_upstream_sha256: &str,
        expected_team_id: Option<&str>,
    ) -> Result<(), String> {
        if self.chromium != order.chromium {
            return Err(format!(
                "receipt chromium {:?} does not match approved {:?}",
                self.chromium, order.chromium
            ));
        }
        if self.cef_version != order.chromium.cef_version() {
            return Err(format!(
                "receipt cef_version {:?} does not match pinned {:?}",
                self.cef_version,
                order.chromium.cef_version()
            ));
        }
        if self.platform != order.chromium.platform() {
            return Err(format!(
                "receipt platform {:?} does not match pinned {:?}",
                self.platform,
                order.chromium.platform()
            ));
        }
        if self.package_root_name != order.chromium.package_root_name() {
            return Err(format!(
                "receipt package_root_name {:?} does not match expected {:?}",
                self.package_root_name,
                order.chromium.package_root_name()
            ));
        }
        if self.framework_name != order.chromium.framework_name() {
            return Err(format!(
                "receipt framework_name {:?} does not match expected {:?}",
                self.framework_name,
                order.chromium.framework_name()
            ));
        }
        if self.identifier != order.chromium.identifier() {
            return Err(format!(
                "receipt identifier {:?} does not match expected {:?}",
                self.identifier,
                order.chromium.identifier()
            ));
        }
        if !is_valid_apple_team_id(&self.team_id) {
            return Err(format!(
                "receipt team_id {:?} is not a valid 10-character Apple Team ID",
                self.team_id
            ));
        }
        if let Some(want_team) = expected_team_id
            && (!is_valid_apple_team_id(want_team) || self.team_id != want_team)
        {
            return Err(format!(
                "receipt team_id {:?} does not match trusted team {want_team:?}",
                self.team_id
            ));
        }
        let expected_ids: Vec<&str> = order.chromium.signed_identifiers().to_vec();
        let got_ids: Vec<&str> = self.signed_identifiers.iter().map(String::as_str).collect();
        if got_ids != expected_ids {
            return Err(format!(
                "receipt signed_identifiers {got_ids:?} do not match expected {expected_ids:?}"
            ));
        }
        if self.upstream_sha256 != order.input.sha256
            || self.upstream_sha256.as_str() != expected_upstream_sha256
        {
            return Err(format!(
                "receipt upstream_sha256 {} does not match pinned upstream SHA-256 {expected_upstream_sha256}",
                self.upstream_sha256
            ));
        }
        if self.bytes == 0 || self.bytes > MAX_CEF_SIGNED_ZIP_BYTES {
            return Err(format!(
                "receipt bytes {} must be within 1..={MAX_CEF_SIGNED_ZIP_BYTES}",
                self.bytes
            ));
        }
        if self.output.bucket != expected_out_bucket {
            return Err(format!(
                "receipt output bucket {:?} does not match expected {expected_out_bucket:?}",
                self.output.bucket
            ));
        }
        if self.output.object != order.output_object {
            return Err(format!(
                "receipt output object {:?} does not match Hub-assigned {:?}",
                self.output.object.as_str(),
                order.output_object.as_str()
            ));
        }
        Ok(())
    }
}

/// Closed union of sealed signing orders carried by [`crate::action::MACOS_APP_SIGN`].
///
/// - [`SignOrder::App`] preserves the exact existing flat [`AppSignOrder`] wire format (keyed by
///   `"bundle"`, zero wire changes for Conn Server).
/// - [`SignOrder::Binary`] carries a flat [`BinarySignOrder`] (keyed by `"binary"`).
/// - [`SignOrder::Chromium`] carries a flat [`ChromiumSignOrder`] (keyed by `"chromium"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignOrder {
    /// macOS `.app` bundle ZIP signing order.
    App(AppSignOrder),
    /// Standalone arm64 macOS executable `tar.gz` signing order.
    Binary(BinarySignOrder),
    /// Standalone arm64 macOS Chromium (CEF) runtime framework `.tar.bz2` -> `.zip` signing order.
    Chromium(ChromiumSignOrder),
}

impl SignOrder {
    /// Validates static policy invariants for whichever signing target this order selects.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic on static policy or metadata violations.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::App(order) => order.validate(),
            Self::Binary(order) => order.validate(),
            Self::Chromium(order) => order.validate(),
        }
    }
}

impl Serialize for SignOrder {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::App(order) => order.serialize(serializer),
            Self::Binary(order) => order.serialize(serializer),
            Self::Chromium(order) => order.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SignOrder {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let Some(map) = value.as_object() else {
            return Err(de::Error::custom("signing order must be a JSON object"));
        };
        let has_bundle = map.contains_key("bundle");
        let has_binary = map.contains_key("binary");
        let has_chromium = map.contains_key("chromium");
        match (has_bundle, has_binary, has_chromium) {
            (true, false, false) => serde_json::from_value(value)
                .map(Self::App)
                .map_err(de::Error::custom),
            (false, true, false) => serde_json::from_value(value)
                .map(Self::Binary)
                .map_err(de::Error::custom),
            (false, false, true) => serde_json::from_value(value)
                .map(Self::Chromium)
                .map_err(de::Error::custom),
            (false, false, false) => Err(de::Error::custom(
                "signing order must specify one of bundle, binary, or chromium",
            )),
            _ => Err(de::Error::custom(
                "signing order must specify exactly one of bundle, binary, or chromium",
            )),
        }
    }
}

/// Closed union of typed receipts returned by [`crate::action::MACOS_APP_SIGN`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignReceipt {
    /// Receipt for a signed macOS `.app` bundle ZIP.
    App(AppSignReceipt),
    /// Receipt for a signed standalone arm64 executable `tar.gz`.
    Binary(BinarySignReceipt),
    /// Receipt for a signed standalone arm64 Chromium (CEF) runtime framework ZIP.
    Chromium(ChromiumSignReceipt),
}

impl Serialize for SignReceipt {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::App(receipt) => receipt.serialize(serializer),
            Self::Binary(receipt) => receipt.serialize(serializer),
            Self::Chromium(receipt) => receipt.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SignReceipt {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let Some(map) = value.as_object() else {
            return Err(de::Error::custom("signing receipt must be a JSON object"));
        };
        let has_bundle = map.contains_key("bundle");
        let has_binary = map.contains_key("binary");
        let has_chromium = map.contains_key("chromium");
        match (has_bundle, has_binary, has_chromium) {
            (true, false, false) => serde_json::from_value(value)
                .map(Self::App)
                .map_err(de::Error::custom),
            (false, true, false) => serde_json::from_value(value)
                .map(Self::Binary)
                .map_err(de::Error::custom),
            (false, false, true) => serde_json::from_value(value)
                .map(Self::Chromium)
                .map_err(de::Error::custom),
            (false, false, false) => Err(de::Error::custom(
                "signing receipt must specify one of bundle, binary, or chromium",
            )),
            _ => Err(de::Error::custom(
                "signing receipt must specify exactly one of bundle, binary, or chromium",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SAMPLE_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SAMPLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const TEST_TEAM_ID: &str = "TEAMID1234";

    fn sample_signed_cef_binding() -> SignedCefRuntimeBinding {
        SignedCefRuntimeBinding::for_pinned(
            Sha256Hex::parse(SAMPLE_SHA).expect("valid sha"),
            148_000_000,
        )
        .expect("valid signed CEF binding")
    }

    fn conn_server_order() -> AppSignOrder {
        AppSignOrder {
            bundle: ApprovedBundle::ConnServer.into(),
            helpers: vec![],
            expected_bundle_id: "dev.hardimpact.conn.server".into(),
            release_version: "1.2.3".into(),
            source_commit: SAMPLE_COMMIT.into(),
            signed_cef_runtime: None,
            input: InputArchive {
                object: ObjectKey::parse("sign-in-00000001").expect("valid key"),
                sha256: Sha256Hex::parse(SAMPLE_SHA).expect("valid sha"),
                bytes: 4096,
                carrier: Carrier::Nats,
            },
            output_object: ObjectKey::parse("sign-out-0000001").expect("valid key"),
        }
    }

    fn conn_mac_order() -> AppSignOrder {
        AppSignOrder {
            bundle: ApprovedBundle::ConnGpui.into(),
            helpers: conn_mac_helpers().into_iter().map(Into::into).collect(),
            expected_bundle_id: "dev.hardimpact.conn".into(),
            release_version: "0.2.0-rc.1".into(),
            signed_cef_runtime: Some(sample_signed_cef_binding()),
            ..conn_server_order()
        }
    }

    fn wrap_helpers(helpers: &[ApprovedHelper]) -> Vec<SignHelperTarget> {
        helpers.iter().copied().map(Into::into).collect()
    }

    fn conn_mac_helpers() -> Vec<ApprovedHelper> {
        vec![
            ApprovedHelper::ConnBrowserPanel,
            ApprovedHelper::ConnDatabaseHelper,
            ApprovedHelper::ConnCefHelper,
            ApprovedHelper::ConnCefRenderer,
        ]
    }

    #[cfg(feature = "macos-signing-plist")]
    #[test]
    fn remote_control_launch_agents_bind_the_installer_commands() {
        use RemoteControlLaunchAgent::{Helper, Service};
        let service = include_str!(
            "../../../apps/remote-control/resources/dev.hardimpact.orbit.remote-control.plist"
        );
        let helper = include_str!(
            "../../../apps/remote-control/macos/Resources/dev.hardimpact.orbit.remote-control.helper.plist"
        );
        for (role, xml, id) in [
            (Service, service, ApprovedBundle::RemoteControl.bundle_id()),
            (
                Helper,
                helper,
                ApprovedHelper::RemoteControlHelper.identifier(),
            ),
        ] {
            assert!(role.accepts(xml.as_bytes()));
            let wrong_label = xml.replacen(id, "com.nckrtl.conn-screen", 1);
            let wrong_association =
                xml.replace(id, "com.nckrtl.conn-screen")
                    .replacen("com.nckrtl.conn-screen", id, 1);
            for bad in [
                wrong_label,
                wrong_association,
                xml.replace(
                    "<key>Label</key>",
                    "<key>Program</key><string>/tmp/ConnScreen</string><key>Label</key>",
                ),
                xml.replace(
                    "<key>Label</key>",
                    "<key>Label</key><string>duplicate</string><key>Label</key>",
                ),
            ] {
                assert!(!role.accepts(bad.as_bytes()));
            }
        }
        assert!(
            !Helper.accepts(
                helper
                    .replace("__APP_PATH__", "&#95;_APP_PATH__")
                    .as_bytes()
            )
        );
        assert!(
            !Service.accepts(
                service
                    .replace("__EXECUTABLE_PATH__", "conn-server")
                    .as_bytes()
            )
        );
        assert!(
            !Helper.accepts(
                helper
                    .replace("orbit-remote-control-helper", "ConnScreen")
                    .as_bytes()
            )
        );
    }

    #[test]
    fn desktop_identity_binds_root_executable_and_all_four_helper_layouts() {
        let bundle = ApprovedBundle::ConnGpui;
        for (root, id, exe, host) in [
            (
                "Commander.app",
                "com.nckrtl.conn",
                "conn-app",
                "Commander CEF Host.app",
            ),
            (
                "Conn GPUI.app",
                "com.nckrtl.conn",
                "conn-app",
                "Commander CEF Host.app",
            ),
            (
                "Conn.app",
                "dev.hardimpact.conn",
                "conn",
                "Conn CEF Host.app",
            ),
        ] {
            for &layout in bundle.helper_layouts() {
                let identity = bundle.identity(root, id, exe, layout).unwrap();
                assert_eq!(
                    identity.main_executable_path(),
                    format!("Contents/MacOS/{exe}")
                );
                assert_eq!(identity.helper_layouts(), bundle.helper_layouts());
                let mut signed = Vec::new();
                for &role in layout {
                    let helper = identity.helper(role).unwrap();
                    signed.push((helper.relative_path, helper.identifier));
                    let leaf = role.relative_path().rsplit('/').next().unwrap();
                    let suffix = leaf.strip_prefix("conn-").unwrap();
                    assert_eq!(helper.identifier, format!("{id}.{suffix}"));
                    let nested = matches!(
                        role,
                        ApprovedHelper::ConnCefHost
                            | ApprovedHelper::ConnCefHostHelper
                            | ApprovedHelper::ConnCefHostRenderer
                    );
                    let prefix = if nested {
                        format!("Contents/Helpers/{host}/")
                    } else {
                        String::new()
                    };
                    assert_eq!(
                        helper.relative_path,
                        format!("{prefix}Contents/MacOS/{leaf}")
                    );
                    assert_eq!(
                        helper.nested_bundle_path.or(helper.containing_bundle_path),
                        nested.then(|| prefix.trim_end_matches('/'))
                    );
                }
                assert_eq!(identity.signed_helper_layout(&signed), Some(layout));
                if exe == "conn" {
                    signed[0].1 = "com.nckrtl.conn.browser-panel";
                    assert!(identity.signed_helper_layout(&signed).is_none());
                }
                let other = if exe == "conn" {
                    ("com.nckrtl.conn", "conn-app")
                } else {
                    ("dev.hardimpact.conn", "conn")
                };
                assert!(bundle.identity(root, other.0, exe, layout).is_none());
                assert!(bundle.identity(root, id, other.1, layout).is_none());
                assert!(bundle.identity(root, other.0, other.1, layout).is_none());
            }
        }
    }

    #[test]
    fn conn_server_and_menu_bar_accept_only_complete_identities() {
        for id in ["com.nckrtl.conn-server", "dev.hardimpact.conn.server"] {
            let order = AppSignOrder {
                expected_bundle_id: id.into(),
                ..conn_server_order()
            };
            order.validate().unwrap();
            assert!(
                ApprovedBundle::ConnServer
                    .identity("Conn Server.app", id, "conn-server", &[])
                    .is_some()
            );
        }
        let orbit = ApprovedBundle::Orbit;
        for exe in ["OrbitApp", "Orbit"] {
            assert!(
                orbit
                    .identity("Orbit.app", "dev.hardimpact.orbit", exe, &[])
                    .is_some()
            );
        }
        assert!(
            orbit
                .identity("Orbit.app", "dev.hardimpact.orbit", "orbit-agent", &[])
                .is_none()
        );
    }

    #[test]
    fn remote_control_requires_its_own_sealed_helper() {
        let mut order = conn_server_order();
        order.bundle = ApprovedBundle::RemoteControl.into();
        order.expected_bundle_id = ApprovedBundle::RemoteControl.bundle_id().into();
        assert!(order.validate().is_err());
        order.helpers.push(ApprovedHelper::ConnBrowserPanel.into());
        assert!(order.validate().is_err());
        order.helpers.clear();
        order
            .helpers
            .push(ApprovedHelper::RemoteControlHelper.into());
        order.validate().unwrap();
        assert_eq!(
            ApprovedBundle::RemoteControl.main_executable_path(),
            "Contents/MacOS/orbit-remote-control"
        );
        let helper = order.helpers[0].as_builtin().unwrap();
        assert_eq!(
            helper.identifier(),
            "dev.hardimpact.orbit.remote-control.helper"
        );
        assert!(helper.is_launchd_helper_bundle());
        assert!(helper.allowed_entitlements().is_empty());
        order.bundle = ApprovedBundle::ConnServer.into();
        order.expected_bundle_id = ApprovedBundle::ConnServer.bundle_id().into();
        assert!(order.validate().is_err());
        conn_server_order().validate().unwrap();
    }

    #[test]
    fn conn_server_and_conn_mac_packaging_inventory_match_contract() {
        assert_eq!(
            ApprovedBundle::ConnServer.designated_requirement(TEST_TEAM_ID),
            r#"anchor apple generic and identifier "dev.hardimpact.conn.server" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "TEAMID1234""#
        );
        assert_eq!(
            ApprovedBundle::ConnServer.source_commit_plist_key(),
            "ConnServerCommit"
        );
        assert_eq!(
            ApprovedBundle::ConnGpui.source_commit_plist_key(),
            "OrbitSourceCommit"
        );
        assert_eq!(ApprovedBundle::ConnServer.icon_name(), "AppIcon");
        assert_eq!(
            ApprovedBundle::ConnServer.icon_relative_path(),
            "Contents/Resources/AppIcon.icns"
        );
        assert!(ApprovedBundle::ConnServer.matches_icon_plist_value("AppIcon"));
        assert!(ApprovedBundle::ConnServer.matches_icon_plist_value("AppIcon.icns"));
        assert!(!ApprovedBundle::ConnServer.matches_icon_plist_value("Conn"));
        assert!(!ApprovedBundle::ConnServer.matches_icon_plist_value("AppIcon.png"));
        assert!(!ApprovedBundle::ConnServer.matches_icon_plist_value("AppIcon.icns.icns"));
        assert!(!ApprovedBundle::ConnServer.matches_icon_plist_value(""));

        assert_eq!(ApprovedBundle::ConnGpui.icon_name(), "Conn");
        assert_eq!(
            ApprovedBundle::ConnGpui.icon_relative_path(),
            "Contents/Resources/Conn.icns"
        );
        assert!(ApprovedBundle::ConnGpui.matches_icon_plist_value("Conn"));
        assert!(ApprovedBundle::ConnGpui.matches_icon_plist_value("Conn.icns"));
        assert!(!ApprovedBundle::ConnGpui.matches_icon_plist_value("AppIcon"));
        assert!(!ApprovedBundle::ConnGpui.matches_icon_plist_value("Conn.png"));
        assert!(!ApprovedBundle::ConnGpui.matches_icon_plist_value(""));

        // The desktop app ships as `Conn.app`; `Commander.app` stays approved for rollback, with
        // no other name for any other bundle.
        assert_eq!(ApprovedBundle::ConnGpui.bundle_name(), "Conn.app");
        assert_eq!(ApprovedBundle::ConnGpui.bundle_id(), "dev.hardimpact.conn");
        assert_eq!(ApprovedBundle::ConnGpui.executable_name(), "conn");
        assert_eq!(
            ApprovedBundle::ConnGpui.main_executable_path(),
            "Contents/MacOS/conn"
        );
        let [_, retained] = ApprovedBundle::ConnGpui.identities() else {
            panic!("Conn.app and the retained Commander.app identity");
        };
        assert_eq!(
            retained.names(),
            &["Commander.app", LEGACY_CONN_GPUI_BUNDLE_NAME]
        );
        assert_eq!(retained.bundle_id(), "com.nckrtl.conn");
        assert_eq!(retained.executable_name(), "conn-app");
        // A manifest without an identifier predates `Conn.app`.
        assert_eq!(
            ApprovedBundle::ConnGpui.unrecorded_bundle_id(),
            "com.nckrtl.conn"
        );
        assert_eq!(LEGACY_CONN_GPUI_BUNDLE_NAME, "Conn GPUI.app");
        assert!(ApprovedBundle::ConnGpui.accepts_bundle_name("Commander.app"));
        assert!(ApprovedBundle::ConnGpui.accepts_bundle_name("Conn GPUI.app"));
        assert!(!ApprovedBundle::ConnGpui.accepts_bundle_name("Conn Dev.app"));
        assert!(ApprovedBundle::ConnGpui.accepts_bundle_name("Conn.app"));
        assert!(!ApprovedBundle::ConnGpui.accepts_bundle_name("commander.app"));
        // Conn Server kept its name, but a manifest without an identifier predates its current one.
        assert_eq!(
            ApprovedBundle::ConnServer.bundle_id(),
            "dev.hardimpact.conn.server"
        );
        assert_eq!(
            ApprovedBundle::ConnServer.unrecorded_bundle_id(),
            "com.nckrtl.conn-server"
        );
        assert_eq!(
            ApprovedBundle::Orbit.unrecorded_bundle_id(),
            ApprovedBundle::Orbit.bundle_id()
        );
        assert_eq!(
            ApprovedBundle::OrbitAgent.unrecorded_bundle_id(),
            "dev.hardimpact.orbit-agent"
        );
        for other in [
            ApprovedBundle::ConnServer,
            ApprovedBundle::OrbitAgent,
            ApprovedBundle::Orbit,
        ] {
            assert!(other.accepts_bundle_name(other.bundle_name()));
            assert!(!other.accepts_bundle_name("Conn GPUI.app"));
            assert!(!other.accepts_bundle_name("Commander.app"));
        }

        assert_eq!(ApprovedBundle::Orbit.bundle_name(), "Orbit.app");
        assert_eq!(ApprovedBundle::Orbit.bundle_id(), "dev.hardimpact.orbit");
        assert_eq!(ApprovedBundle::Orbit.executable_name(), "Orbit");
        assert_eq!(
            ApprovedBundle::Orbit.main_executable_path(),
            "Contents/MacOS/Orbit"
        );
        assert_eq!(
            ApprovedBundle::Orbit.source_commit_plist_key(),
            "OrbitAppCommit"
        );
        assert_eq!(ApprovedBundle::Orbit.icon_name(), "Orbit");
        assert_eq!(
            ApprovedBundle::Orbit.icon_relative_path(),
            "Contents/Resources/Orbit.icns"
        );
        assert!(ApprovedBundle::Orbit.matches_icon_plist_value("Orbit"));
        assert!(ApprovedBundle::Orbit.matches_icon_plist_value("Orbit.icns"));
        assert!(!ApprovedBundle::Orbit.matches_icon_plist_value("AppIcon"));
        assert!(!ApprovedBundle::Orbit.matches_icon_plist_value("Orbit.png"));
        assert!(ApprovedBundle::Orbit.permitted_helpers().is_empty());
        assert!(ApprovedBundle::Orbit.allowed_entitlements().is_empty());
        assert!(ApprovedBundle::Orbit.is_release_signing_enabled());
        assert!(!ApprovedBundle::Orbit.requires_signed_cef_runtime());
        assert!(
            ApprovedBundle::Orbit
                .cef_distribution_plist_keys()
                .is_none()
        );
        assert_eq!(
            serde_json::to_value(ApprovedBundle::Orbit).unwrap(),
            serde_json::json!("orbit")
        );
        assert_eq!(
            ApprovedBundle::Orbit.designated_requirement(TEST_TEAM_ID),
            r#"anchor apple generic and identifier "dev.hardimpact.orbit" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "TEAMID1234""#
        );

        let orbit_order = AppSignOrder {
            bundle: ApprovedBundle::Orbit.into(),
            helpers: Vec::new(),
            expected_bundle_id: "dev.hardimpact.orbit".into(),
            release_version: "0.1.0".into(),
            signed_cef_runtime: None,
            ..conn_server_order()
        };
        orbit_order.validate().expect("valid orbit signing order");

        let mut orbit_with_helper = orbit_order.clone();
        orbit_with_helper.helpers = vec![ApprovedHelper::ConnBrowserPanel.into()];
        assert!(orbit_with_helper.validate().is_err());

        let mut orbit_with_cef = orbit_order.clone();
        orbit_with_cef.signed_cef_runtime = Some(sample_signed_cef_binding());
        assert!(orbit_with_cef.validate().is_err());

        let orbit_receipt = AppSignReceipt {
            bundle: ApprovedBundle::Orbit.into(),
            bundle_id: "dev.hardimpact.orbit".into(),
            team_id: TEST_TEAM_ID.into(),
            signed_helpers: Vec::new(),
            signed_cef_runtime: None,
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("valid sha"),
            bytes: 2_000_000,
            output: OutputObjectRef {
                bucket: "orbit-out-signer-mac".into(),
                object: orbit_order.output_object.clone(),
            },
        };
        orbit_receipt
            .validate_against(&orbit_order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
            .expect("valid orbit signing receipt");

        assert!(ApprovedBundle::ConnServer.is_release_signing_enabled());
        assert!(ApprovedBundle::ConnGpui.is_release_signing_enabled());
        assert!(!ApprovedBundle::ConnServer.requires_signed_cef_runtime());
        assert!(ApprovedBundle::ConnGpui.requires_signed_cef_runtime());
        assert!(
            ApprovedBundle::ConnServer
                .cef_distribution_plist_keys()
                .is_none()
        );

        // Conn packaging inventory: exactly the legacy 4 flat helpers or the nested CEF host
        // layout; only the CEF renderers get allow-jit, zero entitlements everywhere else,
        // library validation never disabled.
        assert_eq!(
            ApprovedBundle::ConnGpui.helper_layouts(),
            &[
                &[
                    ApprovedHelper::ConnBrowserPanel,
                    ApprovedHelper::ConnDatabaseHelper,
                    ApprovedHelper::ConnCefHelper,
                    ApprovedHelper::ConnCefRenderer,
                ][..],
                &[
                    ApprovedHelper::ConnBrowserPanel,
                    ApprovedHelper::ConnDatabaseHelper,
                    ApprovedHelper::ConnCefHelper,
                    ApprovedHelper::ConnCefRenderer,
                    ApprovedHelper::ConnPanelService,
                ][..],
                &[
                    ApprovedHelper::ConnBrowserPanel,
                    ApprovedHelper::ConnDatabaseHelper,
                    ApprovedHelper::ConnCefHostHelper,
                    ApprovedHelper::ConnCefHostRenderer,
                    ApprovedHelper::ConnCefHost,
                ][..],
                &[
                    ApprovedHelper::ConnBrowserPanel,
                    ApprovedHelper::ConnDatabaseHelper,
                    ApprovedHelper::ConnPanelService,
                    ApprovedHelper::ConnCefHostHelper,
                    ApprovedHelper::ConnCefHostRenderer,
                    ApprovedHelper::ConnCefHost,
                ][..],
            ]
        );
        assert_eq!(
            ApprovedBundle::ConnGpui
                .identical_presign_helper_pairs_in(CONN_MAC_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS)
                .collect::<Vec<_>>(),
            vec![(
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
            )]
        );
        assert_eq!(
            ApprovedBundle::ConnGpui
                .identical_presign_helper_pairs_in(
                    CONN_MAC_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS
                )
                .collect::<Vec<_>>(),
            vec![(
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
            )]
        );
        assert!(
            ApprovedBundle::ConnGpui
                .identical_presign_helper_pairs()
                .iter()
                .all(|(first, second)| *first != ApprovedHelper::ConnPanelService
                    && *second != ApprovedHelper::ConnPanelService),
            "conn-panel-service never shares pre-sign bytes with another helper"
        );
        // The panel service is an optional outer flat executable with zero entitlements.
        assert_eq!(
            ApprovedHelper::ConnPanelService.relative_path(),
            "Contents/MacOS/conn-panel-service"
        );
        assert_eq!(
            ApprovedHelper::ConnPanelService.identifier(),
            "dev.hardimpact.conn.panel-service"
        );
        assert!(
            ApprovedHelper::ConnPanelService
                .allowed_entitlements()
                .is_empty()
        );
        assert_eq!(ApprovedHelper::ConnPanelService.nested_bundle_path(), None);
        assert_eq!(
            ApprovedHelper::ConnPanelService.containing_bundle_path(),
            None
        );
        assert!(!ApprovedHelper::ConnPanelService.is_launchd_helper_bundle());
        assert_eq!(
            ApprovedHelper::ConnPanelService.designated_requirement(TEST_TEAM_ID),
            designated_requirement_for("dev.hardimpact.conn.panel-service", TEST_TEAM_ID)
        );
        assert!(ApprovedHelper::ConnCefRenderer < ApprovedHelper::ConnPanelService);
        assert!(ApprovedHelper::ConnPanelService < ApprovedHelper::ConnCefHostHelper);
        assert_eq!(
            ApprovedBundle::ConnGpui
                .identical_presign_helper_pairs_in(CONN_MAC_FLAT_CEF_HELPERS)
                .collect::<Vec<_>>(),
            vec![(
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
            )]
        );
        assert_eq!(
            ApprovedBundle::ConnGpui
                .identical_presign_helper_pairs_in(CONN_MAC_NESTED_CEF_HOST_HELPERS)
                .collect::<Vec<_>>(),
            vec![(
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
            )]
        );
        // Inside-out signing order follows the enum order: nested CEF helpers before the host
        // bundle that seals them.
        for layout in ApprovedBundle::ConnGpui.helper_layouts() {
            let mut sorted = layout.to_vec();
            sorted.sort();
            assert_eq!(&sorted, layout, "layout listed in inside-out signing order");
        }
        assert_eq!(
            ApprovedHelper::ConnCefHost.nested_bundle_path(),
            Some("Contents/Helpers/Conn CEF Host.app")
        );
        assert_eq!(
            ApprovedHelper::ConnCefHost.relative_path(),
            "Contents/Helpers/Conn CEF Host.app/Contents/MacOS/conn-cef-host"
        );
        assert_eq!(
            ApprovedHelper::ConnCefHost.identifier(),
            "dev.hardimpact.conn.cef-host"
        );
        assert!(
            ApprovedHelper::ConnCefHost
                .allowed_entitlements()
                .is_empty()
        );
        assert!(!ApprovedHelper::ConnCefHost.is_launchd_helper_bundle());
        assert_eq!(
            ApprovedHelper::ConnCefHostHelper.relative_path(),
            "Contents/Helpers/Conn CEF Host.app/Contents/MacOS/conn-cef-helper"
        );
        assert_eq!(
            ApprovedHelper::ConnCefHostHelper.identifier(),
            "dev.hardimpact.conn.cef-helper"
        );
        assert!(
            ApprovedHelper::ConnCefHostHelper
                .allowed_entitlements()
                .is_empty()
        );
        assert_eq!(
            ApprovedHelper::ConnCefHostRenderer.relative_path(),
            "Contents/Helpers/Conn CEF Host.app/Contents/MacOS/conn-cef-renderer"
        );
        assert_eq!(
            ApprovedHelper::ConnCefHostRenderer.identifier(),
            "dev.hardimpact.conn.cef-renderer"
        );
        assert_eq!(
            ApprovedHelper::ConnCefHostRenderer.allowed_entitlements(),
            &[ALLOW_JIT_ENTITLEMENT]
        );
        for helper in [
            ApprovedHelper::ConnCefHostHelper,
            ApprovedHelper::ConnCefHostRenderer,
        ] {
            assert_eq!(helper.nested_bundle_path(), None);
            assert_eq!(
                helper.containing_bundle_path(),
                Some(CONN_MAC_CEF_HOST_BUNDLE_PATH)
            );
        }
        assert_eq!(
            ApprovedHelper::ConnCefHelper.relative_path(),
            "Contents/MacOS/conn-cef-helper"
        );
        assert_eq!(
            ApprovedHelper::ConnCefHelper.identifier(),
            "dev.hardimpact.conn.cef-helper"
        );
        assert_eq!(
            ApprovedHelper::ConnCefRenderer.relative_path(),
            "Contents/MacOS/conn-cef-renderer"
        );
        assert_eq!(
            ApprovedHelper::ConnCefRenderer.identifier(),
            "dev.hardimpact.conn.cef-renderer"
        );
        assert!(
            ApprovedHelper::ConnBrowserPanel
                .allowed_entitlements()
                .is_empty()
        );
        assert!(
            ApprovedHelper::ConnDatabaseHelper
                .allowed_entitlements()
                .is_empty()
        );
        assert!(
            ApprovedHelper::ConnCefHelper
                .allowed_entitlements()
                .is_empty()
        );
        assert_eq!(
            ApprovedHelper::ConnCefRenderer.allowed_entitlements(),
            &[ALLOW_JIT_ENTITLEMENT]
        );
        assert!(ApprovedBundle::ConnGpui.allowed_entitlements().is_empty());
        assert!(ApprovedBundle::ConnServer.allowed_entitlements().is_empty());
        assert!(
            ApprovedBinary::DarwinAgent
                .allowed_entitlements()
                .is_empty()
        );
        assert!(
            ApprovedChromium::CefFrameworkArm64
                .allowed_entitlements()
                .is_empty()
        );

        let plist_keys = ApprovedBundle::ConnGpui
            .cef_distribution_plist_keys()
            .expect("Conn pins official signed CEF distribution keys");
        assert_eq!(plist_keys.version, "OrbitCefVersion");
        assert_eq!(plist_keys.archive_sha256, "OrbitCefArchiveSha256");
        assert_eq!(plist_keys.archive_bytes, "OrbitCefArchiveBytes");
    }

    #[test]
    fn valid_orders_round_trip_and_validate() {
        let conn_server = conn_server_order();
        conn_server.validate().expect("Conn Server order valid");
        let wire = serde_json::to_value(&conn_server).expect("serialize");
        assert!(
            wire.get("signed_cef_runtime").is_none(),
            "Conn Server wire JSON must omit signed_cef_runtime"
        );
        let back: AppSignOrder = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(back, conn_server);

        let conn = conn_mac_order();
        conn.validate()
            .expect("conn_gpui order valid with exact 4 helpers and signed CEF binding");
        let nested = AppSignOrder {
            helpers: wrap_helpers(CONN_MAC_NESTED_CEF_HOST_HELPERS),
            ..conn_mac_order()
        };
        nested
            .validate()
            .expect("conn_gpui order valid with nested CEF host layout");
        let nested_wire = serde_json::to_value(&nested).expect("serialize nested order");
        assert_eq!(
            nested_wire["helpers"],
            json!([
                "conn_browser_panel",
                "conn_database_helper",
                "conn_cef_host_helper",
                "conn_cef_host_renderer",
                "conn_cef_host"
            ])
        );
        let nested_back: AppSignOrder =
            serde_json::from_value(nested_wire).expect("deserialize nested order");
        assert_eq!(nested_back, nested);
        for (layout, wire_helpers) in [
            (
                CONN_MAC_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
                json!([
                    "conn_browser_panel",
                    "conn_database_helper",
                    "conn_cef_helper",
                    "conn_cef_renderer",
                    "conn_panel_service"
                ]),
            ),
            (
                CONN_MAC_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS,
                json!([
                    "conn_browser_panel",
                    "conn_database_helper",
                    "conn_panel_service",
                    "conn_cef_host_helper",
                    "conn_cef_host_renderer",
                    "conn_cef_host"
                ]),
            ),
        ] {
            let order = AppSignOrder {
                helpers: wrap_helpers(layout),
                ..conn_mac_order()
            };
            order
                .validate()
                .expect("conn_gpui order valid with optional conn-panel-service layout");
            let wire = serde_json::to_value(&order).expect("serialize panel service order");
            assert_eq!(wire["helpers"], wire_helpers);
            let back: AppSignOrder = serde_json::from_value(wire).expect("deserialize");
            assert_eq!(back, order);
            let builtin_helpers: Vec<ApprovedHelper> = order
                .helpers
                .iter()
                .filter_map(SignHelperTarget::as_builtin)
                .collect();
            assert_eq!(
                ApprovedBundle::ConnGpui.helper_layout(&builtin_helpers),
                Ok(layout)
            );
        }
        // Layout order in the order payload does not matter.
        let mut reversed = nested.clone();
        reversed.helpers.reverse();
        reversed
            .validate()
            .expect("helper order is not significant");
        let conn_wire = serde_json::to_value(&conn).expect("serialize commander");
        let cef_keys: BTreeSet<&str> = conn_wire["signed_cef_runtime"]
            .as_object()
            .expect("signed_cef_runtime object")
            .keys()
            .map(String::as_str)
            .collect();
        let expected_cef_keys: BTreeSet<&str> =
            SIGNED_CEF_RUNTIME_BINDING_FIELDS.iter().copied().collect();
        assert_eq!(cef_keys, expected_cef_keys);
        let conn_back: AppSignOrder = serde_json::from_value(conn_wire).expect("deserialize");
        assert_eq!(conn_back, conn);
    }

    #[test]
    fn signed_cef_runtime_binding_rejects_bad_version_platform_upstream_placeholder_and_bounds() {
        let valid = sample_signed_cef_binding();
        valid.validate().expect("valid pinned binding");
        assert_eq!(
            valid.signed_release_url().as_deref(),
            Some(CEF_SIGNED_RELEASE_URL)
        );

        let mut bad_ver = valid.clone();
        bad_ver.cef_version = "156.0.99".into();
        assert!(bad_ver.validate().is_err());

        let mut bad_plat = valid.clone();
        bad_plat.platform = "macosx64".into();
        assert!(bad_plat.validate().is_err());

        let mut upstream = valid.clone();
        upstream.archive_sha256 = Sha256Hex::parse(CEF_UPSTREAM_SHA256).expect("sha");
        assert!(
            upstream.validate().is_err(),
            "unsigned upstream tarball digest must be rejected"
        );

        for ch in ['0', 'f', 'a'] {
            let mut placeholder = valid.clone();
            placeholder.archive_sha256 = Sha256Hex::parse(&ch.to_string().repeat(64)).expect("hex");
            assert!(
                placeholder.validate().is_err(),
                "uniform placeholder digest {ch}x64 must be rejected"
            );
        }

        for bad_bytes in [
            0,
            CEF_UPSTREAM_BYTES,
            MIN_CEF_SIGNED_ZIP_BYTES - 1,
            MAX_CEF_SIGNED_ZIP_BYTES + 1,
        ] {
            let mut bad_size = valid.clone();
            bad_size.archive_bytes = bad_bytes;
            assert!(
                bad_size.validate().is_err(),
                "out-of-bounds signed ZIP size {bad_bytes} must be rejected"
            );
        }

        // Exact inclusive boundary values match existing signing/download bounds.
        SignedCefRuntimeBinding::for_pinned(valid.archive_sha256.clone(), MIN_CEF_SIGNED_ZIP_BYTES)
            .expect("MIN_CEF_SIGNED_ZIP_BYTES allowed");
        SignedCefRuntimeBinding::for_pinned(valid.archive_sha256.clone(), MAX_CEF_SIGNED_ZIP_BYTES)
            .expect("MAX_CEF_SIGNED_ZIP_BYTES allowed");

        // Unknown fields on SignedCefRuntimeBinding are denied.
        let mut wire = serde_json::to_value(&valid).expect("serialize");
        wire["url"] = json!("https://evil.test/cef.zip");
        assert!(serde_json::from_value::<SignedCefRuntimeBinding>(wire).is_err());

        // Conn order without signed_cef_runtime is rejected; Conn Server order with one is rejected.
        let mut missing_cef = conn_mac_order();
        missing_cef.signed_cef_runtime = None;
        assert!(missing_cef.validate().is_err());

        let mut conn_server_with_cef = conn_server_order();
        conn_server_with_cef.signed_cef_runtime = Some(valid);
        assert!(conn_server_with_cef.validate().is_err());
    }

    #[test]
    fn rejects_mismatched_bundle_id_bad_release_metadata_incomplete_or_duplicate_helpers_and_bad_sizes()
     {
        let mut wrong_id = conn_server_order();
        wrong_id.expected_bundle_id = "com.nckrtl.conn".into();
        assert!(wrong_id.validate().is_err());

        for bad_version in ["", "1.2", "01.2.3", "1.2.3-", "1.2.3+meta", "v1.2.3"] {
            let mut order = conn_server_order();
            order.release_version = bad_version.into();
            assert!(order.validate().is_err(), "bad version {bad_version:?}");
        }

        for bad_commit in [
            "",
            "abc1234",
            "0123456789ABCDEF0123456789abcdef01234567",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            let mut order = conn_server_order();
            order.source_commit = bad_commit.into();
            assert!(order.validate().is_err(), "bad commit {bad_commit:?}");
        }

        let mut bad_helper = conn_server_order();
        bad_helper.helpers = vec![ApprovedHelper::ConnBrowserPanel.into()];
        assert!(bad_helper.validate().is_err());

        // Conn MUST carry exactly one approved layout; missing, extra, or mixed helpers are
        // rejected.
        for incomplete in [
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHost,
            ],
            // Mixed: flat CEF helpers plus the nested host.
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::ConnCefHost,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
                ApprovedHelper::ConnCefHost,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefHostRenderer,
                ApprovedHelper::ConnCefHost,
            ],
            vec![],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
            ],
            vec![
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
            ],
            // conn-panel-service alone, or with an incomplete or mixed layout.
            vec![ApprovedHelper::ConnPanelService],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnPanelService,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnPanelService,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnPanelService,
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::ConnPanelService,
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
                ApprovedHelper::ConnCefHost,
            ],
        ] {
            let order = AppSignOrder {
                helpers: wrap_helpers(&incomplete),
                ..conn_mac_order()
            };
            assert!(
                order.validate().is_err(),
                "incomplete Conn helpers {incomplete:?} must be rejected"
            );
        }

        let dup_helper = AppSignOrder {
            bundle: ApprovedBundle::ConnGpui.into(),
            helpers: wrap_helpers(&[
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::ConnCefRenderer,
            ]),
            expected_bundle_id: "dev.hardimpact.conn".into(),
            ..conn_server_order()
        };
        assert!(dup_helper.validate().is_err());
        let dup_panel_service = AppSignOrder {
            helpers: wrap_helpers(&[
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::ConnPanelService,
                ApprovedHelper::ConnPanelService,
            ]),
            ..conn_mac_order()
        };
        assert!(dup_panel_service.validate().is_err());
        let conn_server_panel_service = AppSignOrder {
            helpers: wrap_helpers(&[ApprovedHelper::ConnPanelService]),
            ..conn_server_order()
        };
        assert!(conn_server_panel_service.validate().is_err());

        let mut zero_bytes = conn_server_order();
        zero_bytes.input.bytes = 0;
        assert!(zero_bytes.validate().is_err());

        let mut too_large = conn_server_order();
        too_large.input.bytes = MAX_ARCHIVE_BYTES + 1;
        assert!(too_large.validate().is_err());
    }

    #[test]
    fn rejects_invalid_target_ids_unknown_fields_bad_digests_and_bad_object_keys() {
        for invalid_target in ["", "../escape", "UPPER", "a..b", "-dash", "bad space"] {
            let wire = json!({
                "bundle": invalid_target,
                "expected_bundle_id": "com.example.acme",
                "release_version": "1.0.0",
                "source_commit": SAMPLE_COMMIT,
                "input": {
                    "object": "sign-in-00000001",
                    "sha256": SAMPLE_SHA,
                    "bytes": 100
                },
                "output_object": "sign-out-0000001"
            });
            assert!(
                serde_json::from_value::<AppSignOrder>(wire).is_err(),
                "bundle {invalid_target:?} must be rejected"
            );
        }

        let unknown_field = json!({
            "bundle": "station",
            "expected_bundle_id": "dev.hardimpact.conn.server",
            "release_version": "1.2.3",
            "source_commit": SAMPLE_COMMIT,
            "input": {
                "object": "sign-in-00000001",
                "sha256": SAMPLE_SHA,
                "bytes": 100
            },
            "output_object": "sign-out-0000001",
            "signing_flags": "--entitlements /tmp/evil.plist"
        });
        assert!(serde_json::from_value::<AppSignOrder>(unknown_field).is_err());

        let missing_metadata = json!({
            "bundle": "station",
            "expected_bundle_id": "dev.hardimpact.conn.server",
            "input": {
                "object": "sign-in-00000001",
                "sha256": SAMPLE_SHA,
                "bytes": 100
            },
            "output_object": "sign-out-0000001"
        });
        assert!(serde_json::from_value::<AppSignOrder>(missing_metadata).is_err());

        assert!(Sha256Hex::parse("abc").is_none());
        assert!(Sha256Hex::parse(&"g".repeat(64)).is_none());
        assert_eq!(
            Sha256Hex::parse(&SAMPLE_SHA.to_ascii_uppercase())
                .expect("uppercase hex normalized")
                .as_str(),
            SAMPLE_SHA
        );

        assert!(ObjectKey::parse("short").is_none());
        assert!(ObjectKey::parse("../escape-key").is_none());
        assert!(ObjectKey::parse("bad.dot.token").is_none());
        assert!(ObjectKey::parse("valid_key-01").is_some());
    }

    #[test]
    fn receipt_round_trips() {
        let order = conn_server_order();
        let receipt = AppSignReceipt {
            bundle: ApprovedBundle::ConnServer.into(),
            bundle_id: "dev.hardimpact.conn.server".into(),
            team_id: TEST_TEAM_ID.into(),
            signed_helpers: vec![],
            signed_cef_runtime: None,
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
            bytes: 123_456,
            output: OutputObjectRef {
                bucket: "orbit-out-signer-mac".into(),
                object: ObjectKey::parse("sign-out-0000001").expect("key"),
            },
        };
        receipt
            .validate_against(&order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
            .expect("Conn Server receipt validates");
        let wire = serde_json::to_value(&receipt).expect("serialize");
        assert!(
            wire.get("signed_cef_runtime").is_none(),
            "Conn Server receipt wire JSON must omit signed_cef_runtime"
        );
        let conn_server_keys: BTreeSet<&str> = wire
            .as_object()
            .expect("receipt object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            conn_server_keys,
            APP_RECEIPT_FIELDS.iter().copied().collect::<BTreeSet<_>>()
        );
        let back: AppSignReceipt = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(back, receipt);

        let conn_server = ApprovedBundle::ConnServer;
        assert!(conn_server.permitted_helpers().is_empty());
        assert_eq!(conn_server.helper_layouts(), &[&[][..]]);
        let mut legacy_order = order.clone();
        legacy_order.helpers = serde_json::from_str(r#"["factory_portal"]"#).unwrap();
        assert!(legacy_order.validate().is_err());
        let mut legacy_wire = serde_json::to_value(&receipt).unwrap();
        legacy_wire["signed_helpers"] = serde_json::json!(["factory_portal"]);
        let legacy: AppSignReceipt = serde_json::from_value(legacy_wire).unwrap();
        for order in [&legacy_order, &order] {
            assert!(
                legacy
                    .validate_against(order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                    .is_err(),
                "the retired helper is approved nowhere"
            );
        }

        // Conn Server receipt carrying signed_cef_runtime is rejected.
        let mut bad_conn_server_receipt = receipt;
        bad_conn_server_receipt.signed_cef_runtime = Some(sample_signed_cef_binding());
        assert!(
            bad_conn_server_receipt
                .validate_against(&order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );

        // Conn receipt requires matching signed_cef_runtime.
        let cmd_order = conn_mac_order();
        let cmd_receipt = AppSignReceipt {
            bundle: ApprovedBundle::ConnGpui.into(),
            bundle_id: "dev.hardimpact.conn".into(),
            team_id: TEST_TEAM_ID.into(),
            signed_helpers: wrap_helpers(&conn_mac_helpers()),
            signed_cef_runtime: Some(sample_signed_cef_binding()),
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
            bytes: 234_567,
            output: OutputObjectRef {
                bucket: "orbit-out-signer-mac".into(),
                object: cmd_order.output_object.clone(),
            },
        };
        cmd_receipt
            .validate_against(&cmd_order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
            .expect("Conn receipt validates");
        let cmd_wire = serde_json::to_value(&cmd_receipt).expect("serialize Conn receipt");
        let cmd_keys: BTreeSet<&str> = cmd_wire
            .as_object()
            .expect("Conn receipt object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            cmd_keys,
            CONN_MAC_APP_RECEIPT_FIELDS
                .iter()
                .copied()
                .collect::<BTreeSet<_>>()
        );
        let cmd_back: AppSignReceipt =
            serde_json::from_value(cmd_wire).expect("deserialize Conn receipt");
        assert_eq!(cmd_back, cmd_receipt);

        // Nested CEF host receipts validate only against a nested order, never across layouts.
        let nested_order = AppSignOrder {
            helpers: wrap_helpers(CONN_MAC_NESTED_CEF_HOST_HELPERS),
            ..cmd_order.clone()
        };
        let nested_receipt = AppSignReceipt {
            signed_helpers: wrap_helpers(CONN_MAC_NESTED_CEF_HOST_HELPERS),
            ..cmd_receipt.clone()
        };
        nested_receipt
            .validate_against(&nested_order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
            .expect("nested CEF host receipt validates");
        assert!(
            nested_receipt
                .validate_against(&cmd_order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );
        assert!(
            cmd_receipt
                .validate_against(&nested_order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );
        // Receipts bind exactly one of the four Conn layouts: each validates only against an
        // order for the same layout, so a receipt that adds or drops conn-panel-service is refused.
        let layouts = ApprovedBundle::ConnGpui.helper_layouts();
        for &order_layout in layouts {
            let order = AppSignOrder {
                helpers: wrap_helpers(order_layout),
                ..cmd_order.clone()
            };
            for &receipt_layout in layouts {
                let receipt = AppSignReceipt {
                    signed_helpers: wrap_helpers(receipt_layout),
                    ..cmd_receipt.clone()
                };
                assert_eq!(
                    receipt
                        .validate_against(&order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                        .is_ok(),
                    order_layout == receipt_layout,
                    "receipt {receipt_layout:?} against order {order_layout:?}"
                );
            }
        }
        let mixed_order = AppSignOrder {
            helpers: wrap_helpers(
                &[CONN_MAC_FLAT_CEF_HELPERS, &[ApprovedHelper::ConnCefHost]].concat(),
            ),
            ..cmd_order.clone()
        };
        assert!(mixed_order.validate().is_err());

        let mut missing_cmd_cef = cmd_receipt.clone();
        missing_cmd_cef.signed_cef_runtime = None;
        assert!(
            missing_cmd_cef
                .validate_against(&cmd_order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );

        let mut wrong_cmd_cef = cmd_receipt;
        wrong_cmd_cef.signed_cef_runtime = Some(
            SignedCefRuntimeBinding::for_pinned(
                Sha256Hex::parse(
                    "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210",
                )
                .expect("sha"),
                148_000_000,
            )
            .expect("binding"),
        );
        assert!(
            wrong_cmd_cef
                .validate_against(&cmd_order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );
    }

    fn darwin_agent_order() -> BinarySignOrder {
        BinarySignOrder {
            binary: ApprovedBinary::DarwinAgent.into(),
            expected_identifier: ORBIT_AGENT_IDENTIFIER.into(),
            source_commit: SAMPLE_COMMIT.into(),
            input: InputArchive {
                object: ObjectKey::parse("sign-in-00000002").expect("valid key"),
                sha256: Sha256Hex::parse(SAMPLE_SHA).expect("valid sha"),
                bytes: 8192,
                carrier: Carrier::Nats,
            },
            output_object: ObjectKey::parse("sign-out-0000002").expect("valid key"),
        }
    }

    fn chromium_order() -> ChromiumSignOrder {
        ChromiumSignOrder {
            chromium: ApprovedChromium::CefFrameworkArm64,
            cef_version: CEF_VERSION.into(),
            platform: CEF_PLATFORM.into(),
            expected_identifier: CEF_FRAMEWORK_IDENTIFIER.into(),
            source_commit: SAMPLE_COMMIT.into(),
            input: InputArchive {
                object: ObjectKey::parse("sign-in-00000003").expect("valid key"),
                sha256: Sha256Hex::parse(CEF_UPSTREAM_SHA256).expect("pinned sha"),
                bytes: CEF_UPSTREAM_BYTES,
                carrier: Carrier::Nats,
            },
            output_object: ObjectKey::parse("sign-out-0000003").expect("valid key"),
        }
    }

    /// A stored receipt, a policy file or the other side of a rolling update may still use the former names. They parse to
    /// the same target and are written back under the present one; the retired helper is no built-in any more.
    #[test]
    fn former_target_names_are_read_and_never_written() {
        for (former, present) in [
            ("station", "conn_server"),
            ("conn_gpui", "conn_gpui"),
            ("orbit_agent", "orbit_agent"),
        ] {
            let bundle: ApprovedBundle = serde_json::from_value(json!(former)).unwrap();
            assert_eq!(serde_json::to_value(bundle).unwrap(), json!(present));
            assert_eq!(
                (bundle.wire_name(), bundle.former_wire_name()),
                (present, former)
            );
            let target: SignBundleTarget = serde_json::from_value(json!(former)).unwrap();
            assert_eq!(serde_json::to_value(&target).unwrap(), json!(present));
            assert!(same_signing_target(former, present));
        }
        let binary: SignBinaryTarget = serde_json::from_value(json!("darwin_technician")).unwrap();
        assert_eq!(
            serde_json::to_value(&binary).unwrap(),
            json!("darwin_agent")
        );
        assert!(same_signing_target("darwin_technician", "darwin_agent"));
        assert!(same_signing_target("acme-app", "acme-app"));
        assert!(!same_signing_target("acme-app", "acme-cli"));
        assert!(!same_signing_target("conn_server", "conn_gpui"));

        let retired = SignHelperTarget::parse("factory_portal").unwrap();
        assert_eq!(retired.as_builtin(), None);
        let order = AppSignOrder {
            helpers: vec![retired],
            ..conn_server_order()
        };
        assert!(order.validate().is_err());
    }

    #[test]
    fn darwin_agent_policy_and_designated_requirement_match_contract() {
        assert_eq!(ApprovedBinary::DarwinAgent.binary_name(), "orbit-agent");
        assert_eq!(
            ApprovedBinary::DarwinAgent.identifier(),
            "dev.hardimpact.orbit.agent"
        );
        assert!(ApprovedBinary::DarwinAgent.is_release_signing_enabled());
        assert_eq!(
            ApprovedBinary::DarwinAgent.designated_requirement(TEST_TEAM_ID),
            r#"anchor apple generic and identifier "dev.hardimpact.orbit.agent" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "TEAMID1234""#
        );
    }

    #[test]
    fn chromium_policy_constants_and_static_release_url_match_contract() {
        let target = ApprovedChromium::CefFrameworkArm64;
        assert_eq!(target.cef_version(), CEF_VERSION);
        assert_eq!(target.platform(), CEF_PLATFORM);
        assert_eq!(target.upstream_sha256(), CEF_UPSTREAM_SHA256);
        assert_eq!(target.upstream_bytes(), CEF_UPSTREAM_BYTES);
        assert_eq!(target.release_tag(), "cef-156.0.26-g8ea0c73");
        assert_eq!(target.asset_name(), "conn-cef-macos-arm64.zip");
        assert_eq!(
            target.signed_release_url(),
            "https://github.com/hardimpactdev/orbit/releases/download/cef-156.0.26-g8ea0c73/conn-cef-macos-arm64.zip"
        );
        assert_eq!(
            target.package_root_name(),
            "conn-cef-156.0.26+g8ea0c73+chromium-156.0.8078.88-macosarm64"
        );
        assert_eq!(target.framework_name(), CEF_FRAMEWORK_NAME);
        assert_eq!(
            target.redistribution_notices(),
            &[
                "notices/LICENSE.txt",
                "notices/CREDITS.html",
                "notices/README.txt"
            ]
        );
        assert_eq!(
            CEF_SIGN_SCRIPT_REL_PATH,
            "conn/apps/gpui/scripts/mini_sign_chromium_runtime.py"
        );
        assert_eq!(MAX_CEF_SIGNED_ZIP_BYTES, 256 * 1024 * 1024);
        assert_eq!(MAX_CEF_EXTRACTED_BYTES, 512 * 1024 * 1024);
        assert_eq!(MAX_CEF_ARCHIVE_ENTRIES, 2_048);
        assert_eq!(target.identifier(), CEF_FRAMEWORK_IDENTIFIER);
        assert_eq!(
            target.signed_identifiers(),
            CEF_FRAMEWORK_NATIVE_IDENTIFIERS
        );
        assert!(target.is_release_signing_enabled());
        assert!(
            ApprovedBundle::ConnGpui.requires_signed_cef_runtime(),
            "Conn activation stays gated on a Hub-verified signed CEF runtime binding"
        );
        assert_eq!(
            target.designated_requirement(TEST_TEAM_ID),
            r#"anchor apple generic and identifier "org.cef.framework" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "TEAMID1234""#
        );
        assert_eq!(
            cef_signed_release_url(APPROVED_SIGNING_REPOSITORY, CEF_VERSION, CEF_PLATFORM),
            Some(CEF_SIGNED_RELEASE_URL.to_owned())
        );
        assert_eq!(
            cef_signed_release_url("evil/orbit", CEF_VERSION, CEF_PLATFORM),
            None
        );
        assert_eq!(
            cef_signed_release_url(APPROVED_SIGNING_REPOSITORY, "156.0.99", CEF_PLATFORM),
            None
        );
        assert_eq!(
            cef_signed_release_url(APPROVED_SIGNING_REPOSITORY, CEF_VERSION, "macosx64"),
            None
        );
    }

    #[test]
    fn sign_order_preserves_conn_server_binary_and_round_trips_chromium() {
        let conn_server = conn_server_order();
        let flat_conn_server = serde_json::to_value(&conn_server).expect("serialize app order");
        let wrapped_conn_server =
            serde_json::to_value(SignOrder::App(conn_server.clone())).expect("serialize union app");
        assert_eq!(
            wrapped_conn_server, flat_conn_server,
            "SignOrder::App must preserve exact Conn Server wire JSON"
        );
        let decoded_conn_server: SignOrder =
            serde_json::from_value(flat_conn_server).expect("deserialize station");
        assert_eq!(decoded_conn_server, SignOrder::App(conn_server));

        let binary = darwin_agent_order();
        binary.validate().expect("binary order valid");
        let wire = serde_json::to_value(SignOrder::Binary(binary.clone()))
            .expect("serialize binary order");
        assert_eq!(wire["binary"], json!("darwin_agent"));
        assert_eq!(
            wire["expected_identifier"],
            json!("dev.hardimpact.orbit.agent")
        );
        assert!(wire.get("bundle").is_none());
        assert!(wire.get("chromium").is_none());
        assert!(wire.get("release_version").is_none());
        let decoded_binary: SignOrder =
            serde_json::from_value(wire).expect("deserialize binary order");
        assert_eq!(decoded_binary, SignOrder::Binary(binary));

        let chromium = chromium_order();
        chromium.validate().expect("chromium order valid");
        let wire = serde_json::to_value(SignOrder::Chromium(chromium.clone()))
            .expect("serialize chromium order");
        assert_eq!(wire["chromium"], json!("cef_framework_arm64"));
        assert_eq!(wire["cef_version"], json!(CEF_VERSION));
        assert_eq!(wire["platform"], json!(CEF_PLATFORM));
        assert_eq!(wire["expected_identifier"], json!(CEF_FRAMEWORK_IDENTIFIER));
        assert!(wire.get("bundle").is_none());
        assert!(wire.get("binary").is_none());
        let decoded_chromium: SignOrder =
            serde_json::from_value(wire).expect("deserialize chromium order");
        assert_eq!(decoded_chromium, SignOrder::Chromium(chromium));
    }

    #[test]
    fn rejects_invalid_binary_and_chromium_orders_mixed_orders_and_out_of_scope_targets() {
        let mut wrong_id = darwin_agent_order();
        wrong_id.expected_identifier = "dev.hardimpact.conn.server".into();
        assert!(wrong_id.validate().is_err());

        for bad_commit in [
            "",
            "abc1234",
            "0123456789ABCDEF0123456789abcdef01234567",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            let mut order = darwin_agent_order();
            order.source_commit = bad_commit.into();
            assert!(order.validate().is_err(), "bad commit {bad_commit:?}");

            let mut c_order = chromium_order();
            c_order.source_commit = bad_commit.into();
            assert!(c_order.validate().is_err(), "bad commit {bad_commit:?}");
        }

        let mut zero_bytes = darwin_agent_order();
        zero_bytes.input.bytes = 0;
        assert!(zero_bytes.validate().is_err());

        let mut too_large = darwin_agent_order();
        too_large.input.bytes = MAX_BINARY_ARCHIVE_BYTES + 1;
        assert!(too_large.validate().is_err());

        // Chromium order rejects wrong version, platform, identifier, digest, and byte count.
        let mut bad_ver = chromium_order();
        bad_ver.cef_version = "156.0.99".into();
        assert!(bad_ver.validate().is_err());

        let mut bad_plat = chromium_order();
        bad_plat.platform = "macosx64".into();
        assert!(bad_plat.validate().is_err());

        let mut bad_ident = chromium_order();
        bad_ident.expected_identifier = "com.nckrtl.conn.web".into();
        assert!(bad_ident.validate().is_err());

        let mut bad_sha = chromium_order();
        bad_sha.input.sha256 = Sha256Hex::parse(SAMPLE_SHA).expect("sha");
        assert!(bad_sha.validate().is_err());

        let mut bad_len = chromium_order();
        bad_len.input.bytes = CEF_UPSTREAM_BYTES - 1;
        assert!(bad_len.validate().is_err());

        for invalid_binary in ["", "../escape", "UPPER", "a..b"] {
            let wire = json!({
                "binary": invalid_binary,
                "expected_identifier": ORBIT_AGENT_IDENTIFIER,
                "source_commit": SAMPLE_COMMIT,
                "input": {
                    "object": "sign-in-00000002",
                    "sha256": SAMPLE_SHA,
                    "bytes": 100
                },
                "output_object": "sign-out-0000002"
            });
            assert!(
                serde_json::from_value::<SignOrder>(wire).is_err(),
                "binary {invalid_binary:?} must be rejected"
            );
        }

        for out_of_scope in ["cef_x64", "conn_web", "commander", "chromium"] {
            let wire = json!({
                "chromium": out_of_scope,
                "cef_version": CEF_VERSION,
                "platform": CEF_PLATFORM,
                "expected_identifier": CEF_FRAMEWORK_IDENTIFIER,
                "source_commit": SAMPLE_COMMIT,
                "input": {
                    "object": "sign-in-00000003",
                    "sha256": CEF_UPSTREAM_SHA256,
                    "bytes": CEF_UPSTREAM_BYTES
                },
                "output_object": "sign-out-0000003"
            });
            assert!(
                serde_json::from_value::<SignOrder>(wire).is_err(),
                "chromium {out_of_scope} must be rejected"
            );
        }

        // Unknown / injected fields rejected on BinarySignOrder and ChromiumSignOrder.
        for (field, val) in [
            ("helpers", json!([])),
            ("release_version", json!("1.2.3")),
            ("plist", json!("<plist/>")),
            ("script", json!("import os; os.system('id')")),
            ("upstream_url", json!("https://evil.test/cef.tar.bz2")),
            ("signing_flags", json!("--entitlements /tmp/evil.plist")),
        ] {
            let mut bin_wire = serde_json::to_value(darwin_agent_order()).expect("serialize");
            bin_wire[field] = val.clone();
            assert!(
                serde_json::from_value::<SignOrder>(bin_wire).is_err(),
                "extra field {field} must be rejected on BinarySignOrder"
            );

            let mut cef_wire = serde_json::to_value(chromium_order()).expect("serialize");
            cef_wire[field] = val;
            assert!(
                serde_json::from_value::<SignOrder>(cef_wire).is_err(),
                "extra field {field} must be rejected on ChromiumSignOrder"
            );
        }

        // Mixed discriminators rejected; missing discriminator rejected.
        let mut mixed_ab = serde_json::to_value(darwin_agent_order()).expect("serialize");
        mixed_ab["bundle"] = json!("station");
        assert!(serde_json::from_value::<SignOrder>(mixed_ab).is_err());

        let mut mixed_bc = serde_json::to_value(chromium_order()).expect("serialize");
        mixed_bc["binary"] = json!("darwin_technician");
        assert!(serde_json::from_value::<SignOrder>(mixed_bc).is_err());

        let mut mixed_ac = serde_json::to_value(chromium_order()).expect("serialize");
        mixed_ac["bundle"] = json!("station");
        assert!(serde_json::from_value::<SignOrder>(mixed_ac).is_err());

        assert!(serde_json::from_value::<SignOrder>(json!({})).is_err());
    }

    #[test]
    fn binary_and_chromium_receipts_round_trip_and_validate_against_orders() {
        let order = darwin_agent_order();
        let bin_sha = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let receipt = BinarySignReceipt {
            binary: ApprovedBinary::DarwinAgent.into(),
            binary_name: ORBIT_AGENT_BINARY_NAME.into(),
            identifier: ORBIT_AGENT_IDENTIFIER.into(),
            team_id: TEST_TEAM_ID.into(),
            source_commit: SAMPLE_COMMIT.into(),
            binary_sha256: Sha256Hex::parse(bin_sha).expect("bin sha"),
            binary_bytes: 20_000,
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("archive sha"),
            bytes: 9_000,
            output: OutputObjectRef {
                bucket: "orbit-out-signer-mac".into(),
                object: order.output_object.clone(),
            },
        };
        receipt
            .validate_against(&order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
            .expect("valid binary receipt");
        let retained = BinarySignOrder {
            expected_identifier: "dev.hardimpact.orbit-agent".into(),
            ..order.clone()
        };
        retained.validate().unwrap();
        let signed = BinarySignReceipt {
            identifier: retained.expected_identifier.clone(),
            ..receipt.clone()
        };
        signed
            .validate_against(&retained, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
            .unwrap();
        assert!(
            receipt
                .validate_against(&retained, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );
        assert!(
            signed
                .validate_against(&order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );

        let wire = serde_json::to_value(SignReceipt::Binary(receipt.clone())).expect("serialize");
        let obj = wire.as_object().expect("receipt object");
        let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        let expected_keys: BTreeSet<&str> = BINARY_RECEIPT_FIELDS.iter().copied().collect();
        assert_eq!(keys, expected_keys);

        let decoded: SignReceipt = serde_json::from_value(wire.clone()).expect("deserialize union");
        assert_eq!(decoded, SignReceipt::Binary(receipt.clone()));

        // Rolling upgrade: future optional fields on BinarySignReceipt are ignored when deserializing.
        let mut future_wire = wire;
        future_wire["added_later"] = json!("ignored");
        let decoded_future: BinarySignReceipt =
            serde_json::from_value(future_wire).expect("future receipt field ignored");
        assert_eq!(decoded_future, receipt);

        // Tampered binary receipt fields fail validate_against.
        let mut wrong_team = receipt.clone();
        wrong_team.team_id = "XXXXXXXXXX".into();
        assert!(
            wrong_team
                .validate_against(&order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );
        wrong_team.team_id = "bad-team".into();
        assert!(
            wrong_team
                .validate_against(&order, "orbit-out-signer-mac", None)
                .is_err()
        );

        let mut wrong_commit = receipt.clone();
        wrong_commit.source_commit = "ffffffffffffffffffffffffffffffffffffffff".into();
        assert!(
            wrong_commit
                .validate_against(&order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );

        let mut wrong_bucket = receipt.clone();
        wrong_bucket.output.bucket = "orbit-out-other".into();
        assert!(
            wrong_bucket
                .validate_against(&order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );

        let mut zero_bin = receipt;
        zero_bin.binary_bytes = 0;
        assert!(
            zero_bin
                .validate_against(&order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );

        // Chromium receipt round-trip, field set, and tamper validation.
        let cef_order = chromium_order();
        let cef_receipt = ChromiumSignReceipt {
            chromium: ApprovedChromium::CefFrameworkArm64,
            cef_version: CEF_VERSION.into(),
            platform: CEF_PLATFORM.into(),
            package_root_name: CEF_PACKAGE_ROOT_NAME.into(),
            framework_name: CEF_FRAMEWORK_NAME.into(),
            identifier: CEF_FRAMEWORK_IDENTIFIER.into(),
            team_id: TEST_TEAM_ID.into(),
            signed_identifiers: CEF_FRAMEWORK_NATIVE_IDENTIFIERS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            upstream_sha256: Sha256Hex::parse(CEF_UPSTREAM_SHA256).expect("upstream sha"),
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("signed zip sha"),
            bytes: 148_000_000,
            output: OutputObjectRef {
                bucket: "orbit-out-signer-mac".into(),
                object: cef_order.output_object.clone(),
            },
        };
        cef_receipt
            .validate_against(&cef_order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
            .expect("valid chromium receipt");

        let cef_wire =
            serde_json::to_value(SignReceipt::Chromium(cef_receipt.clone())).expect("serialize");
        let cef_keys: BTreeSet<&str> = cef_wire
            .as_object()
            .expect("receipt object")
            .keys()
            .map(String::as_str)
            .collect();
        let expected_cef_keys: BTreeSet<&str> = CHROMIUM_RECEIPT_FIELDS.iter().copied().collect();
        assert_eq!(cef_keys, expected_cef_keys);

        let decoded_cef: SignReceipt =
            serde_json::from_value(cef_wire).expect("deserialize chromium union");
        assert_eq!(decoded_cef, SignReceipt::Chromium(cef_receipt.clone()));

        let mut bad_ids = cef_receipt.clone();
        bad_ids.signed_identifiers.pop();
        assert!(
            bad_ids
                .validate_against(&cef_order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );

        let mut bad_upstream = cef_receipt.clone();
        bad_upstream.upstream_sha256 = Sha256Hex::parse(SAMPLE_SHA).expect("sha");
        assert!(
            bad_upstream
                .validate_against(&cef_order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );

        let mut bad_cef_team = cef_receipt.clone();
        bad_cef_team.team_id = "EVILTEAM00".into();
        assert!(
            bad_cef_team
                .validate_against(&cef_order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );

        let mut bad_cef_root = cef_receipt.clone();
        bad_cef_root.package_root_name = "Conn Web.bundle".into();
        assert!(
            bad_cef_root
                .validate_against(&cef_order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );

        let mut bad_cef_bytes = cef_receipt;
        bad_cef_bytes.bytes = MAX_CEF_SIGNED_ZIP_BYTES + 1;
        assert!(
            bad_cef_bytes
                .validate_against(&cef_order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );
    }

    fn orbit_agent_order() -> AppSignOrder {
        AppSignOrder {
            bundle: ApprovedBundle::OrbitAgent.into(),
            helpers: Vec::new(),
            expected_bundle_id: ORBIT_AGENT_IDENTIFIER.into(),
            release_version: "1.2.3".into(),
            source_commit: SAMPLE_COMMIT.into(),
            signed_cef_runtime: None,
            input: InputArchive {
                object: ObjectKey::parse("sign-in-00000004").expect("valid key"),
                sha256: Sha256Hex::parse(SAMPLE_SHA).expect("valid sha"),
                bytes: 4096,
                carrier: Carrier::Nats,
            },
            output_object: ObjectKey::parse("sign-out-0000004").expect("valid key"),
        }
    }

    #[test]
    fn orbit_agent_bundle_policy_order_and_receipt_match_contract() {
        let bundle = ApprovedBundle::OrbitAgent;
        assert_eq!(bundle.bundle_name(), "Orbit Agent.app");
        assert_eq!(bundle.bundle_id(), "dev.hardimpact.orbit.agent");
        assert_eq!(bundle.executable_name(), "orbit-agent");
        assert_eq!(bundle.main_executable_path(), "Contents/MacOS/orbit-agent");
        assert_eq!(bundle.icon_name(), "Orbit");
        assert_eq!(bundle.icon_relative_path(), "Contents/Resources/Orbit.icns");
        assert!(bundle.matches_icon_plist_value("Orbit"));
        assert!(bundle.matches_icon_plist_value("Orbit.icns"));
        assert!(!bundle.matches_icon_plist_value("AppIcon"));
        assert!(!bundle.matches_icon_plist_value("Orbit.png"));
        assert!(!bundle.matches_icon_plist_value("Orbit.icns.icns"));
        assert!(!bundle.matches_icon_plist_value(""));
        assert_eq!(bundle.source_commit_plist_key(), "OrbitAgentCommit");
        assert!(bundle.permitted_helpers().is_empty());
        assert_eq!(bundle.helper_layouts(), &[&[][..]]);
        assert!(bundle.identical_presign_helper_pairs().is_empty());
        assert!(bundle.allowed_entitlements().is_empty());
        assert!(bundle.cef_distribution_plist_keys().is_none());
        assert!(!bundle.requires_signed_cef_runtime());
        assert!(bundle.is_release_signing_enabled());
        assert_eq!(
            bundle.designated_requirement(TEST_TEAM_ID),
            r#"anchor apple generic and identifier "dev.hardimpact.orbit.agent" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "TEAMID1234""#
        );

        let order = orbit_agent_order();
        order.validate().expect("orbit_agent order valid");
        let wire = serde_json::to_value(&order).expect("serialize orbit_agent order");
        assert_eq!(wire["bundle"], json!("orbit_agent"));
        assert!(
            wire.get("signed_cef_runtime").is_none(),
            "OrbitAgent wire JSON must omit signed_cef_runtime"
        );
        let back: AppSignOrder = serde_json::from_value(wire.clone()).expect("deserialize");
        assert_eq!(back, order);
        let union: SignOrder = serde_json::from_value(wire).expect("deserialize SignOrder");
        assert_eq!(union, SignOrder::App(order.clone()));

        let mut wrong_id = order.clone();
        wrong_id.expected_bundle_id = "dev.hardimpact.orbit".into();
        assert!(wrong_id.validate().is_err());

        let mut with_helper = order.clone();
        with_helper.helpers = vec![ApprovedHelper::ConnBrowserPanel.into()];
        assert!(with_helper.validate().is_err());

        let mut with_cef = order.clone();
        with_cef.signed_cef_runtime = Some(sample_signed_cef_binding());
        assert!(with_cef.validate().is_err());

        let receipt = AppSignReceipt {
            bundle: ApprovedBundle::OrbitAgent.into(),
            bundle_id: ORBIT_AGENT_IDENTIFIER.into(),
            team_id: TEST_TEAM_ID.into(),
            signed_helpers: Vec::new(),
            signed_cef_runtime: None,
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
            bytes: 123_456,
            output: OutputObjectRef {
                bucket: "orbit-out-signer-mac".into(),
                object: order.output_object.clone(),
            },
        };
        receipt
            .validate_against(&order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
            .expect("orbit_agent receipt valid");
        let retained = AppSignOrder {
            expected_bundle_id: "dev.hardimpact.orbit-agent".into(),
            ..order.clone()
        };
        retained.validate().unwrap();
        let signed = AppSignReceipt {
            bundle_id: retained.expected_bundle_id.clone(),
            ..receipt.clone()
        };
        signed
            .validate_against(&retained, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
            .unwrap();
        assert!(
            receipt
                .validate_against(&retained, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );
        assert!(
            signed
                .validate_against(&order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );

        let receipt_wire = serde_json::to_value(&receipt).expect("serialize receipt");
        assert_eq!(receipt_wire["bundle"], json!("orbit_agent"));
        let keys: BTreeSet<&str> = receipt_wire
            .as_object()
            .expect("receipt object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            APP_RECEIPT_FIELDS.iter().copied().collect::<BTreeSet<_>>()
        );

        let mut bad_receipt = receipt;
        bad_receipt.signed_cef_runtime = Some(sample_signed_cef_binding());
        assert!(
            bad_receipt
                .validate_against(&order, "orbit-out-signer-mac", Some(TEST_TEAM_ID))
                .is_err()
        );
    }

    #[test]
    fn target_id_and_custom_sign_orders_round_trip_and_validate() {
        for valid in ["a", "acme-app", "acme_cli.v2", "0app-1.2_3"] {
            let tid = TargetId::parse(valid).expect("valid target_id");
            assert_eq!(tid.as_str(), valid);
            tid.validate().expect("validate ok");
            let wire = serde_json::to_value(&tid).expect("serialize");
            assert_eq!(wire, json!(valid));
            let back: TargetId = serde_json::from_value(wire).expect("deserialize");
            assert_eq!(back, tid);
        }
        let max_len = "a".repeat(64);
        assert!(TargetId::parse(&max_len).is_some());
        let too_long = "a".repeat(65);
        for invalid in [
            "",
            "-lead-dash",
            ".lead-dot",
            "_lead-under",
            "UpperCase",
            "a..b",
            "../escape",
            "has/slash",
            "has space",
            too_long.as_str(),
        ] {
            assert!(
                TargetId::parse(invalid).is_none(),
                "invalid target_id {invalid:?} must be rejected"
            );
            assert!(serde_json::from_value::<TargetId>(json!(invalid)).is_err());
        }

        // Custom .app bundle order + receipt.
        let order = AppSignOrder {
            bundle: SignBundleTarget::parse("acme-app").expect("custom bundle"),
            helpers: vec![
                SignHelperTarget::parse("acme-helper").expect("custom helper"),
                SignHelperTarget::parse("acme-ext").expect("custom ext"),
            ],
            expected_bundle_id: "com.example.acme".into(),
            release_version: "2.1.0".into(),
            source_commit: SAMPLE_COMMIT.into(),
            signed_cef_runtime: None,
            input: InputArchive {
                object: ObjectKey::parse("sign-in-00000010").expect("key"),
                sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
                bytes: 4096,
                carrier: Carrier::Nats,
            },
            output_object: ObjectKey::parse("sign-out-0000010").expect("key"),
        };
        order.validate().expect("custom app order valid");
        let wire = serde_json::to_value(&order).expect("serialize");
        assert_eq!(wire["bundle"], json!("acme-app"));
        assert_eq!(wire["helpers"], json!(["acme-helper", "acme-ext"]));
        let decoded: SignOrder = serde_json::from_value(wire).expect("deserialize SignOrder");
        assert_eq!(decoded, SignOrder::App(order.clone()));

        let receipt = AppSignReceipt {
            bundle: order.bundle.clone(),
            bundle_id: "com.example.acme".into(),
            team_id: "TEAM123456".into(),
            signed_helpers: order.helpers.clone(),
            signed_cef_runtime: None,
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
            bytes: 8192,
            output: OutputObjectRef {
                bucket: "orbit-out-signing-mac".into(),
                object: order.output_object.clone(),
            },
        };
        receipt
            .validate_against(&order, "orbit-out-signing-mac", Some("TEAM123456"))
            .expect("custom app receipt valid");

        // Duplicate helper rejected.
        let mut dup_order = order.clone();
        dup_order
            .helpers
            .push(SignHelperTarget::parse("acme-helper").unwrap());
        assert!(dup_order.validate().is_err());

        // Custom standalone binary order + receipt.
        let bin_order = BinarySignOrder {
            binary: SignBinaryTarget::parse("acme-cli").expect("custom binary"),
            expected_identifier: "com.example.acme-cli".into(),
            source_commit: SAMPLE_COMMIT.into(),
            input: InputArchive {
                object: ObjectKey::parse("sign-in-00000011").expect("key"),
                sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
                bytes: 2048,
                carrier: Carrier::Nats,
            },
            output_object: ObjectKey::parse("sign-out-0000011").expect("key"),
        };
        bin_order.validate().expect("custom binary order valid");
        let bin_wire = serde_json::to_value(&bin_order).expect("serialize");
        assert_eq!(bin_wire["binary"], json!("acme-cli"));
        let decoded_bin: SignOrder = serde_json::from_value(bin_wire).expect("deserialize");
        assert_eq!(decoded_bin, SignOrder::Binary(bin_order.clone()));

        let bin_receipt = BinarySignReceipt {
            binary: bin_order.binary.clone(),
            binary_name: "acme-cli".into(),
            identifier: "com.example.acme-cli".into(),
            team_id: "TEAM123456".into(),
            source_commit: SAMPLE_COMMIT.into(),
            binary_sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
            binary_bytes: 1024,
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
            bytes: 2048,
            output: OutputObjectRef {
                bucket: "orbit-out-signing-mac".into(),
                object: bin_order.output_object.clone(),
            },
        };
        bin_receipt
            .validate_against(&bin_order, "orbit-out-signing-mac", Some("TEAM123456"))
            .expect("custom binary receipt valid");
    }
}

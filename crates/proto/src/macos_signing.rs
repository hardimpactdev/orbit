//! Shared protocol types, constants, and policy for the `macos.app_sign` action.
//!
//! The Gateway stages an unsigned `.app` ZIP in the signing node's JetStream in-bucket and sends
//! one sealed [`AppSignOrder`] naming a closed [`ApprovedBundle`], its expected [`ApprovedHelper`]
//! set, the immutable input ZIP digest/size, the expected bundle ID, and the out-bucket key. The
//! agent enforces the same static policy on `mini`, signs inside-out with team `9SVJ4SYB9B`
//! Developer ID Application (hardened runtime + secure timestamp, no entitlements), re-extracts
//! and strictly verifies the final ZIP, uploads it to the node's out-bucket, and returns a small
//! typed [`AppSignReceipt`].

use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, de};

use crate::object;

/// The sole Orbit node permitted to execute `macos.app_sign`.
pub const SIGNING_HOST: &str = "mini";

/// The sole Apple Developer TeamIdentifier permitted for signing and verification.
pub const TRUSTED_TEAM_ID: &str = "9SVJ4SYB9B";

/// Apple Developer ID Certification Authority intermediate OID.
pub const DEVELOPER_ID_CA_OID: &str = "1.2.840.113635.100.6.2.6";

/// Apple Developer ID Application leaf certificate OID.
pub const DEVELOPER_ID_APPLICATION_OID: &str = "1.2.840.113635.100.6.1.13";

/// Maximum compressed ZIP size accepted for input or produced for output (512 MiB).
pub const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum total uncompressed size allowed across all members of an input or output ZIP (1 GiB).
pub const MAX_EXTRACTED_BYTES: u64 = 1024 * 1024 * 1024;

/// Maximum number of entries allowed in an input or output ZIP.
pub const MAX_ARCHIVE_ENTRIES: usize = 32_768;

/// Maximum time allowed to download the input ZIP or upload the signed ZIP via NATS object channels.
pub const TRANSFER_TIMEOUT: Duration = Duration::from_secs(180);

/// Maximum end-to-end budget for one `macos.app_sign` order.
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(600);

/// Stable machine-readable error codes returned by `macos.app_sign`.
pub mod error_code {
    /// Order JSON or static policy validation failed before touching host tools or object storage.
    pub const VALIDATION_FAILED: &str = "validation.failed";
    /// Action arrived on a node other than [`super::SIGNING_HOST`] or non-macOS host.
    pub const HOST_REFUSED: &str = "macos_signing.host_refused";
    /// Configured `primary_user` is missing, root, or not the active logged-in GUI console user.
    pub const SESSION_UNAVAILABLE: &str = "macos_signing.session_unavailable";
    /// No unambiguous valid Developer ID Application identity for team `9SVJ4SYB9B` is available.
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
    /// Uploading the verified signed ZIP to the node's out-bucket failed.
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

/// Closed set of approved macOS `.app` bundles in the `macos.app_sign` schema.
///
/// Only [`Self::Station`] is currently operable for release signing. [`Self::ConnGpui`] is kept in
/// the shared schema to preserve unsigned packaging preparation, while release signing execution is
/// explicitly refused pending owner decision because Commander's on-demand CEF framework is
/// incompatible with hardened runtime under the current no-entitlements policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovedBundle {
    /// Station (`Conn Server.app`, `com.nckrtl.conn-server`) — sole operable release signing target.
    Station,
    /// Conn GPUI release bundle (`Conn GPUI.app`, `com.nckrtl.conn`) — schema retained for
    /// unsigned preparation; release signing execution is explicitly refused pending owner decision.
    ConnGpui,
}

/// Closed set of approved nested helper executables that may be signed inside an [`ApprovedBundle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovedHelper {
    /// Conn declarative browser panel helper (`Contents/MacOS/conn-browser-panel`).
    ConnBrowserPanel,
    /// Conn database helper (`Contents/MacOS/conn-database-helper`).
    ConnDatabaseHelper,
}

impl ApprovedHelper {
    /// Bundle-relative path of the helper executable inside the `.app` directory.
    #[must_use]
    pub const fn relative_path(self) -> &'static str {
        match self {
            Self::ConnBrowserPanel => "Contents/MacOS/conn-browser-panel",
            Self::ConnDatabaseHelper => "Contents/MacOS/conn-database-helper",
        }
    }

    /// Exact code-signing identifier embedded when signing this helper.
    #[must_use]
    pub const fn identifier(self) -> &'static str {
        match self {
            Self::ConnBrowserPanel => "com.nckrtl.conn.browser-panel",
            Self::ConnDatabaseHelper => "com.nckrtl.conn.database-helper",
        }
    }

    /// Strict Apple Developer ID designated requirement for this helper executable.
    #[must_use]
    pub fn designated_requirement(self) -> String {
        designated_requirement_for(self.identifier())
    }
}

impl ApprovedBundle {
    /// Exact top-level `.app` directory name inside the input and output ZIP archives.
    #[must_use]
    pub const fn bundle_name(self) -> &'static str {
        match self {
            Self::Station => "Conn Server.app",
            Self::ConnGpui => "Conn GPUI.app",
        }
    }

    /// Exact `CFBundleIdentifier` and signed CodeDirectory identifier required for this bundle.
    #[must_use]
    pub const fn bundle_id(self) -> &'static str {
        match self {
            Self::Station => "com.nckrtl.conn-server",
            Self::ConnGpui => "com.nckrtl.conn",
        }
    }

    /// Exact `CFBundleExecutable` value expected in `Contents/Info.plist`.
    #[must_use]
    pub const fn executable_name(self) -> &'static str {
        match self {
            Self::Station => "conn-server",
            Self::ConnGpui => "conn-app",
        }
    }

    /// Bundle-relative path of the main executable (`Contents/MacOS/<CFBundleExecutable>`).
    #[must_use]
    pub const fn main_executable_path(self) -> &'static str {
        match self {
            Self::Station => "Contents/MacOS/conn-server",
            Self::ConnGpui => "Contents/MacOS/conn-app",
        }
    }

    /// Exact `Contents/Info.plist` key carrying the immutable 40-character lowercase Git commit SHA.
    #[must_use]
    pub const fn source_commit_plist_key(self) -> &'static str {
        match self {
            Self::Station => "ConnServerCommit",
            Self::ConnGpui => "OrbitSourceCommit",
        }
    }

    /// Nested helpers permitted inside this bundle. Any helper not in this list is rejected.
    #[must_use]
    pub const fn permitted_helpers(self) -> &'static [ApprovedHelper] {
        match self {
            Self::Station => &[],
            Self::ConnGpui => &[
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
            ],
        }
    }

    /// Whether release signing execution is currently enabled for this bundle.
    ///
    /// Agent Station ([`Self::Station`]) is the sole operable release signing target. Commander
    /// ([`Self::ConnGpui`]) is explicitly refused pending owner decision due to on-demand CEF
    /// framework incompatibility with hardened runtime under the no-entitlements policy.
    #[must_use]
    pub const fn is_release_signing_enabled(self) -> bool {
        matches!(self, Self::Station)
    }

    /// Strict Apple Developer ID designated requirement for this bundle.
    #[must_use]
    pub fn designated_requirement(self) -> String {
        designated_requirement_for(self.bundle_id())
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

/// Builds the strict Apple Developer ID designated requirement for `identifier` and
/// [`TRUSTED_TEAM_ID`], matching Station's `conn/apps/server/tools/release/release-lib.mjs`.
#[must_use]
pub fn designated_requirement_for(identifier: &str) -> String {
    format!(
        r#"anchor apple generic and identifier "{identifier}" and certificate 1[field.{DEVELOPER_ID_CA_OID}] exists and certificate leaf[field.{DEVELOPER_ID_APPLICATION_OID}] exists and certificate leaf[subject.OU] = "{TRUSTED_TEAM_ID}""#
    )
}

/// Immutable input ZIP reference staged by the Gateway in `<prefix>-in-<node>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputArchive {
    /// Object key in the node's in-bucket.
    pub object: ObjectKey,
    /// Immutable SHA-256 digest of the unsigned input ZIP.
    pub sha256: Sha256Hex,
    /// Exact byte size of the unsigned input ZIP (`1..=MAX_ARCHIVE_BYTES`).
    pub bytes: u64,
}

/// Server-approved order payload for [`crate::action::MACOS_APP_SIGN`].
///
/// Rejects unknown fields so callers cannot inject paths, credentials, or signing flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppSignOrder {
    /// Approved macOS app bundle to sign (one app per order).
    pub bundle: ApprovedBundle,
    /// Approved nested helpers expected in the bundle and signed inside-out before the bundle.
    #[serde(default)]
    pub helpers: Vec<ApprovedHelper>,
    /// Expected `CFBundleIdentifier`; must match `bundle.bundle_id()`.
    pub expected_bundle_id: String,
    /// Immutable release semantic version; must match `CFBundleShortVersionString` in `Info.plist`.
    pub release_version: String,
    /// Immutable 40-character lowercase Git commit SHA; must match `bundle.source_commit_plist_key()`.
    pub source_commit: String,
    /// Immutable unsigned input ZIP reference in the node's in-bucket.
    pub input: InputArchive,
    /// Hub-chosen output object key in the node's out-bucket.
    pub output_object: ObjectKey,
}

impl AppSignOrder {
    /// Validates static policy invariants before downloading or executing any tool.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when the order violates the closed app/helper policy,
    /// release metadata invariants, or archive size bounds.
    pub fn validate(&self) -> Result<(), String> {
        let want_id = self.bundle.bundle_id();
        if self.expected_bundle_id != want_id {
            return Err(format!(
                "expected_bundle_id does not match approved bundle {:?} ({want_id})",
                self.bundle
            ));
        }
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
        let permitted = self.bundle.permitted_helpers();
        let mut seen = BTreeSet::new();
        for &helper in &self.helpers {
            if !permitted.contains(&helper) {
                return Err(format!(
                    "helper {helper:?} is not permitted for bundle {:?}",
                    self.bundle
                ));
            }
            if !seen.insert(helper) {
                return Err(format!("duplicate helper {helper:?} in order"));
            }
        }
        Ok(())
    }
}

/// Location of the verified signed ZIP in the signing node's JetStream out-bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputObjectRef {
    /// JetStream object store bucket (`<prefix>-out-<node>`).
    pub bucket: String,
    /// Hub-selected object key inside `bucket`.
    pub object: ObjectKey,
}

/// Small typed receipt returned by [`crate::action::MACOS_APP_SIGN`] after verification and upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSignReceipt {
    /// Approved app bundle that was signed.
    pub bundle: ApprovedBundle,
    /// Verified `CFBundleIdentifier` and signed CodeDirectory identifier.
    pub bundle_id: String,
    /// Verified Apple Developer ID TeamIdentifier (`9SVJ4SYB9B`).
    pub team_id: String,
    /// Nested helpers signed and verified, in deterministic signing order.
    pub signed_helpers: Vec<ApprovedHelper>,
    /// Final signed ZIP SHA-256 digest (lowercase hex).
    pub sha256: Sha256Hex,
    /// Final signed ZIP size in bytes.
    pub bytes: u64,
    /// Out-bucket reference where the final signed ZIP was stored.
    pub output: OutputObjectRef,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SAMPLE_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SAMPLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn station_order() -> AppSignOrder {
        AppSignOrder {
            bundle: ApprovedBundle::Station,
            helpers: Vec::new(),
            expected_bundle_id: "com.nckrtl.conn-server".into(),
            release_version: "1.2.3".into(),
            source_commit: SAMPLE_COMMIT.into(),
            input: InputArchive {
                object: ObjectKey::parse("sign-in-00000001").expect("valid key"),
                sha256: Sha256Hex::parse(SAMPLE_SHA).expect("valid sha"),
                bytes: 4096,
            },
            output_object: ObjectKey::parse("sign-out-0000001").expect("valid key"),
        }
    }

    #[test]
    fn station_designated_requirement_matches_release_lib_contract() {
        assert_eq!(
            ApprovedBundle::Station.designated_requirement(),
            r#"anchor apple generic and identifier "com.nckrtl.conn-server" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "9SVJ4SYB9B""#
        );
        assert_eq!(
            ApprovedBundle::Station.source_commit_plist_key(),
            "ConnServerCommit"
        );
        assert_eq!(
            ApprovedBundle::ConnGpui.source_commit_plist_key(),
            "OrbitSourceCommit"
        );
        assert!(ApprovedBundle::Station.is_release_signing_enabled());
        assert!(!ApprovedBundle::ConnGpui.is_release_signing_enabled());
    }

    #[test]
    fn valid_orders_round_trip_and_validate() {
        let station = station_order();
        station.validate().expect("station order valid");
        let wire = serde_json::to_value(&station).expect("serialize");
        let back: AppSignOrder = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(back, station);

        let conn = AppSignOrder {
            bundle: ApprovedBundle::ConnGpui,
            helpers: vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
            ],
            expected_bundle_id: "com.nckrtl.conn".into(),
            release_version: "0.2.0-rc.1".into(),
            ..station_order()
        };
        conn.validate().expect("conn_gpui order valid");
    }

    #[test]
    fn rejects_mismatched_bundle_id_bad_release_metadata_disallowed_helpers_duplicates_and_bad_sizes()
     {
        let mut wrong_id = station_order();
        wrong_id.expected_bundle_id = "com.nckrtl.conn".into();
        assert!(wrong_id.validate().is_err());

        for bad_version in ["", "1.2", "01.2.3", "1.2.3-", "1.2.3+meta", "v1.2.3"] {
            let mut order = station_order();
            order.release_version = bad_version.into();
            assert!(order.validate().is_err(), "bad version {bad_version:?}");
        }

        for bad_commit in [
            "",
            "abc1234",
            "0123456789ABCDEF0123456789abcdef01234567",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            let mut order = station_order();
            order.source_commit = bad_commit.into();
            assert!(order.validate().is_err(), "bad commit {bad_commit:?}");
        }

        let mut bad_helper = station_order();
        bad_helper.helpers = vec![ApprovedHelper::ConnBrowserPanel];
        assert!(bad_helper.validate().is_err());

        let dup_helper = AppSignOrder {
            bundle: ApprovedBundle::ConnGpui,
            helpers: vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnBrowserPanel,
            ],
            expected_bundle_id: "com.nckrtl.conn".into(),
            ..station_order()
        };
        assert!(dup_helper.validate().is_err());

        let mut zero_bytes = station_order();
        zero_bytes.input.bytes = 0;
        assert!(zero_bytes.validate().is_err());

        let mut too_large = station_order();
        too_large.input.bytes = MAX_ARCHIVE_BYTES + 1;
        assert!(too_large.validate().is_err());
    }

    #[test]
    fn rejects_out_of_scope_bundles_unknown_fields_bad_digests_and_bad_object_keys() {
        for out_of_scope in ["conn", "orbit"] {
            let wire = json!({
                "bundle": out_of_scope,
                "expected_bundle_id": "com.nckrtl.conn",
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
                "bundle {out_of_scope} must be rejected"
            );
        }

        let unknown_field = json!({
            "bundle": "station",
            "expected_bundle_id": "com.nckrtl.conn-server",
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
            "expected_bundle_id": "com.nckrtl.conn-server",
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
        let receipt = AppSignReceipt {
            bundle: ApprovedBundle::Station,
            bundle_id: "com.nckrtl.conn-server".into(),
            team_id: TRUSTED_TEAM_ID.into(),
            signed_helpers: Vec::new(),
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
            bytes: 123_456,
            output: OutputObjectRef {
                bucket: "orbit-out-mini".into(),
                object: ObjectKey::parse("sign-out-0000001").expect("key"),
            },
        };
        let wire = serde_json::to_value(&receipt).expect("serialize");
        let back: AppSignReceipt = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(back, receipt);
    }
}

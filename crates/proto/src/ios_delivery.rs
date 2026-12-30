//! Shared protocol types, constants, budgets, and validation for the generic `macos.ios_delivery`
//! action.
//!
//! `macos.ios_delivery` is a Hub-only internal sealed action targeting a physical macOS delivery
//! host configured with a root-owned `ios-delivery.toml` policy. Orders carry **only** opaque
//! identifiers (`target_id`, `device_alias`), source provenance (`repository`, `source_commit`,
//! CI run/artifact IDs), and verified digests — **never** Apple Team IDs, device UDIDs,
//! CoreDevice IDs, bundle IDs, entitlements, provisioning profile paths, or extension specs.
//!
//! Delivery runs in two strictly bounded, fail-closed phases:
//!
//! 1. `phase = "prepare"` ([`IosDeliveryOrder::Prepare`] -> [`IosDeliveryReceipt::Prepared`]):
//!    verifies the physical macOS host and active Aqua GUI session, looks up `(target_id,
//!    device_alias)` and `repository` strictly in root-owned local `ios-delivery.toml`, streams
//!    the Hub-staged unsigned iOS `.app` ZIP over the carrier the order names, validates ZIP
//!    containment, `Info.plist` (outer + every declared `.appex`), and thin arm64 iOS Mach-O
//!    executables, allocates a strictly monotonic decimal build number, stamps `CFBundleVersion`
//!    on the outer app and all extensions, retains the stamped unsigned archive and immutable
//!    evidence privately on the delivery host, and returns a redacted receipt.
//! 2. `phase = "deliver"` ([`IosDeliveryOrder::Deliver`] -> [`IosDeliveryReceipt::Delivered`]):
//!    revalidates the exact retained prepared run, refuses fresh signing after any ambiguous prior
//!    delivery, synthesizes a root-owned local `app-spec.json` strictly from `ios-delivery.toml`,
//!    and invokes the embedded generic `ios_release.py` under `/usr/local/bin/python3 -I` to sign
//!    inside-out (`.appex` extensions then outer `.app`) and install in-place on the matched
//!    physical device without launching (`app_launched: false`).

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::bulk::Carrier;
use crate::macos_signing::{ObjectKey, Sha256Hex, TargetId, is_valid_source_commit};

/// Node capability advertised by a macOS agent with a valid root-owned `ios-delivery.toml`.
pub const MACOS_IOS_DELIVERY_CAPABILITY: &str = "macos.ios_delivery";

/// The macOS agent reads [`IosObjectInput::carrier`], so it takes an unsigned iOS archive over the bulk lane. It announces this
/// beside [`MACOS_IOS_DELIVERY_CAPABILITY`]. An agent without it refuses an order that names a carrier, whatever else it can do
/// over the lane ([`crate::BULK_LANE_CAPABILITY`]), so the Hub names none to it.
pub const IOS_DELIVERY_BULK_INPUT_CAPABILITY: &str = "ios_delivery.bulk_input";

/// Maximum unsigned iOS `.app` ZIP size accepted or retained (256 MiB).
pub const MAX_UNSIGNED_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum immutable release evidence JSON size accepted or retained (8 MiB).
pub const MAX_EVIDENCE_BYTES: u64 = 8 * 1024 * 1024;

/// Overall timeout budget for `phase = "prepare"` (10 minutes, including cleanup margin).
pub const PREPARE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Overall timeout budget for `phase = "deliver"` (15 minutes, including cleanup margin).
pub const DELIVER_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Cleanup safety margin reserved inside each phase budget so scratch staging is torn down before
/// the order deadline expires.
pub const CLEANUP_MARGIN: Duration = Duration::from_secs(3 * 60);

/// Active work budget for `phase = "prepare"` before reserving [`CLEANUP_MARGIN`] (7 minutes).
pub const PREPARE_WORK_BUDGET: Duration = Duration::from_secs(7 * 60);

/// Active work budget for `phase = "deliver"` before reserving [`CLEANUP_MARGIN`] (12 minutes).
pub const DELIVER_WORK_BUDGET: Duration = Duration::from_secs(12 * 60);

/// Stable machine-readable error codes returned by `macos.ios_delivery`.
///
/// Only [`UNAVAILABLE`], [`BUSY`], and [`SESSION_UNAVAILABLE`] are transient retryable errors;
/// authorization, host, policy, and evidence failures must never be retried automatically.
pub mod error_code {
    /// Order JSON or static validation failed before touching host tools or state.
    pub const VALIDATION_FAILED: &str = "validation.failed";
    /// Transient: target iOS device unreachable/unpaired or object transfer temporarily unavailable.
    pub const UNAVAILABLE: &str = "ios_delivery.unavailable";
    /// Transient: another iOS delivery operation holds the target/device lock on the delivery Mac.
    pub const BUSY: &str = "ios_delivery.busy";
    /// Transient: non-root daemon, inactive primary Aqua GUI session, or non-interactive Keychain locked.
    pub const SESSION_UNAVAILABLE: &str = "ios_delivery.session_unavailable";
    /// Non-retryable: action arrived on a non-macOS host, inside a VM, or without valid `ios-delivery.toml`.
    pub const HOST_REFUSED: &str = "ios_delivery.host_refused";
    /// Non-retryable: unknown target/device/repo, bad bundle/extension structure, downgrade, or signing policy breach.
    pub const POLICY_VIOLATION: &str = "ios_delivery.policy_violation";
    /// Non-retryable: missing, stale, corrupt, or mismatched prepared release record, artifact, or evidence.
    pub const EVIDENCE_INVALID: &str = "ios_delivery.evidence_invalid";
    /// Non-retryable: prepare phase failed (download, inspection, stamping, or retention).
    pub const PREPARE_FAILED: &str = "ios_delivery.prepare_failed";
    /// Non-retryable: deliver phase failed (ambiguous prior delivery, signing/verify, or install failure).
    pub const DELIVER_FAILED: &str = "ios_delivery.deliver_failed";

    /// Returns `true` only for stable transient `macos.ios_delivery` error codes safe for bounded retry.
    ///
    /// Authorization, host, policy, and invalid-evidence errors always return `false`.
    #[must_use]
    pub fn is_transient(code: &str) -> bool {
        matches!(code, UNAVAILABLE | BUSY | SESSION_UNAVAILABLE)
    }
}

/// Validates an opaque iOS device alias (`^[a-z0-9][a-z0-9._-]{0,63}$`, disallowing `..`).
///
/// Device aliases are opaque identifiers mapped locally on the delivery Mac via `ios-delivery.toml`
/// and never carry raw UDIDs or CoreDevice IDs on the wire.
#[must_use]
pub fn is_valid_device_alias(alias: &str) -> bool {
    let bytes = alias.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
        && !alias.contains("..")
}

/// Validates a GitHub-style `owner/repo` identifier (`^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$`).
#[must_use]
pub fn is_valid_repository(repo: &str) -> bool {
    if repo.len() > 200 {
        return false;
    }
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    if name.contains('/') {
        return false;
    }
    let valid_part = |part: &str| {
        !part.is_empty()
            && !matches!(part, "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    valid_part(owner) && valid_part(name)
}

/// Builds the canonical `release_id` (`"<target_id>-<40hex>"`) for a validated target and commit.
#[must_use]
pub fn release_id_for_target(target_id: &TargetId, source_commit: &str) -> Option<String> {
    (target_id.validate().is_ok() && is_valid_source_commit(source_commit))
        .then(|| format!("{target_id}-{source_commit}"))
}

/// Validates a canonical `release_id` against `target_id` and `source_commit`.
#[must_use]
pub fn is_valid_release_id_for(
    release_id: &str,
    target_id: &TargetId,
    source_commit: &str,
) -> bool {
    is_valid_source_commit(source_commit)
        && release_id
            .strip_prefix(target_id.as_str())
            .and_then(|rest| rest.strip_prefix('-'))
            == Some(source_commit)
}

/// Parses a strict positive base-10 integer build number (`^[1-9][0-9]*$`, no leading zeroes).
#[must_use]
pub fn parse_build_number(text: &str) -> Option<u64> {
    if text.is_empty()
        || text.len() > 19
        || text.starts_with('0')
        || !text.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    text.parse::<u64>().ok().filter(|&n| n > 0)
}

/// Validates an iOS marketing version (`MAJOR.MINOR` or `MAJOR.MINOR.PATCH`).
#[must_use]
pub fn is_valid_marketing_version(version: &str) -> bool {
    if version.is_empty() || version.len() > 32 {
        return false;
    }
    let valid_part = |s: &str| {
        !s.is_empty()
            && s.bytes().all(|b| b.is_ascii_digit())
            && (s.len() == 1 || !s.starts_with('0'))
    };
    let mut parts = version.split('.');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(major), Some(minor), None, None) => valid_part(major) && valid_part(minor),
        (Some(major), Some(minor), Some(patch), None) => {
            valid_part(major) && valid_part(minor) && valid_part(patch)
        }
        _ => false,
    }
}

/// Hub-staged CI-verified unsigned iOS archive that only the delivery node may read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IosObjectInput {
    /// Validated object key, in `<prefix>-in-<node>` or in the Hub's artifact store.
    pub object_key: ObjectKey,
    /// Exact 64-character lowercase SHA-256 of the CI-verified unsigned iOS ZIP.
    pub sha256: Sha256Hex,
    /// Exact byte size of the CI-verified unsigned iOS ZIP (`1..=MAX_UNSIGNED_ARCHIVE_BYTES`).
    pub bytes: u64,
    /// What the archive comes over. Only named for the bulk lane, to an agent that announced
    /// [`IOS_DELIVERY_BULK_INPUT_CAPABILITY`].
    #[serde(default, skip_serializing_if = "Carrier::is_nats")]
    pub carrier: Carrier,
}

impl IosObjectInput {
    /// Validates static object input invariants.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when `bytes` is zero or exceeds
    /// [`MAX_UNSIGNED_ARCHIVE_BYTES`].
    pub fn validate(&self) -> Result<(), String> {
        if self.bytes == 0 || self.bytes > MAX_UNSIGNED_ARCHIVE_BYTES {
            return Err(format!(
                "input.bytes {} must be within 1..={MAX_UNSIGNED_ARCHIVE_BYTES}",
                self.bytes
            ));
        }
        Ok(())
    }
}

/// Hub-approved sealed order payload for [`crate::action::MACOS_IOS_DELIVERY`].
///
/// Internally tagged by `"phase"` (`"prepare"` or `"deliver"`), rejecting unknown fields so
/// callers cannot inject Team IDs, UDIDs, CoreDevice IDs, bundle IDs, entitlements, profile
/// paths, or extension specs over the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub enum IosDeliveryOrder {
    /// Stream the CI-attested unsigned iOS `.app` ZIP that the Hub staged, validate outer + extension
    /// bundles, allocate monotonic build number, stamp `CFBundleVersion`, assemble immutable
    /// evidence on the delivery Mac, and retain privately.
    Prepare {
        /// Opaque app target ID declared in the delivery Mac's root-owned `ios-delivery.toml`.
        target_id: TargetId,
        /// Opaque device alias authorized for `target_id` in `ios-delivery.toml`.
        device_alias: String,
        /// Canonical release identifier (`"<target_id>-<source_commit>"`).
        release_id: String,
        /// Source repository (`owner/repo`), authorized locally via `app.allowed_repositories`.
        repository: String,
        /// Immutable 40-character lowercase Git commit SHA.
        source_commit: String,
        /// Positive GitHub Actions workflow run ID that produced and verified the iOS input.
        ci_run_id: u64,
        /// Positive GitHub Actions run attempt number.
        ci_run_attempt: u32,
        /// Positive GitHub Actions artifact ID of the verified unsigned iOS input.
        ci_artifact_id: u64,
        /// Staged CI-verified unsigned iOS archive for the delivery node.
        input: IosObjectInput,
    },
    /// Revalidate the exact retained prepared release and run embedded generic `ios_release.py`
    /// with local root-owned `app-spec.json` to sign inside-out and install in-place without
    /// launching the app.
    Deliver {
        /// Opaque app target ID declared in the delivery Mac's root-owned `ios-delivery.toml`.
        target_id: TargetId,
        /// Opaque device alias authorized for `target_id` in `ios-delivery.toml`.
        device_alias: String,
        /// Canonical release identifier (`"<target_id>-<source_commit>"`).
        release_id: String,
        /// Immutable 40-character lowercase Git commit SHA.
        source_commit: String,
        /// Positive GitHub Actions workflow run ID matching the prepared run.
        ci_run_id: u64,
        /// Positive GitHub Actions run attempt matching the prepared run.
        ci_run_attempt: u32,
        /// Exact decimal build number allocated during `prepare`.
        build_number: String,
        /// Exact 64-character lowercase SHA-256 of the prepared unsigned `.app` ZIP.
        unsigned_sha256: Sha256Hex,
        /// Exact 64-character lowercase SHA-256 of the prepared immutable `evidence.json`.
        evidence_sha256: Sha256Hex,
    },
}

impl IosDeliveryOrder {
    /// Returns the order's opaque `target_id`.
    #[must_use]
    pub fn target_id(&self) -> &TargetId {
        match self {
            Self::Prepare { target_id, .. } | Self::Deliver { target_id, .. } => target_id,
        }
    }

    /// Returns the order's opaque `device_alias`.
    #[must_use]
    pub fn device_alias(&self) -> &str {
        match self {
            Self::Prepare { device_alias, .. } | Self::Deliver { device_alias, .. } => device_alias,
        }
    }

    /// Returns the order's canonical `release_id`.
    #[must_use]
    pub fn release_id(&self) -> &str {
        match self {
            Self::Prepare { release_id, .. } | Self::Deliver { release_id, .. } => release_id,
        }
    }

    /// Returns the order's pinned `source_commit`.
    #[must_use]
    pub fn source_commit(&self) -> &str {
        match self {
            Self::Prepare { source_commit, .. } | Self::Deliver { source_commit, .. } => {
                source_commit
            }
        }
    }

    /// Returns the order's `ci_run_id`.
    #[must_use]
    pub const fn ci_run_id(&self) -> u64 {
        match self {
            Self::Prepare { ci_run_id, .. } | Self::Deliver { ci_run_id, .. } => *ci_run_id,
        }
    }

    /// Returns the order's `ci_run_attempt`.
    #[must_use]
    pub const fn ci_run_attempt(&self) -> u32 {
        match self {
            Self::Prepare { ci_run_attempt, .. } | Self::Deliver { ci_run_attempt, .. } => {
                *ci_run_attempt
            }
        }
    }

    /// Returns the total timeout budget for this phase (including [`CLEANUP_MARGIN`]).
    #[must_use]
    pub const fn timeout(&self) -> Duration {
        match self {
            Self::Prepare { .. } => PREPARE_TIMEOUT,
            Self::Deliver { .. } => DELIVER_TIMEOUT,
        }
    }

    /// Returns the active work budget for this phase before reserving [`CLEANUP_MARGIN`].
    #[must_use]
    pub const fn work_budget(&self) -> Duration {
        match self {
            Self::Prepare { .. } => PREPARE_WORK_BUDGET,
            Self::Deliver { .. } => DELIVER_WORK_BUDGET,
        }
    }

    /// Validates static order invariants before touching host state or Apple tools.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when any identifier, alias, repository, commit SHA,
    /// CI run metadata, or build number violates the `macos.ios_delivery` contract.
    pub fn validate(&self) -> Result<(), String> {
        self.target_id().validate()?;
        if !is_valid_device_alias(self.device_alias()) {
            return Err(format!(
                "device_alias {:?} must match ^[a-z0-9][a-z0-9._-]{{0,63}}$ without '..'",
                self.device_alias()
            ));
        }
        let source_commit = self.source_commit();
        if !is_valid_source_commit(source_commit) {
            return Err(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            );
        }
        let expected_release_id = format!("{}-{source_commit}", self.target_id());
        if self.release_id() != expected_release_id {
            return Err(format!(
                "release_id must match canonical <target_id>-<source_commit> ({expected_release_id})"
            ));
        }
        if self.ci_run_id() == 0 {
            return Err("ci_run_id must be a positive integer".into());
        }
        if self.ci_run_attempt() == 0 {
            return Err("ci_run_attempt must be a positive integer".into());
        }
        match self {
            Self::Prepare {
                repository,
                ci_artifact_id,
                input,
                ..
            } => {
                if !is_valid_repository(repository) {
                    return Err(format!(
                        "repository {repository:?} must match ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$"
                    ));
                }
                if *ci_artifact_id == 0 {
                    return Err("ci_artifact_id must be a positive integer".into());
                }
                input.validate()?;
            }
            Self::Deliver { build_number, .. } => {
                if parse_build_number(build_number).is_none() {
                    return Err(
                        "build_number must be a positive base-10 decimal integer string".into(),
                    );
                }
            }
        }
        Ok(())
    }
}

/// Closed outcome status reported on [`IosDeliveryReceipt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IosDeliveryStatus {
    /// Unsigned archive validated, stamped with monotonic build number, and privately retained.
    Prepared,
    /// Verified newer build was signed, retained, installed in-place on the target device, and confirmed.
    Installed,
    /// Exact same prepared build/digest was already verified installed on the target device (idempotent replay).
    AlreadyInstalled,
    /// Target device already held the exact same `(marketing_version, build_number)` from another install.
    SkippedEqual,
}

impl IosDeliveryStatus {
    /// Returns the wire snake_case string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Installed => "installed",
            Self::AlreadyInstalled => "already_installed",
            Self::SkippedEqual => "skipped_equal",
        }
    }
}

impl fmt::Display for IosDeliveryStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed redacted receipt returned by [`crate::action::MACOS_IOS_DELIVERY`].
///
/// Never carries local filesystem paths, Team IDs, personal certificate labels, provisioning
/// profiles, UDIDs, CoreDevice IDs, or secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum IosDeliveryReceipt {
    /// Receipt for a completed `phase = "prepare"` order.
    Prepared {
        target_id: TargetId,
        device_alias: String,
        release_id: String,
        source_commit: String,
        marketing_version: String,
        build_number: String,
        unsigned_sha256: Sha256Hex,
        evidence_sha256: Sha256Hex,
        status: IosDeliveryStatus,
        app_launched: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unsigned_bytes: Option<u64>,
    },
    /// Receipt for a completed `phase = "deliver"` order.
    Delivered {
        target_id: TargetId,
        device_alias: String,
        release_id: String,
        source_commit: String,
        marketing_version: String,
        build_number: String,
        unsigned_sha256: Sha256Hex,
        evidence_sha256: Sha256Hex,
        status: IosDeliveryStatus,
        app_launched: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signed_sha256: Option<Sha256Hex>,
    },
}

impl IosDeliveryReceipt {
    /// Verifies this receipt matches the Hub-approved [`IosDeliveryOrder`] and static policy invariants.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when phase, identifiers, digests, version/build
    /// bounds, status/signature pairing, or `app_launched == false` are violated.
    pub fn validate_against(&self, order: &IosDeliveryOrder) -> Result<(), String> {
        match (order, self) {
            (
                IosDeliveryOrder::Prepare {
                    target_id: want_target,
                    device_alias: want_device,
                    release_id: want_release,
                    source_commit: want_commit,
                    ..
                },
                Self::Prepared {
                    target_id,
                    device_alias,
                    release_id,
                    source_commit,
                    marketing_version,
                    build_number,
                    status,
                    app_launched,
                    unsigned_bytes,
                    ..
                },
            ) => {
                if target_id != want_target {
                    return Err("receipt target_id does not match prepare order".into());
                }
                if device_alias != want_device {
                    return Err("receipt device_alias does not match prepare order".into());
                }
                if release_id != want_release {
                    return Err("receipt release_id does not match prepare order".into());
                }
                if source_commit != want_commit {
                    return Err("receipt source_commit does not match prepare order".into());
                }
                if !is_valid_marketing_version(marketing_version) {
                    return Err("receipt marketing_version is invalid".into());
                }
                if parse_build_number(build_number).is_none() {
                    return Err("receipt build_number is invalid".into());
                }
                if *status != IosDeliveryStatus::Prepared {
                    return Err("prepared receipt must report status=prepared".into());
                }
                if *app_launched {
                    return Err("receipt must confirm app_launched is false".into());
                }
                if let Some(bytes) = unsigned_bytes
                    && (*bytes == 0 || *bytes > MAX_UNSIGNED_ARCHIVE_BYTES)
                {
                    return Err(format!(
                        "receipt unsigned_bytes {bytes} must be within 1..={MAX_UNSIGNED_ARCHIVE_BYTES}"
                    ));
                }
                Ok(())
            }
            (
                IosDeliveryOrder::Deliver {
                    target_id: want_target,
                    device_alias: want_device,
                    release_id: want_release,
                    source_commit: want_commit,
                    build_number: want_build,
                    unsigned_sha256: want_unsigned,
                    evidence_sha256: want_evidence,
                    ..
                },
                Self::Delivered {
                    target_id,
                    device_alias,
                    release_id,
                    source_commit,
                    marketing_version,
                    build_number,
                    unsigned_sha256,
                    evidence_sha256,
                    status,
                    app_launched,
                    signed_sha256,
                },
            ) => {
                if target_id != want_target {
                    return Err("receipt target_id does not match deliver order".into());
                }
                if device_alias != want_device {
                    return Err("receipt device_alias does not match deliver order".into());
                }
                if release_id != want_release {
                    return Err("receipt release_id does not match deliver order".into());
                }
                if source_commit != want_commit {
                    return Err("receipt source_commit does not match deliver order".into());
                }
                if !is_valid_marketing_version(marketing_version) {
                    return Err("receipt marketing_version is invalid".into());
                }
                if build_number != want_build {
                    return Err("receipt build_number does not match deliver order".into());
                }
                if unsigned_sha256 != want_unsigned {
                    return Err("receipt unsigned_sha256 does not match deliver order".into());
                }
                if evidence_sha256 != want_evidence {
                    return Err("receipt evidence_sha256 does not match deliver order".into());
                }
                if *app_launched {
                    return Err("receipt must confirm app_launched is false".into());
                }
                match status {
                    IosDeliveryStatus::Prepared => {
                        return Err("delivered receipt must not report status=prepared".into());
                    }
                    IosDeliveryStatus::Installed | IosDeliveryStatus::AlreadyInstalled
                        if signed_sha256.is_none() =>
                    {
                        return Err(format!(
                            "receipt status {status} requires a verified signed_sha256"
                        ));
                    }
                    IosDeliveryStatus::SkippedEqual if signed_sha256.is_some() => {
                        return Err(
                            "receipt status skipped_equal must not carry signed_sha256".into()
                        );
                    }
                    _ => {}
                }
                Ok(())
            }
            _ => Err("receipt phase does not match order phase".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SAMPLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const SAMPLE_SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SAMPLE_SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SAMPLE_SHA_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    fn sample_target() -> TargetId {
        TargetId::parse("acme-ios").expect("valid target")
    }

    fn sample_input() -> IosObjectInput {
        IosObjectInput {
            object_key: ObjectKey::parse("ios-in-0123456789ab-aaaaaaaaaaaaaaaa-a0").expect("key"),
            sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
            bytes: 12_345_678,
            carrier: Carrier::Nats,
        }
    }

    fn sample_prepare() -> IosDeliveryOrder {
        let target_id = sample_target();
        IosDeliveryOrder::Prepare {
            release_id: release_id_for_target(&target_id, SAMPLE_COMMIT).expect("release id"),
            target_id,
            device_alias: "primary-phone".into(),
            repository: "acme/mobile-app".into(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 123_456,
            ci_run_attempt: 1,
            ci_artifact_id: 777_888,
            input: sample_input(),
        }
    }

    fn sample_deliver() -> IosDeliveryOrder {
        let target_id = sample_target();
        IosDeliveryOrder::Deliver {
            release_id: release_id_for_target(&target_id, SAMPLE_COMMIT).expect("release id"),
            target_id,
            device_alias: "primary-phone".into(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 123_456,
            ci_run_attempt: 1,
            build_number: "101".into(),
            unsigned_sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
            evidence_sha256: Sha256Hex::parse(SAMPLE_SHA_B).expect("sha"),
        }
    }

    #[test]
    fn orders_round_trip_with_internal_phase_tag_and_budgets() {
        let prep = sample_prepare();
        prep.validate().expect("prepare valid");
        assert_eq!(prep.timeout(), PREPARE_TIMEOUT);
        assert_eq!(prep.work_budget(), PREPARE_WORK_BUDGET);
        let prep_wire = serde_json::to_value(&prep).expect("serialize prepare");
        assert_eq!(prep_wire["phase"], json!("prepare"));
        assert_eq!(prep_wire["target_id"], json!("acme-ios"));
        assert_eq!(prep_wire["device_alias"], json!("primary-phone"));
        assert_eq!(
            prep_wire["release_id"],
            json!(format!("acme-ios-{SAMPLE_COMMIT}"))
        );
        let prep_back: IosDeliveryOrder = serde_json::from_value(prep_wire).expect("deserialize");
        assert_eq!(prep_back, prep);

        let deliv = sample_deliver();
        deliv.validate().expect("deliver valid");
        assert_eq!(deliv.timeout(), DELIVER_TIMEOUT);
        assert_eq!(deliv.work_budget(), DELIVER_WORK_BUDGET);
        let deliv_wire = serde_json::to_value(&deliv).expect("serialize deliver");
        assert_eq!(deliv_wire["phase"], json!("deliver"));
        assert_eq!(deliv_wire["build_number"], json!("101"));
        let deliv_back: IosDeliveryOrder = serde_json::from_value(deliv_wire).expect("deserialize");
        assert_eq!(deliv_back, deliv);
    }

    /// An agent from before the field refuses any member it does not know, so an order for the broker must look to it as it
    /// always did. This agent reads both.
    #[test]
    fn an_input_names_its_carrier_only_for_the_bulk_lane() {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[expect(dead_code, reason = "only whether it decodes counts")]
        struct FormerInput {
            object_key: ObjectKey,
            sha256: Sha256Hex,
            bytes: u64,
        }
        let former = |order: &serde_json::Value| {
            serde_json::from_value::<FormerInput>(order["input"].clone()).is_ok()
        };
        let named = |carrier| {
            let mut order = sample_prepare();
            if let IosDeliveryOrder::Prepare { input, .. } = &mut order {
                input.carrier = carrier;
            }
            order.validate().expect("valid order");
            order
        };

        let nats = serde_json::to_value(named(Carrier::Nats)).expect("serialize");
        assert_eq!(
            nats["input"],
            json!({
                "object_key": "ios-in-0123456789ab-aaaaaaaaaaaaaaaa-a0",
                "sha256": SAMPLE_SHA_A,
                "bytes": 12_345_678,
            })
        );
        assert!(former(&nats));
        let bulk = serde_json::to_value(named(Carrier::Bulk)).expect("serialize");
        assert_eq!(bulk["input"]["carrier"], json!("bulk"));
        assert!(!former(&bulk));
        for (wire, carrier) in [(nats, Carrier::Nats), (bulk.clone(), Carrier::Bulk)] {
            let order: IosDeliveryOrder = serde_json::from_value(wire).expect("deserialize");
            assert_eq!(order, named(carrier));
        }

        for (member, value) in [("carrier", json!("pigeon")), ("ticket", json!("synthetic"))] {
            let mut wire = bulk.clone();
            wire["input"][member] = value;
            assert!(
                serde_json::from_value::<IosDeliveryOrder>(wire).is_err(),
                "{member}"
            );
        }
        assert!(!crate::CAPABILITIES.contains(&IOS_DELIVERY_BULK_INPUT_CAPABILITY));
    }

    #[test]
    fn rejects_invalid_fields_unknown_wire_fields_and_mismatched_release_id() {
        // Unknown sensitive fields must NEVER be accepted on the wire.
        for base in [sample_prepare(), sample_deliver()] {
            for forbidden in [
                "team_id",
                "udid",
                "coredevice_id",
                "bundle_id",
                "entitlements",
                "profile_path",
                "extensions",
            ] {
                let mut wire = serde_json::to_value(&base).expect("serialize");
                wire[forbidden] = json!("injected");
                assert!(
                    serde_json::from_value::<IosDeliveryOrder>(wire).is_err(),
                    "unknown field {forbidden:?} must be rejected"
                );
            }
        }

        // Invalid target_id rejected on deserialize.
        let mut wire_bad_target = serde_json::to_value(sample_prepare()).expect("serialize");
        wire_bad_target["target_id"] = json!("UPPER_BAD");
        assert!(serde_json::from_value::<IosDeliveryOrder>(wire_bad_target).is_err());

        // Invalid device_alias rejected on validate.
        for bad_alias in [
            "",
            "-leading-dash",
            "UpperPhone",
            "has space",
            "a..b",
            "a/b",
            &"a".repeat(65),
        ] {
            let mut order = sample_prepare();
            if let IosDeliveryOrder::Prepare {
                ref mut device_alias,
                ..
            } = order
            {
                *device_alias = bad_alias.into();
            }
            assert!(
                order.validate().is_err(),
                "device_alias {bad_alias:?} must be rejected"
            );
        }

        // Mismatched release_id rejected.
        let mut bad_release = sample_prepare();
        if let IosDeliveryOrder::Prepare {
            ref mut release_id, ..
        } = bad_release
        {
            *release_id = format!("other-app-{SAMPLE_COMMIT}");
        }
        assert!(bad_release.validate().is_err());

        // Invalid repository rejected.
        for bad_repo in [
            "",
            "just-owner",
            "a/b/c",
            "/repo",
            "owner/",
            "../evil",
            "owner/..",
            "owner/bad repo",
        ] {
            let mut order = sample_prepare();
            if let IosDeliveryOrder::Prepare {
                ref mut repository, ..
            } = order
            {
                *repository = bad_repo.into();
            }
            assert!(
                order.validate().is_err(),
                "repository {bad_repo:?} must be rejected"
            );
        }

        // Bad commit & build numbers rejected.
        let mut bad_commit = sample_deliver();
        if let IosDeliveryOrder::Deliver {
            ref mut source_commit,
            ..
        } = bad_commit
        {
            *source_commit = "ABCDEF".into();
        }
        assert!(bad_commit.validate().is_err());

        for bad_build in ["", "0", "0101", "-5", "1.2", "abc"] {
            let mut order = sample_deliver();
            if let IosDeliveryOrder::Deliver {
                ref mut build_number,
                ..
            } = order
            {
                *build_number = bad_build.into();
            }
            assert!(
                order.validate().is_err(),
                "build_number {bad_build:?} must be rejected"
            );
        }

        // Bad input bytes rejected.
        for bad_bytes in [0, MAX_UNSIGNED_ARCHIVE_BYTES + 1] {
            let mut order = sample_prepare();
            if let IosDeliveryOrder::Prepare { ref mut input, .. } = order {
                input.bytes = bad_bytes;
            }
            assert!(order.validate().is_err());
        }
    }

    #[test]
    fn receipts_round_trip_and_validate_against_orders() {
        let prep_order = sample_prepare();
        let target_id = sample_target();
        let prepared = IosDeliveryReceipt::Prepared {
            target_id: target_id.clone(),
            device_alias: "primary-phone".into(),
            release_id: format!("acme-ios-{SAMPLE_COMMIT}"),
            source_commit: SAMPLE_COMMIT.into(),
            marketing_version: "1.2.3".into(),
            build_number: "101".into(),
            unsigned_sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
            evidence_sha256: Sha256Hex::parse(SAMPLE_SHA_B).expect("sha"),
            status: IosDeliveryStatus::Prepared,
            app_launched: false,
            unsigned_bytes: Some(12_345_678),
        };
        prepared
            .validate_against(&prep_order)
            .expect("prepared receipt valid");
        let prep_wire = serde_json::to_value(&prepared).expect("serialize");
        assert_eq!(prep_wire["phase"], json!("prepared"));
        assert_eq!(prep_wire["status"], json!("prepared"));
        assert_eq!(prep_wire["app_launched"], json!(false));
        assert_eq!(
            serde_json::from_value::<IosDeliveryReceipt>(prep_wire).expect("deserialize"),
            prepared
        );

        let deliv_order = sample_deliver();
        let delivered = IosDeliveryReceipt::Delivered {
            target_id: target_id.clone(),
            device_alias: "primary-phone".into(),
            release_id: format!("acme-ios-{SAMPLE_COMMIT}"),
            source_commit: SAMPLE_COMMIT.into(),
            marketing_version: "1.2.3".into(),
            build_number: "101".into(),
            unsigned_sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
            evidence_sha256: Sha256Hex::parse(SAMPLE_SHA_B).expect("sha"),
            status: IosDeliveryStatus::Installed,
            app_launched: false,
            signed_sha256: Some(Sha256Hex::parse(SAMPLE_SHA_C).expect("sha")),
        };
        delivered
            .validate_against(&deliv_order)
            .expect("delivered receipt valid");
        let deliv_wire = serde_json::to_value(&delivered).expect("serialize");
        assert_eq!(deliv_wire["phase"], json!("delivered"));
        assert_eq!(deliv_wire["status"], json!("installed"));
        assert_eq!(
            serde_json::from_value::<IosDeliveryReceipt>(deliv_wire).expect("deserialize"),
            delivered
        );

        // Cross-phase and app_launched=true rejected.
        assert!(prepared.validate_against(&deliv_order).is_err());
        assert!(delivered.validate_against(&prep_order).is_err());

        let launched = IosDeliveryReceipt::Delivered {
            target_id,
            device_alias: "primary-phone".into(),
            release_id: format!("acme-ios-{SAMPLE_COMMIT}"),
            source_commit: SAMPLE_COMMIT.into(),
            marketing_version: "1.2.3".into(),
            build_number: "101".into(),
            unsigned_sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
            evidence_sha256: Sha256Hex::parse(SAMPLE_SHA_B).expect("sha"),
            status: IosDeliveryStatus::Installed,
            app_launched: true,
            signed_sha256: Some(Sha256Hex::parse(SAMPLE_SHA_C).expect("sha")),
        };
        assert!(launched.validate_against(&deliv_order).is_err());
    }

    #[test]
    fn transient_error_classification_excludes_policy_and_evidence_failures() {
        assert!(error_code::is_transient(error_code::UNAVAILABLE));
        assert!(error_code::is_transient(error_code::BUSY));
        assert!(error_code::is_transient(error_code::SESSION_UNAVAILABLE));

        for non_retryable in [
            error_code::VALIDATION_FAILED,
            error_code::HOST_REFUSED,
            error_code::POLICY_VIOLATION,
            error_code::EVIDENCE_INVALID,
            error_code::PREPARE_FAILED,
            error_code::DELIVER_FAILED,
        ] {
            assert!(
                !error_code::is_transient(non_retryable),
                "{non_retryable} must not be transient"
            );
        }
    }
}

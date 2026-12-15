//! Hub-internal policy, authorization, transfer, and idempotent dispatch for `macos.app_sign`.
//!
//! This module is restricted to trusted Hub Rust release orchestration under strict control-plane
//! authority ([`crate::access::has_control_plane_authority`]). Policy is compiled statically under
//! `hardimpactdev/orbit`, team `9SVJ4SYB9B`, and node `mini`. Agent Station (`Conn Server.app`) is
//! the sole operable release target; Commander (`Conn GPUI.app`) remains in the closed target
//! schema to preserve unsigned packaging preparation, while release signing execution is
//! explicitly refused pending owner decision because Commander's on-demand CEF framework is
//! incompatible with hardened runtime under the current no-entitlements policy. Callers cannot
//! select arbitrary repositories, signing identities, target nodes, bundle identifiers, helpers,
//! flags, or commands, and must supply a validated [`ApprovedRelease`] binding an immutable
//! `expected_input_sha256`.
//!
//! Artifacts travel exclusively through the existing JetStream object channels (`<prefix>-in-mini`
//! and `<prefix>-out-mini`) with immutable byte-count and SHA-256 verification on both ends.
//! Sealed [`AppSignOrder`] payloads and SQLite `operations` records never store raw archive bytes,
//! and the Hub never retains signed ZIP bytes after returning them once.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;
use std::time::Duration;

use axum::http::StatusCode;
use data_encoding::HEXLOWER;
use orbit_proto::action;
use orbit_proto::macos_signing::{
    AppSignOrder, AppSignReceipt, ApprovedBundle, ApprovedHelper, DEVELOPER_ID_APPLICATION_OID,
    DEVELOPER_ID_CA_OID, InputArchive, MAX_ARCHIVE_BYTES, ObjectKey, SIGNING_HOST, Sha256Hex,
    TRANSFER_TIMEOUT, TRUSTED_TEAM_ID, is_valid_release_version, is_valid_source_commit,
};
use orbit_proto::object;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::AppState;
use crate::access::{self, Caller};
use crate::api::{ApiError, constant_time_eq};
use crate::db::{self, Operation, Status, idempotency as idb};
use crate::locks::{Claim, Key, ResourceKind};
use crate::objects::{self, Expected, Place, TakeVerifiedError};
use crate::operations::{self, JobError, JobResult};

/// The sole repository approved for Hub-dispatched macOS release signing.
pub const APPROVED_REPOSITORY: &str = "hardimpactdev/orbit";

/// The sole Apple Developer ID TeamIdentifier approved for Hub-dispatched release signing.
pub const APPROVED_TEAM_ID: &str = TRUSTED_TEAM_ID;

/// The sole Orbit signing node approved for Hub-dispatched macOS release signing.
pub const APPROVED_SIGNING_NODE: &str = SIGNING_HOST;

/// Required Apple certificate class resolved on `mini` for [`APPROVED_TEAM_ID`] (no personal
/// certificate display name is assumed or hardcoded).
pub const APPROVED_CERTIFICATE_CLASS: &str = "Developer ID Application";

/// Required Apple Developer ID Certification Authority intermediate OID.
pub const APPROVED_DEVELOPER_ID_CA_OID: &str = DEVELOPER_ID_CA_OID;

/// Required Apple Developer ID Application leaf certificate OID.
pub const APPROVED_DEVELOPER_ID_APPLICATION_OID: &str = DEVELOPER_ID_APPLICATION_OID;

/// Default best-effort bound for deleting each temporary transfer object on cleanup.
pub const CLEANUP_TIMEOUT: Duration = Duration::from_secs(15);

/// Local ZIP file header signature (`PK\x03\x04`).
const ZIP_LOCAL_HEADER_MAGIC: [u8; 4] = *b"PK\x03\x04";

/// Additional Hub-side error codes complementing [`orbit_proto::macos_signing::error_code`].
pub mod error_code {
    pub use orbit_proto::macos_signing::error_code::*;

    /// Caller lacks Hub control-plane authority or presented an invalid peer identity.
    pub const CALLER_FORBIDDEN: &str = "macos_signing.caller_forbidden";
    /// Agent receipt was malformed or violated the approved Hub policy or sent order.
    pub const BAD_RECEIPT: &str = "macos_signing.bad_receipt";
    /// Signed archive in `mini`'s out-bucket was missing or could not be read.
    pub const OUTPUT_UNAVAILABLE: &str = "macos_signing.output_unavailable";
    /// Signed archive bytes did not match the receipt's size or SHA-256 digest, or were not a ZIP.
    pub const OUTPUT_MISMATCH: &str = "macos_signing.output_mismatch";
    /// Prior signing succeeded for this idempotency key, but its signed ZIP was already consumed
    /// and is not retained by the Hub.
    pub const ARTIFACT_NOT_RETAINED: &str = "macos_signing.artifact_not_retained";
}

/// Closed set of Hub-recognized macOS release targets under `hardimpactdev/orbit`.
///
/// Only [`Self::AgentStation`] is currently operable for release signing execution.
/// [`Self::Commander`] is kept in the schema to preserve unsigned preparation while release
/// signing execution is explicitly refused pending owner decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReleaseTarget {
    /// Agent Station (`Conn Server.app`, `com.nckrtl.conn-server`, no nested helpers) — sole
    /// operable release target.
    AgentStation,
    /// Commander (`Conn GPUI.app`, `com.nckrtl.conn`, browser-panel + database-helper) — schema
    /// retained for unsigned preparation; release signing execution is refused pending owner
    /// decision due to on-demand CEF framework incompatibility with hardened runtime.
    Commander,
}

/// Immutable static signing policy for one [`ReleaseTarget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovedPolicy {
    /// Closed release target selector.
    pub target: ReleaseTarget,
    /// Stable policy identifier recorded in Operation inputs and fingerprints.
    pub id: &'static str,
    /// Sole approved source repository (`hardimpactdev/orbit`).
    pub repository: &'static str,
    /// Sole approved signing node (`mini`).
    pub signing_node: &'static str,
    /// Sole approved Apple Developer TeamIdentifier (`9SVJ4SYB9B`).
    pub team_id: &'static str,
    /// Required Apple certificate class (`Developer ID Application`), resolved on `mini` by team
    /// and OIDs without hardcoding a personal display name.
    pub certificate_class: &'static str,
    /// Required Apple Developer ID CA intermediate OID.
    pub developer_id_ca_oid: &'static str,
    /// Required Apple Developer ID Application leaf OID.
    pub developer_id_application_oid: &'static str,
    /// Approved protocol bundle identity (`Conn Server.app` or `Conn GPUI.app`).
    pub bundle: ApprovedBundle,
    /// Exact approved nested helpers signed inside-out before the outer `.app`.
    pub helpers: &'static [ApprovedHelper],
}

const AGENT_STATION_POLICY: ApprovedPolicy = ApprovedPolicy {
    target: ReleaseTarget::AgentStation,
    id: "agent-station",
    repository: APPROVED_REPOSITORY,
    signing_node: APPROVED_SIGNING_NODE,
    team_id: APPROVED_TEAM_ID,
    certificate_class: APPROVED_CERTIFICATE_CLASS,
    developer_id_ca_oid: APPROVED_DEVELOPER_ID_CA_OID,
    developer_id_application_oid: APPROVED_DEVELOPER_ID_APPLICATION_OID,
    bundle: ApprovedBundle::Station,
    helpers: &[],
};

const COMMANDER_POLICY: ApprovedPolicy = ApprovedPolicy {
    target: ReleaseTarget::Commander,
    id: "commander",
    repository: APPROVED_REPOSITORY,
    signing_node: APPROVED_SIGNING_NODE,
    team_id: APPROVED_TEAM_ID,
    certificate_class: APPROVED_CERTIFICATE_CLASS,
    developer_id_ca_oid: APPROVED_DEVELOPER_ID_CA_OID,
    developer_id_application_oid: APPROVED_DEVELOPER_ID_APPLICATION_OID,
    bundle: ApprovedBundle::ConnGpui,
    helpers: &[
        ApprovedHelper::ConnBrowserPanel,
        ApprovedHelper::ConnDatabaseHelper,
    ],
};

impl ReleaseTarget {
    /// Returns the static approved Hub signing policy for this release target.
    #[must_use]
    pub const fn policy(self) -> &'static ApprovedPolicy {
        match self {
            Self::AgentStation => &AGENT_STATION_POLICY,
            Self::Commander => &COMMANDER_POLICY,
        }
    }

    /// Whether release signing execution is currently operable for this target.
    #[must_use]
    pub const fn is_release_signing_enabled(self) -> bool {
        self.policy().is_release_signing_enabled()
    }
}

impl ApprovedPolicy {
    /// Whether release signing execution is currently operable for this policy's bundle.
    #[must_use]
    pub const fn is_release_signing_enabled(&self) -> bool {
        self.bundle.is_release_signing_enabled()
    }
    /// Exact top-level `.app` bundle name expected in the archive.
    #[must_use]
    pub const fn bundle_name(&self) -> &'static str {
        self.bundle.bundle_name()
    }

    /// Exact `CFBundleIdentifier` enforced for this policy.
    #[must_use]
    pub const fn bundle_id(&self) -> &'static str {
        self.bundle.bundle_id()
    }

    /// Exact main executable name expected inside `Contents/MacOS/`.
    #[must_use]
    pub const fn executable_name(&self) -> &'static str {
        self.bundle.executable_name()
    }

    /// Exact `Contents/Info.plist` key carrying the approved source commit SHA.
    #[must_use]
    pub const fn source_commit_plist_key(&self) -> &'static str {
        self.bundle.source_commit_plist_key()
    }

    /// Strict Apple Developer ID designated requirement for this policy's outer bundle.
    #[must_use]
    pub fn designated_requirement(&self) -> String {
        self.bundle.designated_requirement()
    }

    /// Verifies this static policy enforces the approved certificate class, team, Developer ID
    /// OIDs, and bundle/helper designated requirements.
    ///
    /// # Errors
    /// Returns a diagnostic if any static policy invariant is inconsistent.
    pub fn verify_requirements(&self) -> Result<(), String> {
        if self.certificate_class != APPROVED_CERTIFICATE_CLASS {
            return Err(format!(
                "unexpected certificate class {:?}",
                self.certificate_class
            ));
        }
        if self.team_id != APPROVED_TEAM_ID {
            return Err(format!("unexpected team_id {:?}", self.team_id));
        }
        if self.developer_id_ca_oid != APPROVED_DEVELOPER_ID_CA_OID
            || self.developer_id_application_oid != APPROVED_DEVELOPER_ID_APPLICATION_OID
        {
            return Err("unexpected Developer ID certificate OIDs".into());
        }
        let check_req = |identifier: &str, requirement: &str| {
            let expected = orbit_proto::macos_signing::designated_requirement_for(identifier);
            if requirement != expected {
                return Err(format!(
                    "designated requirement for {identifier:?} does not match approved policy"
                ));
            }
            Ok(())
        };
        check_req(self.bundle_id(), &self.designated_requirement())?;
        let permitted = self.bundle.permitted_helpers();
        for &helper in self.helpers {
            if !permitted.contains(&helper) {
                return Err(format!(
                    "helper {helper:?} is not permitted for bundle {:?}",
                    self.bundle
                ));
            }
            check_req(helper.identifier(), &helper.designated_requirement())?;
        }
        Ok(())
    }
}

/// Validated, immutable release binding for one unsigned macOS `.app` ZIP under
/// [`APPROVED_REPOSITORY`].
///
/// Construction enforces the static policy, approved repository, semantic `release_version`,
/// 40-character lowercase `source_commit`, and mandatory `expected_input_sha256` digest so
/// unapproved or unpinned inputs are unrepresentable at signing boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedRelease {
    target: ReleaseTarget,
    repository: &'static str,
    release_version: String,
    source_commit: String,
    expected_input_sha256: Sha256Hex,
}

impl ApprovedRelease {
    /// Validates and binds one approved macOS release target to its exact source commit and
    /// expected unsigned ZIP digest.
    ///
    /// # Errors
    /// Returns [`SignError::PolicyViolation`] for an unapproved repository or policy violation, or
    /// [`SignError::ValidationFailed`] for a malformed `release_version` or `source_commit`.
    pub fn new(
        target: ReleaseTarget,
        repository: &str,
        release_version: impl Into<String>,
        source_commit: impl Into<String>,
        expected_input_sha256: Sha256Hex,
    ) -> Result<Self, SignError> {
        let policy = target.policy();
        policy
            .verify_requirements()
            .map_err(SignError::PolicyViolation)?;
        if !policy.is_release_signing_enabled() {
            return Err(SignError::PolicyViolation(format!(
                "release signing execution for target {target:?} ({}) is refused pending owner decision: Commander's on-demand CEF framework is incompatible with hardened runtime under the current no-entitlements policy; only Agent Station ({}) is operable",
                policy.bundle_name(),
                ReleaseTarget::AgentStation.policy().bundle_name(),
            )));
        }
        if repository != policy.repository {
            return Err(SignError::PolicyViolation(format!(
                "repository {repository:?} is not approved; only {:?} is permitted",
                policy.repository
            )));
        }
        let release_version = release_version.into();
        if !is_valid_release_version(&release_version) {
            return Err(SignError::ValidationFailed(format!(
                "release_version {release_version:?} must be a valid semantic version (for example 0.7.8)"
            )));
        }
        let source_commit = source_commit.into();
        if !is_valid_source_commit(&source_commit) {
            return Err(SignError::ValidationFailed(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            ));
        }
        Ok(Self {
            target,
            repository: policy.repository,
            release_version,
            source_commit,
            expected_input_sha256,
        })
    }

    /// Closed release target selector (`AgentStation` or `Commander`).
    #[must_use]
    pub const fn target(&self) -> ReleaseTarget {
        self.target
    }

    /// Static Hub policy enforced for this release.
    #[must_use]
    pub const fn policy(&self) -> &'static ApprovedPolicy {
        self.target.policy()
    }

    /// Approved source repository (`hardimpactdev/orbit`).
    #[must_use]
    pub const fn repository(&self) -> &'static str {
        self.repository
    }

    /// Immutable semantic release version verified against `CFBundleShortVersionString`.
    #[must_use]
    pub fn release_version(&self) -> &str {
        &self.release_version
    }

    /// Immutable 40-character lowercase Git commit SHA verified against `Info.plist`.
    #[must_use]
    pub fn source_commit(&self) -> &str {
        &self.source_commit
    }

    /// Mandatory expected SHA-256 of the unsigned input ZIP, verified before dispatch.
    #[must_use]
    pub const fn expected_input_sha256(&self) -> &Sha256Hex {
        &self.expected_input_sha256
    }
}

/// Typed Hub-internal request to sign one [`ApprovedRelease`] unsigned macOS `.app` ZIP on `mini`.
///
/// Node, team, certificate class, bundle ID, helpers, hardened runtime, and entitlements are fixed
/// by static policy; release metadata and expected input SHA-256 come strictly from [`ApprovedRelease`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignReleaseRequest {
    /// Approved immutable release binding with mandatory `expected_input_sha256`.
    pub release: ApprovedRelease,
    /// Idempotency key (`1..=128` ASCII characters from `A-Za-z0-9._:-`).
    pub idempotency_key: String,
}

impl SignReleaseRequest {
    /// Builds a validated signing request from an [`ApprovedRelease`] and `idempotency_key`.
    ///
    /// # Errors
    /// Returns [`SignError::ValidationFailed`] if `idempotency_key` is invalid.
    pub fn new(
        release: ApprovedRelease,
        idempotency_key: impl Into<String>,
    ) -> Result<Self, SignError> {
        let request = Self {
            release,
            idempotency_key: idempotency_key.into(),
        };
        validate_request(&request)?;
        Ok(request)
    }
}

/// Time budgets covering Hub-side transfer staging, spawned Operation execution, and cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigningTimeouts {
    /// Budget for one Hub-side transfer (input staging/hashing, out-bucket setup, or output read).
    pub transfer: Duration,
    /// Overall budget for the spawned Operation (agent order + transfers + signed output readback).
    pub operation: Duration,
    /// Best-effort budget for each post-run JetStream object deletion.
    pub cleanup: Duration,
}

impl Default for SigningTimeouts {
    fn default() -> Self {
        Self {
            transfer: TRANSFER_TIMEOUT,
            operation: operations::action_timeout(action::MACOS_APP_SIGN) + TRANSFER_TIMEOUT,
            cleanup: CLEANUP_TIMEOUT,
        }
    }
}

/// Result of a newly executed Hub-authorized signing run on `mini`.
#[derive(Debug, Clone)]
pub struct SignedRelease {
    /// Recorded Gateway Operation (settled as `succeeded`, containing only metadata and receipt).
    pub operation: Operation,
    /// Static Hub policy enforced for this signing run.
    pub policy: &'static ApprovedPolicy,
    /// Verified typed receipt returned by `mini`.
    pub receipt: AppSignReceipt,
    /// Verified final signed `.app` ZIP bytes whose length and SHA-256 match `receipt`.
    pub archive: Vec<u8>,
}

/// Errors returned by Hub-side macOS release signing.
#[derive(Debug, Clone)]
pub enum SignError {
    /// Caller lacks Hub control-plane authority or has an unrecognized identity.
    Forbidden {
        /// Calling node name (redacted/bounded string for diagnostics).
        caller: String,
        /// Explanation of why authorization was refused.
        message: String,
    },
    /// Request violated a static Hub signing policy invariant (for example wrong repository).
    PolicyViolation(String),
    /// Request metadata or idempotency key failed syntactic validation.
    ValidationFailed(String),
    /// Signing node `mini` is missing, non-macOS, agentless, unkeyed, or offline.
    NodeUnavailable {
        /// Machine-readable error code (`node.not_found`, `node.offline`, or `macos_signing.host_refused`).
        code: &'static str,
        /// Human-readable reason.
        message: String,
    },
    /// Another signing operation is currently in flight on `mini`.
    Busy(String),
    /// A signing request for this `(caller, idempotency_key)` is already in progress (either
    /// currently in-flight or recorded as `queued`/`running`).
    InProgress {
        /// Recorded Operation ID if already persisted in SQLite.
        operation_id: Option<Uuid>,
        /// Human-readable reason.
        message: String,
    },
    /// `Idempotency-Key` was already used for a different target, release, commit, or input ZIP.
    IdempotencyConflict(String),
    /// A prior signing run for this `Idempotency-Key` succeeded, and its signed ZIP was already
    /// consumed and deleted (not retained by the Hub).
    ArtifactNotRetained {
        /// Settled `succeeded` Operation recorded by the original signing run.
        operation: Box<Operation>,
        /// Verified typed receipt recorded in `operation.result`, if present.
        receipt: Option<Box<AppSignReceipt>>,
    },
    /// Unsigned input archive was empty, oversized, truncated, or not a ZIP archive.
    ArchiveInvalid(String),
    /// Unsigned input archive SHA-256 did not match `expected_input_sha256`.
    InputDigestMismatch {
        /// Digest required by the [`ApprovedRelease`].
        expected: Sha256Hex,
        /// Actual SHA-256 computed over the immutable input bytes.
        actual: Sha256Hex,
    },
    /// Input staging, repeat hashing, or signing/output transfer exceeded its timeout budget.
    TimedOut(String),
    /// Object transfer or local file I/O failed before or after the signing order.
    TransferFailed {
        /// Machine-readable error code.
        code: &'static str,
        /// Human-readable reason.
        message: String,
    },
    /// The recorded signing Operation failed (agent failure, bad receipt, timeout, cancellation,
    /// or signed output mismatch), on either the initial run or a repeat of the same key.
    OperationFailed {
        /// Settled Gateway Operation record.
        operation: Box<Operation>,
        /// Machine-readable failure code recorded on the Operation.
        code: String,
        /// Redacted error message recorded on the Operation.
        message: String,
    },
    /// Unexpected internal Gateway or database failure.
    Internal(String),
}

impl SignError {
    /// Returns the stable machine-readable Orbit error code for this error.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::Forbidden { .. } => error_code::CALLER_FORBIDDEN,
            Self::PolicyViolation(_) => error_code::POLICY_VIOLATION,
            Self::ValidationFailed(_) => error_code::VALIDATION_FAILED,
            Self::NodeUnavailable { code, .. } | Self::TransferFailed { code, .. } => code,
            Self::Busy(_) => "operation.target_busy",
            Self::InProgress { .. } => "operation.in_progress",
            Self::IdempotencyConflict(_) => "operation.idempotency_conflict",
            Self::ArtifactNotRetained { .. } => error_code::ARTIFACT_NOT_RETAINED,
            Self::ArchiveInvalid(_) => error_code::ARCHIVE_INVALID,
            Self::InputDigestMismatch { .. } => error_code::INPUT_MISMATCH,
            Self::TimedOut(_) => "operation.timed_out",
            Self::OperationFailed { code, .. } => code.as_str(),
            Self::Internal(_) => "internal",
        }
    }

    /// Returns the canonical non-2xx HTTP status code corresponding to this error.
    #[must_use]
    pub fn http_status(&self) -> StatusCode {
        status_for_error_code(self.code())
    }
}

impl fmt::Display for SignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Forbidden { caller, message } => {
                write!(f, "{}: caller {caller:?}: {message}", self.code())
            }
            Self::PolicyViolation(msg)
            | Self::ValidationFailed(msg)
            | Self::Busy(msg)
            | Self::IdempotencyConflict(msg)
            | Self::ArchiveInvalid(msg)
            | Self::TimedOut(msg)
            | Self::Internal(msg) => write!(f, "{}: {msg}", self.code()),
            Self::InProgress {
                operation_id: Some(id),
                message,
            } => write!(f, "{} (operation {id}): {message}", self.code()),
            Self::InProgress {
                operation_id: None,
                message,
            } => write!(f, "{}: {message}", self.code()),
            Self::ArtifactNotRetained { operation, .. } => write!(
                f,
                "{}: signed archive for operation {} was already consumed and is not retained",
                self.code(),
                operation.id
            ),
            Self::NodeUnavailable { code, message } | Self::TransferFailed { code, message } => {
                write!(f, "{code}: {message}")
            }
            Self::InputDigestMismatch { expected, actual } => write!(
                f,
                "{}: unsigned input SHA-256 {actual} did not match expected {expected}",
                self.code()
            ),
            Self::OperationFailed {
                code,
                message,
                operation,
            } => write!(f, "{code} (operation {}): {message}", operation.id),
        }
    }
}

impl std::error::Error for SignError {}

/// Maps a machine-readable `macos.app_sign` error code to its canonical non-2xx HTTP status.
#[must_use]
pub fn status_for_error_code(code: &str) -> StatusCode {
    match code {
        error_code::CALLER_FORBIDDEN => StatusCode::FORBIDDEN,
        error_code::VALIDATION_FAILED
        | error_code::POLICY_VIOLATION
        | error_code::HOST_REFUSED
        | error_code::ARCHIVE_INVALID
        | error_code::INPUT_MISMATCH => StatusCode::UNPROCESSABLE_ENTITY,
        "operation.target_busy"
        | "operation.in_progress"
        | "operation.idempotency_conflict"
        | orbit_proto::rpc::CANCELLED => StatusCode::CONFLICT,
        error_code::ARTIFACT_NOT_RETAINED => StatusCode::GONE,
        "node.not_found"
        | "node.offline"
        | operations::interrupt::CODE
        | operations::interrupt::RESTORE_CODE
        | error_code::SESSION_UNAVAILABLE
        | error_code::IDENTITY_UNAVAILABLE => StatusCode::SERVICE_UNAVAILABLE,
        "operation.timed_out" => StatusCode::GATEWAY_TIMEOUT,
        error_code::INPUT_UNAVAILABLE
        | error_code::SIGN_FAILED
        | error_code::VERIFY_FAILED
        | error_code::OUTPUT_FAILED
        | error_code::BAD_RECEIPT
        | error_code::OUTPUT_UNAVAILABLE
        | error_code::OUTPUT_MISMATCH => StatusCode::BAD_GATEWAY,
        "internal" => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_GATEWAY,
    }
}

/// Maps a stored Operation error code string onto its static Orbit error code constant.
#[must_use]
pub fn static_error_code(code: &str) -> &'static str {
    match code {
        error_code::CALLER_FORBIDDEN => error_code::CALLER_FORBIDDEN,
        error_code::VALIDATION_FAILED => error_code::VALIDATION_FAILED,
        error_code::HOST_REFUSED => error_code::HOST_REFUSED,
        error_code::SESSION_UNAVAILABLE => error_code::SESSION_UNAVAILABLE,
        error_code::IDENTITY_UNAVAILABLE => error_code::IDENTITY_UNAVAILABLE,
        error_code::INPUT_UNAVAILABLE => error_code::INPUT_UNAVAILABLE,
        error_code::INPUT_MISMATCH => error_code::INPUT_MISMATCH,
        error_code::ARCHIVE_INVALID => error_code::ARCHIVE_INVALID,
        error_code::POLICY_VIOLATION => error_code::POLICY_VIOLATION,
        error_code::SIGN_FAILED => error_code::SIGN_FAILED,
        error_code::VERIFY_FAILED => error_code::VERIFY_FAILED,
        error_code::OUTPUT_FAILED => error_code::OUTPUT_FAILED,
        error_code::BAD_RECEIPT => error_code::BAD_RECEIPT,
        error_code::OUTPUT_UNAVAILABLE => error_code::OUTPUT_UNAVAILABLE,
        error_code::OUTPUT_MISMATCH => error_code::OUTPUT_MISMATCH,
        error_code::ARTIFACT_NOT_RETAINED => error_code::ARTIFACT_NOT_RETAINED,
        "operation.target_busy" => "operation.target_busy",
        "operation.in_progress" => "operation.in_progress",
        "operation.idempotency_conflict" => "operation.idempotency_conflict",
        "operation.timed_out" => "operation.timed_out",
        operations::interrupt::CODE => operations::interrupt::CODE,
        operations::interrupt::RESTORE_CODE => operations::interrupt::RESTORE_CODE,
        "node.offline" => "node.offline",
        "node.not_found" => "node.not_found",
        "internal" => "internal",
        orbit_proto::rpc::CANCELLED => orbit_proto::rpc::CANCELLED,
        _ => error_code::SIGN_FAILED,
    }
}

/// Converts a [`SignError`] into an Orbit [`ApiError`] with its canonical non-2xx HTTP status.
///
/// Repeated requests never become HTTP `200 OK`: prior failures preserve their original code and
/// status, in-progress/queued/busy keys return `409 operation.in_progress`, and prior succeeded
/// runs whose ZIP was already consumed return `410 macos_signing.artifact_not_retained`.
#[must_use]
pub fn sign_error_to_api(error: SignError) -> ApiError {
    match error {
        SignError::Forbidden { message, .. } => {
            ApiError::new(StatusCode::FORBIDDEN, error_code::CALLER_FORBIDDEN, message)
        }
        SignError::PolicyViolation(message) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::POLICY_VIOLATION,
            message,
        ),
        SignError::ValidationFailed(message) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::VALIDATION_FAILED,
            message,
        ),
        SignError::NodeUnavailable { code, message } => {
            ApiError::new(status_for_error_code(code), code, message)
        }
        SignError::Busy(message) => ApiError::conflict("operation.target_busy", message),
        SignError::InProgress {
            operation_id,
            message,
        } => {
            let api = ApiError::conflict("operation.in_progress", message);
            match operation_id {
                Some(id) => api.with_details(json!({ "operation_id": id })),
                None => api,
            }
        }
        SignError::IdempotencyConflict(message) => {
            ApiError::conflict("operation.idempotency_conflict", message)
        }
        SignError::ArtifactNotRetained { operation, receipt } => ApiError::new(
            StatusCode::GONE,
            error_code::ARTIFACT_NOT_RETAINED,
            format!(
                "Signed archive for operation {} was already consumed and is not retained. Use a new Idempotency-Key to run a fresh signing operation.",
                operation.id
            ),
        )
        .with_details(json!({
            "operation_id": operation.id,
            "receipt": receipt,
        })),
        SignError::ArchiveInvalid(message) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::ARCHIVE_INVALID,
            message,
        ),
        SignError::InputDigestMismatch { expected, actual } => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::INPUT_MISMATCH,
            format!("unsigned input SHA-256 {actual} did not match expected {expected}"),
        ),
        SignError::TimedOut(message) => {
            ApiError::new(StatusCode::GATEWAY_TIMEOUT, "operation.timed_out", message)
        }
        SignError::TransferFailed { code, message } => {
            ApiError::new(status_for_error_code(code), code, message)
        }
        SignError::OperationFailed {
            operation,
            code,
            message,
        } => {
            let static_code = static_error_code(&code);
            ApiError::new(status_for_error_code(static_code), static_code, message)
                .with_details(json!({ "operation_id": operation.id }))
        }
        SignError::Internal(message) => {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
        }
    }
}

impl From<SignError> for ApiError {
    fn from(error: SignError) -> Self {
        sign_error_to_api(error)
    }
}

/// Resolves the authenticated Hub control-plane [`Caller`] for internal Hub release entry points.
///
/// # Errors
/// Returns [`SignError::Forbidden`] if no Gateway control-plane node is registered with a valid
/// WireGuard identity, or [`SignError::Internal`] on a database error.
pub async fn hub_caller(state: &AppState) -> Result<Caller, SignError> {
    let gateway_name = access::gateway_node(state)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
        .ok_or_else(|| SignError::Forbidden {
            caller: String::new(),
            message: "no Hub control-plane node is configured".into(),
        })?;
    let node = db::get_node(&gateway_name)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
        .ok_or_else(|| SignError::Forbidden {
            caller: gateway_name.clone(),
            message: "configured Hub control-plane node is not registered".into(),
        })?;
    let ip = node
        .wireguard_ip
        .as_deref()
        .and_then(access::canonical_address)
        .ok_or_else(|| SignError::Forbidden {
            caller: gateway_name.clone(),
            message: "configured Hub control-plane node has no canonical WireGuard IP".into(),
        })?;
    let caller = access::caller(ip)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
        .filter(|peer| peer.node == gateway_name)
        .ok_or_else(|| SignError::Forbidden {
            caller: gateway_name,
            message: "could not verify Hub control-plane caller identity".into(),
        })?;
    authorize_caller(state, &caller).await?;
    Ok(caller)
}

/// Verifies `caller` has strict Hub control-plane authority (serving host or active `gateway` role)
/// and matches the registered node's identity scope.
///
/// Ordinary peers, `mini` itself, CI runners, and external nodes holding only a `node_access` grant
/// to the Gateway are refused.
///
/// # Errors
/// Returns [`SignError::Forbidden`] when the caller lacks control-plane authority or its identity
/// does not match the registered node record.
pub async fn authorize_caller(state: &AppState, caller: &Caller) -> Result<(), SignError> {
    let refused = |message: &str| SignError::Forbidden {
        caller: caller.node.clone(),
        message: message.to_owned(),
    };
    if caller.node.is_empty() || caller.idempotency_scope.is_empty() {
        return Err(refused("authenticated Hub control-plane caller required"));
    }
    let is_control_plane = access::has_control_plane_authority(state, &caller.node)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?;
    if !is_control_plane {
        return Err(refused(
            "only Hub control-plane authority may initiate macOS release signing",
        ));
    }
    let Some(node) = db::get_node(&caller.node)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
    else {
        return Err(refused("caller node is not registered"));
    };
    let Some(ip) = node
        .wireguard_ip
        .as_deref()
        .and_then(access::canonical_address)
    else {
        return Err(refused("caller node has no canonical WireGuard IP"));
    };
    let Some(expected) = access::caller(ip)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
    else {
        return Err(refused("caller node identity could not be verified"));
    };
    if expected.node != caller.node || expected.idempotency_scope != caller.idempotency_scope {
        return Err(refused(
            "caller identity scope does not match registered node",
        ));
    }
    Ok(())
}

/// Validates static policy and syntactic invariants on `request`, returning its [`ApprovedPolicy`].
///
/// # Errors
/// Returns [`SignError::PolicyViolation`] for policy violations or [`SignError::ValidationFailed`]
/// for malformed idempotency keys or release metadata.
pub fn validate_request(
    request: &SignReleaseRequest,
) -> Result<&'static ApprovedPolicy, SignError> {
    let policy = request.release.policy();
    policy
        .verify_requirements()
        .map_err(SignError::PolicyViolation)?;
    if !policy.is_release_signing_enabled() {
        return Err(SignError::PolicyViolation(format!(
            "release signing execution for target {:?} ({}) is refused pending owner decision",
            request.release.target(),
            policy.bundle_name(),
        )));
    }
    if request.release.repository() != policy.repository {
        return Err(SignError::PolicyViolation(format!(
            "repository {:?} is not approved; only {:?} is permitted",
            request.release.repository(),
            policy.repository
        )));
    }
    if !is_valid_release_version(request.release.release_version()) {
        return Err(SignError::ValidationFailed(format!(
            "release_version {:?} must be a valid semantic version (for example 0.7.8)",
            request.release.release_version()
        )));
    }
    if !is_valid_source_commit(request.release.source_commit()) {
        return Err(SignError::ValidationFailed(
            "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
        ));
    }
    if !idb::is_valid_key(&request.idempotency_key) {
        return Err(SignError::ValidationFailed(
            "idempotency_key must have 1 to 128 characters from A-Z a-z 0-9 . _ : -".into(),
        ));
    }
    Ok(policy)
}

/// Hub internal release entry point: signs one approved unsigned macOS `.app` ZIP on `mini`
/// using the existing Gateway authorization, idempotency, Operation, sealed order bus, and
/// JetStream object transfer channels.
///
/// Repeated requests with an already-seen `(caller, idempotency_key)` never return a new
/// [`SignedRelease`]: concurrent or running/queued repeats fail with [`SignError::InProgress`],
/// failed repeats return [`SignError::OperationFailed`] with the original code, mismatching inputs
/// fail with [`SignError::IdempotencyConflict`], and already-consumed successes fail with
/// [`SignError::ArtifactNotRetained`].
///
/// # Errors
/// Returns [`SignError`] on authorization failure, policy/validation error, idempotency conflict or
/// non-reusable repeat, unavailable or busy `mini`, archive/digest mismatch, transfer or operation
/// timeout, agent failure, bad receipt, or signed output mismatch.
pub async fn sign_release<R>(
    state: &AppState,
    caller: &Caller,
    request: SignReleaseRequest,
    input: R,
) -> Result<SignedRelease, SignError>
where
    R: AsyncRead + Unpin,
{
    sign_release_with_timeouts(state, caller, request, input, SigningTimeouts::default()).await
}

/// [`sign_release`] with explicit [`SigningTimeouts`] for transfer, operation, and cleanup bounds.
///
/// # Errors
/// Returns [`SignError`] under the same conditions as [`sign_release`].
pub async fn sign_release_with_timeouts<R>(
    state: &AppState,
    caller: &Caller,
    request: SignReleaseRequest,
    input: R,
    timeouts: SigningTimeouts,
) -> Result<SignedRelease, SignError>
where
    R: AsyncRead + Unpin,
{
    authorize_caller(state, caller).await?;
    let policy = validate_request(&request)?;

    let key_claim =
        try_acquire_idempotency_key(state, &caller.idempotency_scope, &request.idempotency_key)
            .await?;

    // Check idempotency before touching NATS object storage or node locks.
    if let Some(existing) = idb::find(
        &caller.idempotency_scope,
        action::MACOS_APP_SIGN,
        &request.idempotency_key,
    )
    .await
    .map_err(|err| SignError::Internal(err.to_string()))?
    {
        return handle_existing_key(&request, policy, existing, input, timeouts.transfer).await;
    }

    ensure_signing_node_ready(state, policy).await?;

    let signing_claim = state
        .locks
        .try_claim([Key::new(ResourceKind::MacosSigning, policy.signing_node)])
        .map_err(|_| {
            SignError::Busy(format!(
                "signing node {} already has an active macOS release signing operation",
                policy.signing_node
            ))
        })?;

    let input_object = fresh_object_key("sign-in")?;
    let output_object = fresh_object_key("sign-out")?;
    let mut staging_guard = StagingCleanupGuard {
        state: state.clone(),
        node: policy.signing_node,
        object: Some(input_object.clone()),
        timeout: timeouts.cleanup,
    };

    let written = match tokio::time::timeout(timeouts.transfer, async {
        let mut checked_input = sniff_zip_reader(input).await?;
        objects::put_verified_for_node(
            state,
            policy.signing_node,
            input_object.as_str(),
            &mut checked_input,
            MAX_ARCHIVE_BYTES,
        )
        .await
        .map_err(|err| {
            if err.contains("must hold 1 to") {
                SignError::ArchiveInvalid(err)
            } else {
                SignError::TransferFailed {
                    code: error_code::INPUT_UNAVAILABLE,
                    message: err,
                }
            }
        })
    })
    .await
    {
        Ok(Ok(written)) => written,
        Ok(Err(err)) => {
            delete_object_bounded(
                state,
                Place::In(policy.signing_node),
                input_object.as_str(),
                timeouts.cleanup,
            )
            .await;
            staging_guard.disarm();
            return Err(err);
        }
        Err(_) => {
            delete_object_bounded(
                state,
                Place::In(policy.signing_node),
                input_object.as_str(),
                timeouts.cleanup,
            )
            .await;
            staging_guard.disarm();
            return Err(SignError::TimedOut(format!(
                "timed out staging unsigned archive after {}s",
                timeouts.transfer.as_secs()
            )));
        }
    };

    let input_sha256 = Sha256Hex::parse(&written.sha256)
        .ok_or_else(|| SignError::Internal("computed input SHA-256 was not valid hex".into()))?;
    let expected = request.release.expected_input_sha256();
    if !constant_time_eq(
        input_sha256.as_str().as_bytes(),
        expected.as_str().as_bytes(),
    ) {
        delete_object_bounded(
            state,
            Place::In(policy.signing_node),
            input_object.as_str(),
            timeouts.cleanup,
        )
        .await;
        staging_guard.disarm();
        return Err(SignError::InputDigestMismatch {
            expected: expected.clone(),
            actual: input_sha256,
        });
    }

    match tokio::time::timeout(
        timeouts.transfer,
        objects::ensure_out_bucket(state, policy.signing_node),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            delete_object_bounded(
                state,
                Place::In(policy.signing_node),
                input_object.as_str(),
                timeouts.cleanup,
            )
            .await;
            staging_guard.disarm();
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_UNAVAILABLE,
                message: err,
            });
        }
        Err(_) => {
            delete_object_bounded(
                state,
                Place::In(policy.signing_node),
                input_object.as_str(),
                timeouts.cleanup,
            )
            .await;
            staging_guard.disarm();
            return Err(SignError::TimedOut(format!(
                "timed out preparing signing out-bucket after {}s",
                timeouts.transfer.as_secs()
            )));
        }
    }

    let order = AppSignOrder {
        bundle: policy.bundle,
        helpers: policy.helpers.to_vec(),
        expected_bundle_id: policy.bundle_id().to_owned(),
        release_version: request.release.release_version().to_owned(),
        source_commit: request.release.source_commit().to_owned(),
        input: InputArchive {
            object: input_object.clone(),
            sha256: input_sha256.clone(),
            bytes: written.bytes,
        },
        output_object: output_object.clone(),
    };
    if let Err(err) = order.validate() {
        delete_object_bounded(
            state,
            Place::In(policy.signing_node),
            input_object.as_str(),
            timeouts.cleanup,
        )
        .await;
        staging_guard.disarm();
        return Err(SignError::PolicyViolation(err));
    }

    let fingerprint = request_fingerprint(policy, &request, input_sha256.as_str(), written.bytes);
    let op_input = json!({
        "policy": policy.id,
        "bundle": policy.bundle,
        "bundle_id": policy.bundle_id(),
        "team_id": policy.team_id,
        "helpers": policy.helpers,
        "repository": request.release.repository(),
        "release_version": request.release.release_version(),
        "source_commit": request.release.source_commit(),
        "input": {
            "object": input_object.as_str(),
            "sha256": input_sha256.as_str(),
            "bytes": written.bytes,
        },
        "output_object": output_object.as_str(),
    });

    let op = match record_keyed_operation(
        caller,
        policy.signing_node,
        &request.idempotency_key,
        fingerprint,
        op_input,
    )
    .await
    {
        Ok(op) => op,
        Err(err) => {
            delete_object_bounded(
                state,
                Place::In(policy.signing_node),
                input_object.as_str(),
                timeouts.cleanup,
            )
            .await;
            staging_guard.disarm();
            return Err(err);
        }
    };

    // Ownership of cleanup and both claims transfers atomically to the spawned Operation task.
    // Dropping this caller future (for example on client disconnect) detaches the spawned task
    // without releasing `mini` or the idempotency key until the operation and cleanup settle.
    staging_guard.disarm();
    let (artifact_tx, artifact_rx) = oneshot::channel();
    let job_order = order.clone();
    let job_request = request.clone();
    let claims = (signing_claim, key_claim);

    let settled = operations::run_held_and_wait(state, op, claims, move |s| async move {
        let outcome = match tokio::time::timeout(
            timeouts.operation,
            execute_signing_job(
                &s,
                policy,
                &job_request,
                &job_order,
                timeouts.transfer,
                artifact_tx,
            ),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(JobError::coded(
                "operation.timed_out",
                format!(
                    "macOS release signing exceeded the {}s operation budget",
                    timeouts.operation.as_secs()
                ),
            )),
        };
        // Always clean up both transfer objects on success, failure, timeout, or caller disconnect.
        delete_object_bounded(
            &s,
            Place::In(policy.signing_node),
            job_order.input.object.as_str(),
            timeouts.cleanup,
        )
        .await;
        delete_object_bounded(
            &s,
            Place::Out(policy.signing_node),
            job_order.output_object.as_str(),
            timeouts.cleanup,
        )
        .await;
        outcome
    })
    .await;

    let operation =
        settled.map_err(|err| SignError::Internal(format!("signing task failed: {err}")))?;
    if operation.status != Status::Succeeded {
        return Err(operation_failed(operation));
    }

    let (receipt, archive) = artifact_rx.await.map_err(|_| {
        SignError::Internal("signing operation succeeded without a verified archive".into())
    })?;

    Ok(SignedRelease {
        operation,
        policy,
        receipt,
        archive,
    })
}

/// Convenience entry point for signing an in-memory unsigned `.app` ZIP byte slice.
///
/// # Errors
/// Returns [`SignError`] under the same conditions as [`sign_release`].
pub async fn sign_release_bytes(
    state: &AppState,
    caller: &Caller,
    request: SignReleaseRequest,
    input: &[u8],
) -> Result<SignedRelease, SignError> {
    sign_release(state, caller, request, std::io::Cursor::new(input)).await
}

/// File-based Hub internal release entry point: reads one regular unsigned `.app` ZIP from
/// `unsigned_zip`, signs it on `mini` under Hub control-plane authority, and writes the verified
/// signed ZIP to `signed_zip_out` plus its `.sha256` sidecar.
///
/// Refuses symlinks for `unsigned_zip` and refuses overwriting an existing `signed_zip_out` or
/// sidecar file. Writes nothing on failure or repeated idempotency key.
///
/// # Errors
/// Returns [`SignError`] if input/output paths are unsafe, authorization fails, or signing fails.
pub async fn sign_release_to_path(
    state: &AppState,
    caller: &Caller,
    request: SignReleaseRequest,
    unsigned_zip: &Path,
    signed_zip_out: &Path,
) -> Result<SignedRelease, SignError> {
    let meta = tokio::fs::symlink_metadata(unsigned_zip)
        .await
        .map_err(|err| {
            SignError::ArchiveInvalid(format!("cannot read {}: {err}", unsigned_zip.display()))
        })?;
    if !meta.file_type().is_file() {
        return Err(SignError::ArchiveInvalid(format!(
            "unsigned input {} must be a regular file",
            unsigned_zip.display()
        )));
    }
    if meta.len() == 0 || meta.len() > MAX_ARCHIVE_BYTES {
        return Err(SignError::ArchiveInvalid(format!(
            "unsigned input size {} must be within 1..={MAX_ARCHIVE_BYTES}",
            meta.len()
        )));
    }
    let Some(file_name) = signed_zip_out.file_name().and_then(|n| n.to_str()) else {
        return Err(SignError::ValidationFailed(
            "signed_zip_out must name a valid UTF-8 output file".into(),
        ));
    };
    let sidecar_path = signed_zip_out.with_file_name(format!("{file_name}.sha256"));
    if signed_zip_out.exists() || sidecar_path.exists() {
        return Err(SignError::ValidationFailed(format!(
            "output path {} or its .sha256 sidecar already exists",
            signed_zip_out.display()
        )));
    }

    let file = tokio::fs::File::open(unsigned_zip).await.map_err(|err| {
        SignError::ArchiveInvalid(format!("open {}: {err}", unsigned_zip.display()))
    })?;
    let signed = sign_release(state, caller, request, file).await?;
    write_new_file(signed_zip_out, &signed.archive).await?;
    let sidecar = format!("{}  {file_name}\n", signed.receipt.sha256);
    if let Err(err) = write_new_file(&sidecar_path, sidecar.as_bytes()).await {
        let _ = tokio::fs::remove_file(signed_zip_out).await;
        return Err(err);
    }
    Ok(signed)
}

/// Deletes a staged input object if the request future drops before spawning the Operation task.
struct StagingCleanupGuard {
    state: AppState,
    node: &'static str,
    object: Option<ObjectKey>,
    timeout: Duration,
}

impl StagingCleanupGuard {
    fn disarm(&mut self) {
        self.object = None;
    }
}

impl Drop for StagingCleanupGuard {
    fn drop(&mut self) {
        let Some(object) = self.object.take() else {
            return;
        };
        let state = self.state.clone();
        let node = self.node;
        let timeout = self.timeout;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                delete_object_bounded(&state, Place::In(node), object.as_str(), timeout).await;
            });
        }
    }
}

async fn delete_object_bounded(state: &AppState, place: Place<'_>, name: &str, timeout: Duration) {
    if tokio::time::timeout(timeout, objects::delete(state, place, name))
        .await
        .is_err()
    {
        tracing::warn!(
            object = name,
            timeout_secs = timeout.as_secs(),
            "timed out deleting macOS signing transfer object; it will expire by bucket max_age"
        );
    }
}

async fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), SignError> {
    use tokio::io::AsyncWriteExt as _;

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .map_err(|err| SignError::TransferFailed {
            code: error_code::OUTPUT_FAILED,
            message: format!("create {}: {err}", path.display()),
        })?;
    if let Err(err) = file.write_all(bytes).await {
        let _ = tokio::fs::remove_file(path).await;
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_FAILED,
            message: format!("write {}: {err}", path.display()),
        });
    }
    if let Err(err) = file.sync_all().await {
        let _ = tokio::fs::remove_file(path).await;
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_FAILED,
            message: format!("sync {}: {err}", path.display()),
        });
    }
    Ok(())
}

/// Immediately claims `(caller_scope, key)` without waiting; rejects concurrent same-key requests
/// immediately with `409 operation.in_progress`.
async fn try_acquire_idempotency_key(
    state: &AppState,
    caller_scope: &str,
    key: &str,
) -> Result<Claim, SignError> {
    let lock = Key::new(
        ResourceKind::IdempotencyKey,
        format!("{caller_scope}\0{key}"),
    );
    match state.locks.try_claim([lock]) {
        Ok(claim) => Ok(claim),
        Err(_) => {
            let operation_id = idb::find(caller_scope, action::MACOS_APP_SIGN, key)
                .await
                .ok()
                .flatten()
                .map(|record| record.operation_id);
            Err(SignError::InProgress {
                operation_id,
                message: format!(
                    "a macOS release signing request for Idempotency-Key {key:?} is already in progress"
                ),
            })
        }
    }
}

/// Handles a repeated request whose `(caller, idempotency_key)` is already recorded in SQLite.
///
/// Never returns `Ok`: mismatches fail with `operation.idempotency_conflict`, queued/running
/// operations fail with `operation.in_progress`, failed/cancelled operations return their original
/// failure code, and succeeded operations fail with `macos_signing.artifact_not_retained`.
async fn handle_existing_key<R: AsyncRead + Unpin>(
    request: &SignReleaseRequest,
    policy: &'static ApprovedPolicy,
    existing: idb::Record,
    mut input: R,
    transfer_timeout: Duration,
) -> Result<SignedRelease, SignError> {
    let (bytes, sha256) = match tokio::time::timeout(
        transfer_timeout,
        hash_bounded_zip(&mut input, MAX_ARCHIVE_BYTES),
    )
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            return Err(SignError::TimedOut(format!(
                "timed out reading unsigned archive after {}s",
                transfer_timeout.as_secs()
            )));
        }
    };

    let expected = request.release.expected_input_sha256();
    if !constant_time_eq(sha256.as_str().as_bytes(), expected.as_str().as_bytes()) {
        return Err(SignError::InputDigestMismatch {
            expected: expected.clone(),
            actual: sha256,
        });
    }

    let fingerprint = request_fingerprint(policy, request, sha256.as_str(), bytes);
    if !constant_time_eq(existing.fingerprint.as_bytes(), fingerprint.as_bytes()) {
        return Err(SignError::IdempotencyConflict(
            "this Idempotency-Key already belongs to a different macOS release signing input"
                .into(),
        ));
    }

    let operation = db::get_operation(existing.operation_id)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
        .ok_or_else(|| SignError::Internal("stored idempotency operation is missing".into()))?;

    match operation.status {
        Status::Queued | Status::Running => Err(SignError::InProgress {
            operation_id: Some(operation.id),
            message: format!(
                "macOS release signing operation {} is already in progress",
                operation.id
            ),
        }),
        Status::Failed | Status::Cancelled => Err(operation_failed(operation)),
        Status::Succeeded => {
            let receipt = operation
                .result
                .as_ref()
                .and_then(|res| res.get("receipt"))
                .and_then(|val| serde_json::from_value::<AppSignReceipt>(val.clone()).ok())
                .map(Box::new);
            Err(SignError::ArtifactNotRetained {
                operation: Box::new(operation),
                receipt,
            })
        }
    }
}

fn infer_interrupted_code(message: Option<&str>) -> Option<&'static str> {
    let message = message?;
    [
        operations::interrupt::RESTORE_CODE,
        operations::interrupt::CODE,
    ]
    .into_iter()
    .find(|&code| {
        message == code
            || message
                .strip_prefix(code)
                .is_some_and(|rest| rest.starts_with(':'))
    })
}

fn operation_failed(operation: Operation) -> SignError {
    let code = operation
        .error_code
        .as_deref()
        .filter(|code| !code.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if operation.status == Status::Cancelled {
                orbit_proto::rpc::CANCELLED.to_owned()
            } else if let Some(interrupted) = infer_interrupted_code(operation.error.as_deref()) {
                interrupted.to_owned()
            } else {
                error_code::SIGN_FAILED.to_owned()
            }
        });
    let message = operation.error.clone().unwrap_or_else(|| {
        if operation.status == Status::Cancelled {
            "macOS release signing was cancelled".to_owned()
        } else {
            "macOS release signing failed".to_owned()
        }
    });
    SignError::OperationFailed {
        operation: Box::new(operation),
        code,
        message,
    }
}

async fn ensure_signing_node_ready(
    state: &AppState,
    policy: &ApprovedPolicy,
) -> Result<(), SignError> {
    let node = db::get_node(policy.signing_node)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
        .ok_or_else(|| SignError::NodeUnavailable {
            code: "node.not_found",
            message: format!(
                "approved signing node {} is not registered",
                policy.signing_node
            ),
        })?;
    if node.name != SIGNING_HOST || node.platform != "macos" || !node.agent {
        return Err(SignError::NodeUnavailable {
            code: error_code::HOST_REFUSED,
            message: format!(
                "signing node {} must be a managed macOS agent node (platform={}, agent={})",
                node.name, node.platform, node.agent
            ),
        });
    }
    if node.seal_key.is_none() {
        return Err(SignError::NodeUnavailable {
            code: "node.offline",
            message: format!("signing node {} has no seal key yet", policy.signing_node),
        });
    }
    if !state.presence.is_online(&node.name) {
        return Err(SignError::NodeUnavailable {
            code: "node.offline",
            message: format!("signing node {} is offline", policy.signing_node),
        });
    }
    Ok(())
}

async fn record_keyed_operation(
    caller: &Caller,
    node: &str,
    key: &str,
    fingerprint: String,
    input: Value,
) -> Result<Operation, SignError> {
    let pending = idb::Pending {
        caller: caller.idempotency_scope.clone(),
        scope: action::MACOS_APP_SIGN,
        key: key.to_owned(),
        fingerprint: Box::new(move |_| Some(fingerprint.clone())),
        secret_verifier: None,
    };
    let (result, admitted) = idb::admitting(pending, async {
        db::transaction(async |_| operations::record(node, action::MACOS_APP_SIGN, input).await)
            .await
    })
    .await;
    let op = result.map_err(|err| SignError::Internal(err.to_string()))?;
    if admitted != Some(op.id) {
        return Err(SignError::Internal(format!(
            "operation {} was recorded without storing its idempotency key",
            op.id
        )));
    }
    Ok(op)
}

async fn execute_signing_job(
    state: &AppState,
    policy: &ApprovedPolicy,
    request: &SignReleaseRequest,
    order: &AppSignOrder,
    transfer_timeout: Duration,
    artifact_tx: oneshot::Sender<(AppSignReceipt, Vec<u8>)>,
) -> JobResult {
    let order_json = serde_json::to_value(order)
        .map_err(|err| JobError::coded(error_code::VALIDATION_FAILED, err))?;
    let raw_receipt = operations::send_action(
        state,
        policy.signing_node,
        action::MACOS_APP_SIGN,
        order_json,
    )
    .await?;

    let expected_bucket = object::out_bucket(&state.subject_prefix, policy.signing_node);
    let receipt = validate_receipt(policy, order, &expected_bucket, &raw_receipt)?;

    let archive = tokio::time::timeout(
        transfer_timeout,
        objects::take_verified_node_object(
            state,
            policy.signing_node,
            receipt.output.object.as_str(),
            Expected {
                bytes: receipt.bytes,
                sha256: receipt.sha256.as_str(),
            },
            MAX_ARCHIVE_BYTES,
        ),
    )
    .await
    .map_err(|_| {
        JobError::coded(
            "operation.timed_out",
            format!(
                "timed out reading signed archive {} after {}s",
                receipt.output.object.as_str(),
                transfer_timeout.as_secs()
            ),
        )
    })?
    .map_err(|err| match err {
        TakeVerifiedError::Unavailable(msg) => JobError::coded(error_code::OUTPUT_UNAVAILABLE, msg),
        TakeVerifiedError::Refused(msg) | TakeVerifiedError::Mismatch(msg) => {
            JobError::coded(error_code::OUTPUT_MISMATCH, msg)
        }
    })?;

    if !archive.starts_with(&ZIP_LOCAL_HEADER_MAGIC) {
        return Err(JobError::coded(
            error_code::OUTPUT_MISMATCH,
            "signed output object is not a valid ZIP archive",
        ));
    }

    let summary = json!({
        "policy": policy.id,
        "repository": request.release.repository(),
        "release_version": request.release.release_version(),
        "source_commit": request.release.source_commit(),
        "input_sha256": order.input.sha256.as_str(),
        "input_bytes": order.input.bytes,
        "receipt": receipt,
    });

    // If the caller disconnected before completion, dropping `archive` here releases the buffer
    // immediately while the settled Operation record stays truthful in SQLite.
    let _ = artifact_tx.send((receipt, archive));

    Ok(summary)
}

/// Strictly validates the raw agent receipt against the static Hub policy and sent order.
fn validate_receipt(
    policy: &ApprovedPolicy,
    order: &AppSignOrder,
    expected_out_bucket: &str,
    raw: &Value,
) -> Result<AppSignReceipt, JobError> {
    let bad = |msg: String| JobError::coded(error_code::BAD_RECEIPT, msg);

    let Some(map) = raw.as_object() else {
        return Err(bad("signing receipt must be a JSON object".into()));
    };
    const ALLOWED_RECEIPT_KEYS: &[&str] = &[
        "bundle",
        "bundle_id",
        "team_id",
        "signed_helpers",
        "sha256",
        "bytes",
        "output",
    ];
    for key in map.keys() {
        if !ALLOWED_RECEIPT_KEYS.contains(&key.as_str()) {
            return Err(bad(format!(
                "signing receipt contains unexpected field {key:?}"
            )));
        }
    }
    let Some(output_map) = map.get("output").and_then(Value::as_object) else {
        return Err(bad("signing receipt output must be a JSON object".into()));
    };
    for key in output_map.keys() {
        if !matches!(key.as_str(), "bucket" | "object") {
            return Err(bad(format!(
                "signing receipt output contains unexpected field {key:?}"
            )));
        }
    }

    let receipt: AppSignReceipt = serde_json::from_value(raw.clone())
        .map_err(|err| bad(format!("invalid signing receipt: {err}")))?;

    if receipt.bundle != policy.bundle {
        return Err(bad(format!(
            "receipt bundle {:?} does not match approved bundle {:?}",
            receipt.bundle, policy.bundle
        )));
    }
    if receipt.bundle_id != policy.bundle_id() {
        return Err(bad(format!(
            "receipt bundle_id {:?} does not match expected {:?}",
            receipt.bundle_id,
            policy.bundle_id()
        )));
    }
    if receipt.team_id != policy.team_id {
        return Err(bad(format!(
            "receipt team_id {:?} does not match approved team {:?}",
            receipt.team_id, policy.team_id
        )));
    }
    let mut got_helpers = BTreeSet::new();
    for &helper in &receipt.signed_helpers {
        if !got_helpers.insert(helper) {
            return Err(bad(format!(
                "receipt lists duplicate signed helper {helper:?}"
            )));
        }
    }
    let want_helpers: BTreeSet<ApprovedHelper> = policy.helpers.iter().copied().collect();
    if got_helpers != want_helpers {
        return Err(bad(format!(
            "receipt signed_helpers {got_helpers:?} do not match approved helpers {want_helpers:?}"
        )));
    }
    if receipt.bytes == 0 || receipt.bytes > MAX_ARCHIVE_BYTES {
        return Err(bad(format!(
            "receipt bytes {} must be within 1..={MAX_ARCHIVE_BYTES}",
            receipt.bytes
        )));
    }
    if receipt.output.bucket != expected_out_bucket {
        return Err(bad(format!(
            "receipt output bucket {:?} does not match expected {:?}",
            receipt.output.bucket, expected_out_bucket
        )));
    }
    if receipt.output.object != order.output_object {
        return Err(bad(format!(
            "receipt output object {:?} does not match Hub-assigned {:?}",
            receipt.output.object.as_str(),
            order.output_object.as_str()
        )));
    }
    Ok(receipt)
}

#[derive(Serialize)]
struct RequestFingerprint<'a> {
    scope: &'a str,
    policy: &'a str,
    bundle: ApprovedBundle,
    repository: &'a str,
    release_version: &'a str,
    source_commit: &'a str,
    input_sha256: &'a str,
    input_bytes: u64,
}

fn request_fingerprint(
    policy: &ApprovedPolicy,
    request: &SignReleaseRequest,
    input_sha256: &str,
    input_bytes: u64,
) -> String {
    let payload = RequestFingerprint {
        scope: action::MACOS_APP_SIGN,
        policy: policy.id,
        bundle: policy.bundle,
        repository: request.release.repository(),
        release_version: request.release.release_version(),
        source_commit: request.release.source_commit(),
        input_sha256,
        input_bytes,
    };
    let encoded = serde_json::to_vec(&payload).expect("signing fingerprint payload serializes");
    HEXLOWER.encode(&Sha256::digest(&encoded))
}

fn fresh_object_key(prefix: &str) -> Result<ObjectKey, SignError> {
    let raw = format!("{prefix}-{}", Uuid::new_v4().simple());
    ObjectKey::parse(&raw)
        .ok_or_else(|| SignError::Internal(format!("generated invalid object key {raw:?}")))
}

/// Reader that replays already-sniffed header bytes before streaming the remaining input.
struct PrefixReader<R> {
    prefix: std::io::Cursor<Vec<u8>>,
    rest: R,
}

impl<R: AsyncRead + Unpin> AsyncRead for PrefixReader<R> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if (this.prefix.position() as usize) < this.prefix.get_ref().len() {
            let before = buf.filled().len();
            let result = std::pin::Pin::new(&mut this.prefix).poll_read(cx, buf);
            if matches!(result, std::task::Poll::Ready(Ok(()))) && buf.filled().len() > before {
                return result;
            }
        }
        std::pin::Pin::new(&mut this.rest).poll_read(cx, buf)
    }
}

async fn sniff_zip_reader<R: AsyncRead + Unpin>(
    mut reader: R,
) -> Result<PrefixReader<R>, SignError> {
    let mut head = Vec::with_capacity(4);
    let mut chunk = [0u8; 4];
    while head.len() < 4 {
        let need = 4 - head.len();
        let n = reader
            .read(&mut chunk[..need])
            .await
            .map_err(|err| SignError::ArchiveInvalid(format!("read unsigned archive: {err}")))?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&chunk[..n]);
    }
    if head.is_empty() {
        return Err(SignError::ArchiveInvalid(
            "unsigned archive is empty".into(),
        ));
    }
    if head.as_slice() != ZIP_LOCAL_HEADER_MAGIC {
        return Err(SignError::ArchiveInvalid(
            "unsigned archive must be a ZIP file (missing PK local file header)".into(),
        ));
    }
    Ok(PrefixReader {
        prefix: std::io::Cursor::new(head),
        rest: reader,
    })
}

async fn hash_bounded_zip<R: AsyncRead + Unpin>(
    reader: &mut R,
    limit: u64,
) -> Result<(u64, Sha256Hex), SignError> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut head = Vec::with_capacity(4);
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|err| SignError::ArchiveInvalid(format!("read unsigned archive: {err}")))?;
        if n == 0 {
            break;
        }
        if head.len() < 4 {
            let take = (4 - head.len()).min(n);
            head.extend_from_slice(&buf[..take]);
        }
        total = total.saturating_add(n as u64);
        if total > limit {
            return Err(SignError::ArchiveInvalid(format!(
                "unsigned archive exceeds {limit} bytes"
            )));
        }
        hasher.update(&buf[..n]);
    }
    if total == 0 {
        return Err(SignError::ArchiveInvalid(
            "unsigned archive is empty".into(),
        ));
    }
    if head.as_slice() != ZIP_LOCAL_HEADER_MAGIC {
        return Err(SignError::ArchiveInvalid(
            "unsigned archive must be a ZIP file (missing PK local file header)".into(),
        ));
    }
    let hex = HEXLOWER.encode(&hasher.finalize());
    let sha = Sha256Hex::parse(&hex)
        .ok_or_else(|| SignError::Internal("computed SHA-256 was not valid hex".into()))?;
    Ok((total, sha))
}

#[cfg(test)]
mod tests;

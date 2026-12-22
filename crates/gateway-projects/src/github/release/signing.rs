//! Fail-closed GitHub CI provenance verification and bounded artifact download for automated
//! Hub macOS release signing and Polar delivery.
//!
//! Aligns strictly with `.github/workflows/ci.yml`, `.github/workflows/apple-signing-inputs.yml`,
//! and `tools/ci-plan/apple_signing_plan.py`:
//! - Only a completed, successful latest run and latest attempt of `.github/workflows/ci.yml`
//!   triggered by a `push` to protected `refs/heads/main` on `hardimpactdev/orbit`.
//! - Only commits on the current first-parent `refs/heads/main` ancestry.
//! - Independent positive verification of `Checks verdict`, `Required checks`, the macOS build
//!   producer job (GitHub-hosted `xcode-27` or repo-level `orbit-nick` / `orbit-studio` in the
//!   `Default` runner group), the isolated no-checkout attestation job, and the isolated
//!   no-checkout verification job (including its exact required `verify_steps`) in the SAME
//!   `(run_id, run_attempt)`, with `Checks verdict`, `Required checks`, attestation, and
//!   verification strictly on GitHub-hosted runners.
//! - Consumes ONLY the final verified artifact `apple-signing-verified-<target>-<run_id>-<run_attempt>`
//!   uploaded by the isolated verification job (never `apple-signing-stage-*` or `release-*`),
//!   with non-expired status, immutable `sha256:` digest, exact `workflow_run` binding, and
//!   timestamps bounded within `verify_job.started_at..=verify_job.completed_at`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use data_encoding::HEXLOWER;
use laravel::http::client::reqwest::Method;
use orbit_gateway_core::api::constant_time_eq;
use orbit_gateway_core::macos_signing::{
    ANNOTATOR_REPOSITORY, APPROVED_REPOSITORY, OPERATOR_REPOSITORY, VAULT_REPOSITORY,
};
use orbit_proto::macos_signing::{MAX_ARCHIVE_BYTES, Sha256Hex};
use reqwest::{Client, Response, StatusCode, Url, header};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use zeroize::Zeroizing;

use super::super::checks::{RequiredCheckState, check_runs, valid_sha};
use super::super::repository::{CANDIDATES, Commit, Repository};
use super::super::{GitHubError, PAGE_SIZE, PAGES, Result, ok_json, request, send};
use super::{BRANCH, Settings, token, token_for_repository};

/// Canonical workflow path permitted to produce automated Apple signing inputs.
pub const SIGNING_WORKFLOW_PATH: &str = ".github/workflows/ci.yml";

/// Approved GitHub repository producing Operator macOS and iOS Apple signing inputs.
pub const OPERATOR_SIGNING_REPOSITORY: &str = OPERATOR_REPOSITORY;

/// Approved GitHub repository producing Vault macOS and iOS Apple signing inputs.
pub const VAULT_SIGNING_REPOSITORY: &str = VAULT_REPOSITORY;

/// Workflow filename segment used for GitHub's `/actions/workflows/{id}/runs` API.
const SIGNING_WORKFLOW_FILE: &str = "ci.yml";

/// Job name for the complete check verdict gate in `.github/workflows/ci.yml`.
pub const CHECKS_VERDICT_JOB_NAME: &str = "Checks verdict";

/// Job name for the required checks gate in `.github/workflows/ci.yml`.
pub const REQUIRED_CHECKS_JOB_NAME: &str = "Required checks";

/// Overhead allowance above the inner payload cap for outer GitHub Actions ZIP framing and
/// metadata files (1 MiB).
const OUTER_ZIP_OVERHEAD_BYTES: u64 = 1024 * 1024;

/// Allowed GitHub-hosted runner labels for macOS unsigned build jobs.
const HOSTED_MACOS_LABELS: &[&str] = &["xcode-27"];

/// Allowed dedicated repo-level self-hosted runner labels for macOS unsigned build jobs
/// (`orbit-nick` and `orbit-studio`, gated by `ORBIT_NICK_CI_ENABLED == 'true'` on canonical
/// `main` pushes).
const SELF_HOSTED_MACOS_BUILD_LABELS: &[&str] = &["orbit-nick", "orbit-studio"];

/// Allowed GitHub-hosted runner labels for isolated Linux gate/attest/verify jobs.
const HOSTED_LINUX_LABELS: &[&str] = &["ubuntu-24.04"];

#[derive(Clone, Copy)]
enum RunnerPolicy {
    /// Strictly GitHub-hosted runner in the `GitHub Actions` runner group.
    Hosted(&'static [&'static str]),
    /// Either GitHub-hosted `xcode-27` (`GitHub Actions` group) or an approved repo-level
    /// self-hosted Mac runner (`orbit-nick` or `orbit-studio` in the `Default` runner group).
    MacOsBuild,
}

/// Closed set of Orbit products enabled for production automatic Hub signing / Polar delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SigningProduct {
    /// Agent Station (`Conn Server.app`, `.zip`).
    AgentStation,
    /// Darwin Technician standalone arm64 `orbit-agent` (`.tar.gz`).
    DarwinTechnician,
    /// Commander Desktop (`Commander.app`, `.zip`).
    Commander,
    /// Orbit macOS menu-bar app (`Orbit.app`, `.zip`).
    OrbitApp,
    /// Orbit Remote Control.app with its sealed helper.
    RemoteControl,
    /// Conn iOS (`Conn.app`, `.zip`) for automated Polar delivery on `nick`.
    CommanderIos,
    /// Annotator macOS app (`Annotator.app`, `.zip`) from `hardimpactdev/annotator`.
    Annotator,
    /// Operator macOS app (`Operator.app`, `.zip`) from `hardimpactdev/operator`.
    Operator,
    /// Operator iOS app (`Operator.app` + `.appex`, `.zip`) from `hardimpactdev/operator` for
    /// automated Polar delivery on `nick`.
    OperatorIos,
    /// Vault macOS app (`Vault.app`, `.zip`) from `hardimpactdev/vault`.
    Vault,
    /// Vault iOS app (`Vault.app` + `VaultAutoFill.appex` + `VaultSafari.appex`, `.zip`) from
    /// `hardimpactdev/vault` for automated Polar delivery on `nick`.
    VaultIos,
}

/// Static CI workflow correlation contract for one [`SigningProduct`], matching
/// `tools/ci-plan/apple_signing_plan.py` and `.github/workflows/apple-signing-inputs.yml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProductContract {
    /// Stable product identifier used in keys, audit logs, and diagnostics.
    pub id: &'static str,
    /// Approved GitHub `owner/name` repository producing this signing input.
    pub repository: &'static str,
    /// Prefix of the final verified artifact (`<prefix>-<run_id>-<run_attempt>`), uploaded ONLY
    /// by `verify_job`.
    pub verified_artifact_prefix: &'static str,
    /// Prefix of any internal staging artifact (never consumed by Hub; used only to detect
    /// incomplete signing intent for Station).
    pub stage_artifact_prefix: Option<&'static str>,
    /// Exact job name in `.github/workflows/ci.yml` that builds the unsigned payload on a hosted Mac.
    pub build_job: &'static str,
    /// Exact job name in `.github/workflows/ci.yml` that attests provenance for the unsigned input.
    pub attest_job: &'static str,
    /// Exact isolated no-checkout hosted job name that cryptographically verifies the attestation
    /// and uploads the final verified artifact.
    pub verify_job: &'static str,
    /// Exact step names that must all succeed inside `verify_job`.
    pub verify_steps: &'static [&'static str],
    /// Whether `build_job` itself is unique to the new signing workflow (true for Station; false
    /// for Darwin Technician because `Build orbit-agent for macOS` also ran historically).
    pub build_job_implies_signing_intent: bool,
    /// Whether `build_job` runs strictly after `Checks verdict` (true for Station and Commander,
    /// which build inside `apple-signing-inputs.yml`; false for Darwin Technician, whose
    /// `Build orbit-agent for macOS` runs in parallel with `Checks verdict` via `needs: [plan]`,
    /// while `attest_job` runs inside `apple-signing-inputs` only after BOTH `Checks verdict` and
    /// `build_job` succeed).
    pub build_after_checks_verdict: bool,
    /// Maximum outer GitHub Actions artifact ZIP size in bytes.
    pub max_outer_zip_bytes: u64,
    /// Maximum inner unsigned archive size in bytes enforced by `orbit_proto::macos_signing`.
    pub max_inner_payload_bytes: u64,
}

impl ProductContract {
    /// Exact GitHub Actions verified artifact name bound to `(run_id, run_attempt)`.
    #[must_use]
    pub fn verified_artifact_name(&self, run_id: i64, run_attempt: u32) -> String {
        format!("{}-{run_id}-{run_attempt}", self.verified_artifact_prefix)
    }
}

const AGENT_STATION_CONTRACT: ProductContract = ProductContract {
    id: "agent-station",
    repository: APPROVED_REPOSITORY,
    verified_artifact_prefix: "apple-signing-verified-station-darwin-arm64",
    stage_artifact_prefix: Some("apple-signing-stage-station-darwin-arm64"),
    build_job: "Apple signing inputs / Build Station unsigned (macos-arm64)",
    attest_job: "Apple signing inputs / Attest Station unsigned provenance",
    verify_job: "Apple signing inputs / Verify Station unsigned provenance",
    verify_steps: &[
        "Verify Station provenance and manifest",
        "Upload verified Station signing input",
        "Confirm verified Station artifact record",
    ],
    build_job_implies_signing_intent: true,
    build_after_checks_verdict: true,
    max_outer_zip_bytes: MAX_ARCHIVE_BYTES + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: MAX_ARCHIVE_BYTES,
};

const DARWIN_TECHNICIAN_CONTRACT: ProductContract = ProductContract {
    id: "darwin-technician",
    repository: APPROVED_REPOSITORY,
    verified_artifact_prefix: "apple-signing-verified-technician-darwin-arm64",
    // `release-orbit-agent-darwin-arm64` also exists on historical commits predating
    // `apple-signing-inputs.yml`, so only signing-specific jobs/artifacts imply signing intent.
    stage_artifact_prefix: None,
    build_job: "Build orbit-agent for macOS",
    attest_job: "Apple signing inputs / Attest Darwin Technician provenance",
    verify_job: "Apple signing inputs / Verify Darwin Technician provenance",
    verify_steps: &[
        "Verify Darwin Technician provenance and archive",
        "Upload verified Darwin Technician signing input",
        "Confirm verified Darwin Technician artifact record",
    ],
    build_job_implies_signing_intent: false,
    build_after_checks_verdict: false,
    max_outer_zip_bytes: MAX_ARCHIVE_BYTES + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: MAX_ARCHIVE_BYTES,
};

/// Step inside `Verify Commander unsigned provenance` that positively authorizes signing ONLY for
/// verified builds carrying the approved matching signed CEF release tuple (`cef_pin_status == "pinned"`).
pub const COMMANDER_AUTHORIZE_STEP_NAME: &str = "Authorize pinned Commander signing input";

/// Step inside `Verify Commander unsigned provenance` recorded ONLY for non-eligible
/// `unpinned-bootstrap` builds (before a fixed CEF prerelease exists), with Authorize/Upload/Confirm
/// skipped and zero verified Commander artifacts uploaded.
pub const COMMANDER_UNPINNED_BOOTSTRAP_STEP_NAME: &str =
    "Record unpinned Commander bootstrap readiness";

const COMMANDER_CONTRACT: ProductContract = ProductContract {
    id: "commander",
    repository: APPROVED_REPOSITORY,
    verified_artifact_prefix: "apple-signing-verified-commander-darwin-arm64",
    stage_artifact_prefix: Some("apple-signing-stage-commander-darwin-arm64"),
    build_job: "Apple signing inputs / Build Commander unsigned (macos-arm64)",
    attest_job: "Apple signing inputs / Attest Commander unsigned provenance",
    verify_job: "Apple signing inputs / Verify Commander unsigned provenance",
    verify_steps: &[
        "Verify Commander provenance and bundle",
        COMMANDER_AUTHORIZE_STEP_NAME,
        "Upload verified Commander signing input",
        "Confirm verified Commander artifact record",
    ],
    build_job_implies_signing_intent: true,
    build_after_checks_verdict: true,
    max_outer_zip_bytes: MAX_ARCHIVE_BYTES + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: MAX_ARCHIVE_BYTES,
};

const ORBIT_APP_CONTRACT: ProductContract = ProductContract {
    id: "orbit-app",
    repository: APPROVED_REPOSITORY,
    verified_artifact_prefix: "apple-signing-verified-orbit-darwin-arm64",
    stage_artifact_prefix: Some("apple-signing-stage-orbit-darwin-arm64"),
    build_job: "Apple signing inputs / Build Orbit unsigned (macos-arm64)",
    attest_job: "Apple signing inputs / Attest Orbit unsigned provenance",
    verify_job: "Apple signing inputs / Verify Orbit unsigned provenance",
    verify_steps: &[
        "Verify Orbit provenance and bundle",
        "Upload verified Orbit signing input",
        "Confirm verified Orbit artifact record",
    ],
    build_job_implies_signing_intent: true,
    build_after_checks_verdict: true,
    max_outer_zip_bytes: MAX_ARCHIVE_BYTES + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: MAX_ARCHIVE_BYTES,
};

const REMOTE_CONTROL_CONTRACT: ProductContract = ProductContract {
    id: "remote-control",
    repository: APPROVED_REPOSITORY,
    verified_artifact_prefix: "apple-signing-verified-remote-control-darwin-arm64",
    stage_artifact_prefix: Some("apple-signing-stage-remote-control-darwin-arm64"),
    build_job: "Apple signing inputs / Build Remote Control unsigned (macos-arm64)",
    attest_job: "Apple signing inputs / Attest Remote Control unsigned provenance",
    verify_job: "Apple signing inputs / Verify Remote Control unsigned provenance",
    verify_steps: &[
        "Verify Remote Control provenance and bundle",
        "Upload verified Remote Control signing input",
        "Confirm verified Remote Control artifact record",
    ],
    build_job_implies_signing_intent: true,
    build_after_checks_verdict: true,
    max_outer_zip_bytes: MAX_ARCHIVE_BYTES + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: MAX_ARCHIVE_BYTES,
};

const COMMANDER_IOS_CONTRACT: ProductContract = ProductContract {
    id: "commander-ios-arm64",
    repository: APPROVED_REPOSITORY,
    verified_artifact_prefix: "apple-signing-verified-commander-ios-arm64",
    stage_artifact_prefix: Some("apple-signing-stage-commander-ios-arm64"),
    build_job: "Apple signing inputs / Build iOS unsigned (ios-arm64)",
    attest_job: "Apple signing inputs / Attest iOS unsigned provenance",
    verify_job: "Apple signing inputs / Verify iOS unsigned provenance",
    verify_steps: &[
        "Verify iOS provenance and bundle",
        "Upload verified iOS signing input",
        "Confirm verified iOS artifact record",
    ],
    build_job_implies_signing_intent: true,
    build_after_checks_verdict: true,
    max_outer_zip_bytes: orbit_proto::polar_release::MAX_UNSIGNED_ARCHIVE_BYTES
        + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: orbit_proto::polar_release::MAX_UNSIGNED_ARCHIVE_BYTES,
};

const ANNOTATOR_CONTRACT: ProductContract = ProductContract {
    id: "annotator",
    repository: ANNOTATOR_REPOSITORY,
    verified_artifact_prefix: "apple-signing-verified-annotator-darwin-arm64",
    stage_artifact_prefix: Some("apple-signing-stage-annotator-darwin-arm64"),
    build_job: "Apple signing inputs / Build Annotator unsigned (macos-arm64)",
    attest_job: "Apple signing inputs / Attest Annotator unsigned provenance",
    verify_job: "Apple signing inputs / Verify Annotator unsigned provenance",
    verify_steps: &[
        "Verify Annotator provenance and bundle",
        "Upload verified Annotator signing input",
        "Confirm verified Annotator artifact record",
    ],
    build_job_implies_signing_intent: true,
    build_after_checks_verdict: true,
    max_outer_zip_bytes: MAX_ARCHIVE_BYTES + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: MAX_ARCHIVE_BYTES,
};

const OPERATOR_CONTRACT: ProductContract = ProductContract {
    id: "operator",
    repository: OPERATOR_SIGNING_REPOSITORY,
    verified_artifact_prefix: "apple-signing-verified-operator-darwin-arm64",
    stage_artifact_prefix: Some("apple-signing-stage-operator-darwin-arm64"),
    build_job: "Apple signing inputs / Build Operator unsigned (macos-arm64)",
    attest_job: "Apple signing inputs / Attest Operator unsigned provenance",
    verify_job: "Apple signing inputs / Verify Operator unsigned provenance",
    verify_steps: &[
        "Verify Operator provenance and bundle",
        "Upload verified Operator signing input",
        "Confirm verified Operator artifact record",
    ],
    build_job_implies_signing_intent: true,
    build_after_checks_verdict: true,
    max_outer_zip_bytes: MAX_ARCHIVE_BYTES + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: MAX_ARCHIVE_BYTES,
};

const OPERATOR_IOS_CONTRACT: ProductContract = ProductContract {
    id: "operator-ios-arm64",
    repository: OPERATOR_SIGNING_REPOSITORY,
    verified_artifact_prefix: "apple-signing-verified-operator-ios-arm64",
    stage_artifact_prefix: Some("apple-signing-stage-operator-ios-arm64"),
    build_job: "Apple signing inputs / Build Operator iOS unsigned (ios-arm64)",
    attest_job: "Apple signing inputs / Attest Operator iOS unsigned provenance",
    verify_job: "Apple signing inputs / Verify Operator iOS unsigned provenance",
    verify_steps: &[
        "Verify Operator iOS provenance and bundle",
        "Upload verified Operator iOS signing input",
        "Confirm verified Operator iOS artifact record",
    ],
    build_job_implies_signing_intent: true,
    build_after_checks_verdict: true,
    max_outer_zip_bytes: orbit_proto::polar_release::MAX_UNSIGNED_ARCHIVE_BYTES
        + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: orbit_proto::polar_release::MAX_UNSIGNED_ARCHIVE_BYTES,
};

const VAULT_CONTRACT: ProductContract = ProductContract {
    id: "vault",
    repository: VAULT_SIGNING_REPOSITORY,
    verified_artifact_prefix: "apple-signing-verified-vault-darwin-arm64",
    stage_artifact_prefix: Some("apple-signing-stage-vault-darwin-arm64"),
    build_job: "Apple signing inputs / Build Vault unsigned (macos-arm64)",
    attest_job: "Apple signing inputs / Attest Vault unsigned provenance",
    verify_job: "Apple signing inputs / Verify Vault unsigned provenance",
    verify_steps: &[
        "Verify Vault provenance and bundle",
        "Upload verified Vault signing input",
        "Confirm verified Vault artifact record",
    ],
    build_job_implies_signing_intent: true,
    build_after_checks_verdict: true,
    max_outer_zip_bytes: MAX_ARCHIVE_BYTES + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: MAX_ARCHIVE_BYTES,
};

const VAULT_IOS_CONTRACT: ProductContract = ProductContract {
    id: "vault-ios-arm64",
    repository: VAULT_SIGNING_REPOSITORY,
    verified_artifact_prefix: "apple-signing-verified-vault-ios-arm64",
    stage_artifact_prefix: Some("apple-signing-stage-vault-ios-arm64"),
    build_job: "Apple signing inputs / Build Vault iOS unsigned (ios-arm64)",
    attest_job: "Apple signing inputs / Attest Vault iOS unsigned provenance",
    verify_job: "Apple signing inputs / Verify Vault iOS unsigned provenance",
    verify_steps: &[
        "Verify Vault iOS provenance and bundle",
        "Upload verified Vault iOS signing input",
        "Confirm verified Vault iOS artifact record",
    ],
    build_job_implies_signing_intent: true,
    build_after_checks_verdict: true,
    max_outer_zip_bytes: orbit_proto::polar_release::MAX_UNSIGNED_ARCHIVE_BYTES
        + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: orbit_proto::polar_release::MAX_UNSIGNED_ARCHIVE_BYTES,
};

impl SigningProduct {
    /// All closed products eligible for production automatic Hub signing / Polar delivery, in
    /// deterministic order.
    pub const ALL: [Self; 11] = [
        Self::AgentStation,
        Self::DarwinTechnician,
        Self::Commander,
        Self::OrbitApp,
        Self::RemoteControl,
        Self::CommanderIos,
        Self::Annotator,
        Self::Operator,
        Self::OperatorIos,
        Self::Vault,
        Self::VaultIos,
    ];

    /// Static CI correlation contract for this product.
    #[must_use]
    pub const fn contract(self) -> &'static ProductContract {
        match self {
            Self::AgentStation => &AGENT_STATION_CONTRACT,
            Self::DarwinTechnician => &DARWIN_TECHNICIAN_CONTRACT,
            Self::Commander => &COMMANDER_CONTRACT,
            Self::OrbitApp => &ORBIT_APP_CONTRACT,
            Self::RemoteControl => &REMOTE_CONTROL_CONTRACT,
            Self::CommanderIos => &COMMANDER_IOS_CONTRACT,
            Self::Annotator => &ANNOTATOR_CONTRACT,
            Self::Operator => &OPERATOR_CONTRACT,
            Self::OperatorIos => &OPERATOR_IOS_CONTRACT,
            Self::Vault => &VAULT_CONTRACT,
            Self::VaultIos => &VAULT_IOS_CONTRACT,
        }
    }

    /// Stable machine-readable product identifier.
    #[must_use]
    pub const fn id(self) -> &'static str {
        self.contract().id
    }

    /// Approved GitHub `owner/name` repository producing this product's signing inputs.
    #[must_use]
    pub const fn repository(self) -> &'static str {
        self.contract().repository
    }

    /// Returns the canonical allowlisted signing repository name if `repository` matches any
    /// product in [`Self::ALL`] (case-insensitive).
    #[must_use]
    pub fn approved_repository(repository: &str) -> Option<&'static str> {
        Self::ALL.iter().find_map(|product| {
            product
                .repository()
                .eq_ignore_ascii_case(repository)
                .then_some(product.repository())
        })
    }

    /// Returns `true` when `repository` is an allowlisted external Apple signing repository
    /// (approved in [`Self::ALL`] and distinct from [`APPROVED_REPOSITORY`]).
    #[must_use]
    pub fn is_external_signing_repository(repository: &str) -> bool {
        Self::approved_repository(repository)
            .is_some_and(|canonical| !canonical.eq_ignore_ascii_case(APPROVED_REPOSITORY))
    }
}

/// Verified immutable GitHub Actions signing-input candidate with full CI provenance evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCiSigningInput {
    pub product: SigningProduct,
    pub repository: String,
    pub repository_id: i64,
    pub source_commit: String,
    pub workflow_path: String,
    pub run_id: i64,
    pub run_number: i64,
    pub run_attempt: u32,
    pub producer_job_id: i64,
    pub producer_job_name: String,
    pub attest_job_id: i64,
    pub attest_job_name: String,
    pub verify_job_id: i64,
    pub verify_job_name: String,
    pub checks_verdict_job_id: i64,
    pub required_checks_job_id: i64,
    pub artifact_id: i64,
    pub artifact_name: String,
    pub artifact_size_bytes: u64,
    pub artifact_digest_sha256: Sha256Hex,
    pub artifact_created_at: DateTime<Utc>,
    pub artifact_updated_at: DateTime<Utc>,
}

/// Truthful verification refusal for a detected signing-input candidate or repository boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigningVerificationError {
    pub code: &'static str,
    pub source_commit: Option<String>,
    pub run_id: Option<i64>,
    pub run_attempt: Option<u32>,
    pub artifact_id: Option<i64>,
    pub message: String,
}

impl std::fmt::Display for SigningVerificationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for SigningVerificationError {}

/// Outcome of inspecting current `refs/heads/main` history for one [`SigningProduct`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProductDiscovery {
    /// No commit in the bounded `main` history window produced signing inputs for this product.
    None,
    /// Latest verified immutable CI signing input ready for bounded download and Hub signing.
    Candidate(VerifiedCiSigningInput),
    /// A signing candidate failed provenance, job, run/attempt, or artifact verification.
    Rejected(SigningVerificationError),
}

/// Combined per-product signing discovery snapshot from one `refs/heads/main` inspection pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigningInspection {
    pub branch_head: String,
    /// Ordered first-parent commits on `refs/heads/main`, newest first (`[0] == branch_head`).
    /// Used to prove whether `mini`'s running Technician revision equals or descends from a
    /// verified commit on protected `main`.
    pub main_commits: Vec<String>,
    pub agent_station: ProductDiscovery,
    pub darwin_technician: ProductDiscovery,
    pub commander: ProductDiscovery,
    pub orbit_app: ProductDiscovery,
    pub remote_control: ProductDiscovery,
    pub commander_ios: ProductDiscovery,
    pub annotator: ProductDiscovery,
    pub operator: ProductDiscovery,
    pub operator_ios: ProductDiscovery,
    pub vault: ProductDiscovery,
    pub vault_ios: ProductDiscovery,
}

impl SigningInspection {
    /// Returns the discovery result for `product`.
    #[must_use]
    pub const fn get(&self, product: SigningProduct) -> &ProductDiscovery {
        match product {
            SigningProduct::AgentStation => &self.agent_station,
            SigningProduct::DarwinTechnician => &self.darwin_technician,
            SigningProduct::Commander => &self.commander,
            SigningProduct::OrbitApp => &self.orbit_app,
            SigningProduct::RemoteControl => &self.remote_control,
            SigningProduct::CommanderIos => &self.commander_ios,
            SigningProduct::Annotator => &self.annotator,
            SigningProduct::Operator => &self.operator,
            SigningProduct::OperatorIos => &self.operator_ios,
            SigningProduct::Vault => &self.vault,
            SigningProduct::VaultIos => &self.vault_ios,
        }
    }

    /// Returns `true` when `commit` appears on the inspected first-parent `refs/heads/main`.
    #[must_use]
    pub fn contains_on_main(&self, commit: &str) -> bool {
        self.main_commits.iter().any(|sha| sha == commit)
    }

    /// Returns `true` when `running_sha` is proven on `self.main_commits` to equal or descend from
    /// `required_sha` (i.e. appears at an equal or newer first-parent index on protected `main`).
    #[must_use]
    pub fn is_same_or_descendant_on_main(&self, running_sha: &str, required_sha: &str) -> bool {
        let running_pos = self.main_commits.iter().position(|sha| sha == running_sha);
        let required_pos = self.main_commits.iter().position(|sha| sha == required_sha);
        matches!((running_pos, required_pos), (Some(run_idx), Some(req_idx)) if run_idx <= req_idx)
    }

    /// Returns `true` when `candidate` is strictly newer than `reference` on `main_commits`.
    #[must_use]
    pub fn is_strictly_newer_on_main(&self, candidate: &str, reference: &str) -> bool {
        let cand_pos = self.main_commits.iter().position(|sha| sha == candidate);
        let ref_pos = self.main_commits.iter().position(|sha| sha == reference);
        matches!((cand_pos, ref_pos), (Some(c), Some(r)) if c < r)
    }
}

/// Result of revalidating one Polar (`commander-ios-arm64`) CI-artifact candidate before prepare
/// or deliver dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolarRevalidation {
    /// Exact `(source_commit, ci_run_id, ci_run_attempt, ci_artifact_id)` remains the latest
    /// verified `commander-ios-arm64` candidate on current first-parent `refs/heads/main`.
    Eligible {
        inspection: Box<SigningInspection>,
        candidate: Box<VerifiedCiSigningInput>,
    },
    /// A strictly newer verified `commander-ios-arm64` commit superseded `source_commit`.
    Superseded {
        newer_commit: String,
        inspection: Box<SigningInspection>,
    },
    /// The candidate is no longer eligible (off `main`, run/attempt/artifact changed, or rejected).
    Ineligible { code: &'static str, message: String },
}

/// Evaluates a fresh [`SigningInspection`] against one Polar iOS product (`commander-ios-arm64`
/// or `operator-ios-arm64`) candidate.
#[must_use]
pub fn evaluate_ios_product_revalidation(
    product: SigningProduct,
    inspection: SigningInspection,
    source_commit: &str,
    ci_run_id: u64,
    ci_run_attempt: u32,
    ci_artifact_id: u64,
) -> PolarRevalidation {
    if !matches!(
        product,
        SigningProduct::CommanderIos | SigningProduct::OperatorIos | SigningProduct::VaultIos
    ) {
        return PolarRevalidation::Ineligible {
            code: "polar.policy_violation",
            message: format!(
                "product {} is not a Polar iOS signing product",
                product.id()
            ),
        };
    }
    if !inspection.contains_on_main(source_commit) {
        return PolarRevalidation::Ineligible {
            code: "polar.policy_violation",
            message: format!(
                "commit {source_commit} is no longer on current first-parent refs/heads/main"
            ),
        };
    }

    match inspection.get(product).clone() {
        ProductDiscovery::Candidate(latest) => {
            if latest.source_commit == source_commit {
                let latest_run_id = u64::try_from(latest.run_id).unwrap_or(0);
                let latest_artifact_id = u64::try_from(latest.artifact_id).unwrap_or(0);
                if latest_run_id == ci_run_id
                    && latest.run_attempt == ci_run_attempt
                    && latest_artifact_id == ci_artifact_id
                {
                    PolarRevalidation::Eligible {
                        inspection: Box::new(inspection),
                        candidate: Box::new(latest),
                    }
                } else {
                    PolarRevalidation::Ineligible {
                        code: "polar.policy_violation",
                        message: format!(
                            "commit {source_commit} latest verified {} run/attempt/artifact ({}/{}/{}) no longer matches prepared ({ci_run_id}/{ci_run_attempt}/{ci_artifact_id})",
                            product.id(),
                            latest.run_id,
                            latest.run_attempt,
                            latest.artifact_id
                        ),
                    }
                }
            } else if inspection.is_strictly_newer_on_main(&latest.source_commit, source_commit) {
                PolarRevalidation::Superseded {
                    newer_commit: latest.source_commit,
                    inspection: Box::new(inspection),
                }
            } else {
                PolarRevalidation::Ineligible {
                    code: "polar.policy_violation",
                    message: format!(
                        "commit {source_commit} is no longer verified for {} Polar delivery (latest verified is {})",
                        product.id(),
                        latest.source_commit
                    ),
                }
            }
        }
        ProductDiscovery::Rejected(err) => PolarRevalidation::Ineligible {
            code: err.code,
            message: err.message,
        },
        ProductDiscovery::None => PolarRevalidation::Ineligible {
            code: "polar.policy_violation",
            message: format!(
                "commit {source_commit} no longer has a verified {} CI signing artifact on refs/heads/main",
                product.id()
            ),
        },
    }
}

/// Evaluates a fresh [`SigningInspection`] against a Polar (`commander-ios-arm64`) candidate.
#[must_use]
pub fn evaluate_commander_ios_revalidation(
    inspection: SigningInspection,
    source_commit: &str,
    ci_run_id: u64,
    ci_run_attempt: u32,
    ci_artifact_id: u64,
) -> PolarRevalidation {
    evaluate_ios_product_revalidation(
        SigningProduct::CommanderIos,
        inspection,
        source_commit,
        ci_run_id,
        ci_run_attempt,
        ci_artifact_id,
    )
}

/// Verified outer GitHub Actions artifact ZIP downloaded into a private temporary file.
#[derive(Debug)]
pub struct DownloadedArtifactZip {
    pub file: tempfile::NamedTempFile,
    pub bytes: u64,
    pub sha256: Sha256Hex,
}

/// Failure while downloading and verifying an immutable GitHub Actions artifact ZIP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactDownloadError {
    /// Transient GitHub or network unavailability; safe to retry.
    Unavailable(String),
    /// Redirect, size bound, or immutable SHA-256 digest check failed closed.
    Integrity { code: &'static str, message: String },
}

impl std::fmt::Display for ArtifactDownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(msg) => f.write_str(msg),
            Self::Integrity { code, message } => write!(f, "{code}: {message}"),
        }
    }
}

impl std::error::Error for ArtifactDownloadError {}

#[derive(Debug, Clone, Deserialize)]
struct RunRepository {
    id: i64,
    full_name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowRunsPage {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    workflow_runs: Vec<WorkflowRun>,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowRun {
    id: i64,
    run_number: i64,
    run_attempt: u32,
    path: String,
    event: String,
    head_branch: Option<String>,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
    created_at: DateTime<Utc>,
    repository: RunRepository,
    head_repository: Option<RunRepository>,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowJobsPage {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    jobs: Vec<WorkflowJob>,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowStep {
    name: String,
    status: String,
    conclusion: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowJob {
    id: i64,
    run_id: i64,
    run_attempt: u32,
    head_sha: String,
    name: String,
    status: String,
    conclusion: Option<String>,
    started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    runner_group_name: Option<String>,
    #[serde(default)]
    steps: Vec<WorkflowStep>,
}

#[derive(Debug, Clone, Deserialize)]
struct ArtifactsPage {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    artifacts: Vec<WorkflowArtifact>,
}

#[derive(Debug, Clone, Deserialize)]
struct ArtifactWorkflowRun {
    id: i64,
    repository_id: i64,
    head_repository_id: i64,
    head_branch: Option<String>,
    head_sha: String,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowArtifact {
    id: i64,
    name: String,
    size_in_bytes: u64,
    expired: bool,
    digest: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    workflow_run: Option<ArtifactWorkflowRun>,
}

/// Bounded memoization capacity for immutable completed `(run_id, run_attempt)` runs recording
/// per-product signing intent `(agent_station, darwin_technician)` so repeated wakes skip
/// unrelated completed commits without extra GitHub API calls while ALWAYS re-reading any
/// candidate needed for dispatch fresh from GitHub.
const MAX_RUN_INTENT_CACHE_ENTRIES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RunIntentAttemptKey {
    api: String,
    repository: String,
    head_sha: String,
    run_id: i64,
    run_attempt: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RunIntentFlags {
    station: bool,
    technician: bool,
    commander: bool,
    orbit_app: bool,
    remote_control: bool,
    commander_ios: bool,
    annotator: bool,
    operator: bool,
    operator_ios: bool,
    vault: bool,
    vault_ios: bool,
}

#[derive(Default)]
struct RunIntentAttemptCache {
    order: VecDeque<RunIntentAttemptKey>,
    entries: HashMap<RunIntentAttemptKey, RunIntentFlags>,
}

impl RunIntentAttemptCache {
    fn get(&self, key: &RunIntentAttemptKey) -> Option<RunIntentFlags> {
        self.entries.get(key).copied()
    }

    fn insert(&mut self, key: RunIntentAttemptKey, flags: RunIntentFlags) {
        if let Some(existing) = self.entries.get_mut(&key) {
            *existing = flags;
            return;
        }
        if self.entries.len() >= MAX_RUN_INTENT_CACHE_ENTRIES
            && let Some(evicted) = self.order.pop_front()
        {
            self.entries.remove(&evicted);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, flags);
    }
}

static RUN_INTENT_CACHE: LazyLock<Mutex<RunIntentAttemptCache>> =
    LazyLock::new(|| Mutex::new(RunIntentAttemptCache::default()));

#[derive(Debug, Clone, Copy)]
struct ListedRunSummary {
    run_number: i64,
    run_id: i64,
    run_attempt: u32,
    completed: bool,
    run_count: usize,
}

/// Durable settled watermark for one product on `refs/heads/main`, allowing `inspect_signing_inputs_since`
/// to stop walking older commits once it reaches known settled history while still detecting newer
/// runs or attempts on the settled commit itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigningWatermark {
    pub source_commit: String,
    pub run_id: i64,
    pub run_attempt: u32,
}

/// Optional per-product settled watermarks supplied from Hub SQLite state so wakes do not re-scan
/// 20 commits x 5 GitHub calls on every tick.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SigningSettledWatermarks {
    pub agent_station: Option<SigningWatermark>,
    pub darwin_technician: Option<SigningWatermark>,
    pub commander: Option<SigningWatermark>,
    pub orbit_app: Option<SigningWatermark>,
    pub remote_control: Option<SigningWatermark>,
    pub commander_ios: Option<SigningWatermark>,
    pub annotator: Option<SigningWatermark>,
    pub operator: Option<SigningWatermark>,
    pub operator_ios: Option<SigningWatermark>,
    pub vault: Option<SigningWatermark>,
    pub vault_ios: Option<SigningWatermark>,
}

impl SigningSettledWatermarks {
    fn for_product(&self, product: SigningProduct) -> Option<&SigningWatermark> {
        match product {
            SigningProduct::AgentStation => self.agent_station.as_ref(),
            SigningProduct::DarwinTechnician => self.darwin_technician.as_ref(),
            SigningProduct::Commander => self.commander.as_ref(),
            SigningProduct::OrbitApp => self.orbit_app.as_ref(),
            SigningProduct::RemoteControl => self.remote_control.as_ref(),
            SigningProduct::CommanderIos => self.commander_ios.as_ref(),
            SigningProduct::Annotator => self.annotator.as_ref(),
            SigningProduct::Operator => self.operator.as_ref(),
            SigningProduct::OperatorIos => self.operator_ios.as_ref(),
            SigningProduct::Vault => self.vault.as_ref(),
            SigningProduct::VaultIos => self.vault_ios.as_ref(),
        }
    }
}

impl Settings {
    /// Inspects current protected `refs/heads/main` first-parent history on `hardimpactdev/orbit`
    /// for the latest verified immutable CI signing inputs for Agent Station and Darwin Technician.
    ///
    /// Uses two narrowly scoped repository read tokens:
    /// - `contents: read` + `checks: read` for `refs/heads/main` first-parent history and check runs
    /// - `actions: read` for `.github/workflows/ci.yml` runs, attempts, jobs, and artifacts
    pub async fn inspect_signing_inputs(&self, api: &str) -> Result<SigningInspection> {
        self.inspect_signing_inputs_since(api, &SigningSettledWatermarks::default())
            .await
    }

    /// Like [`Self::inspect_signing_inputs`], stopping each product's scan once it reaches its
    /// settled [`SigningWatermark`] on `refs/heads/main` (unless a strictly newer run or attempt
    /// exists on the watermark commit itself) and skipping immutable completed no-intent attempts
    /// via bounded memoization, while always performing a fresh authoritative re-read on any
    /// candidate returned for dispatch.
    pub async fn inspect_signing_inputs_since(
        &self,
        api: &str,
        watermarks: &SigningSettledWatermarks,
    ) -> Result<SigningInspection> {
        Box::pin(async move {
            if !self.matches_repository(APPROVED_REPOSITORY) {
                return Err(GitHubError::Invalid("signing repository"));
            }
            let contents_checks_token =
                Zeroizing::new(token(self, api, &["contents", "checks"]).await?);
            let actions_token = Zeroizing::new(token(self, api, &["actions"]).await?);
            let source = SigningSource {
                settings: self,
                api,
                contents_checks_token: &contents_checks_token,
                actions_token: &actions_token,
            };
            source.inspect(watermarks, Utc::now()).await
        })
        .await
    }

    /// Inspects current protected `refs/heads/main` first-parent history for one allowlisted
    /// signing repository (for example `"hardimpactdev/annotator"`), minting narrowly scoped
    /// installation read tokens for that repository via the installed GitHub App.
    ///
    /// Strictly refuses any repository outside [`SigningProduct::ALL`]. External repositories with
    /// no `ci.yml` workflow or no signing runs yet return `ProductDiscovery::None` cleanly.
    pub async fn inspect_signing_inputs_for_repo(
        &self,
        api: &str,
        repository: &str,
        watermarks: &SigningSettledWatermarks,
    ) -> Result<SigningInspection> {
        Box::pin(async move {
            let Some(canonical_repo) = SigningProduct::approved_repository(repository) else {
                return Err(GitHubError::Invalid("signing repository"));
            };
            if canonical_repo.eq_ignore_ascii_case(APPROVED_REPOSITORY) {
                return self.inspect_signing_inputs_since(api, watermarks).await;
            }
            let repo_settings = Settings::new(canonical_repo, REQUIRED_CHECKS_JOB_NAME.to_owned())?;
            let contents_checks_token = Zeroizing::new(
                token_for_repository(&repo_settings.repository, api, &["contents", "checks"])
                    .await?,
            );
            let actions_token = Zeroizing::new(
                token_for_repository(&repo_settings.repository, api, &["actions"]).await?,
            );
            let source = SigningSource {
                settings: &repo_settings,
                api,
                contents_checks_token: &contents_checks_token,
                actions_token: &actions_token,
            };
            source.inspect(watermarks, Utc::now()).await
        })
        .await
    }

    /// Revalidates that `(source_commit, ci_run_id, ci_run_attempt, ci_artifact_id)` is still the
    /// latest verified CI signing input for a Polar iOS `product` (`CommanderIos` or `OperatorIos`)
    /// on `product.repository()`'s current first-parent `refs/heads/main`, refusing stale or
    /// superseded runs.
    pub async fn revalidate_ios_product(
        &self,
        product: SigningProduct,
        api: &str,
        source_commit: &str,
        ci_run_id: u64,
        ci_run_attempt: u32,
        ci_artifact_id: u64,
    ) -> Result<PolarRevalidation> {
        Box::pin(async move {
            if !matches!(
                product,
                SigningProduct::CommanderIos
                    | SigningProduct::OperatorIos
                    | SigningProduct::VaultIos
            ) {
                return Err(GitHubError::Invalid("polar signing product"));
            }
            let inspection = self
                .inspect_signing_inputs_for_repo(
                    api,
                    product.repository(),
                    &SigningSettledWatermarks::default(),
                )
                .await?;
            Ok(evaluate_ios_product_revalidation(
                product,
                inspection,
                source_commit,
                ci_run_id,
                ci_run_attempt,
                ci_artifact_id,
            ))
        })
        .await
    }

    /// Revalidates that `(source_commit, ci_run_id, ci_run_attempt, ci_artifact_id)` is still the
    /// latest verified `commander-ios-arm64` CI signing input on current first-parent
    /// `refs/heads/main`, refusing stale or superseded runs.
    pub async fn revalidate_commander_ios(
        &self,
        api: &str,
        source_commit: &str,
        ci_run_id: u64,
        ci_run_attempt: u32,
        ci_artifact_id: u64,
    ) -> Result<PolarRevalidation> {
        Box::pin(self.revalidate_ios_product(
            SigningProduct::CommanderIos,
            api,
            source_commit,
            ci_run_id,
            ci_run_attempt,
            ci_artifact_id,
        ))
        .await
    }

    /// Downloads one verified GitHub Actions artifact ZIP into a private temporary file in
    /// `directory` using a narrowly scoped `actions: read` token, safe HTTPS-only unauthenticated
    /// redirect handling, strict byte-size caps, and constant-time SHA-256 verification against
    /// GitHub's immutable artifact digest.
    pub async fn download_signing_artifact_zip(
        &self,
        api: &str,
        candidate: &VerifiedCiSigningInput,
        directory: &Path,
    ) -> std::result::Result<DownloadedArtifactZip, ArtifactDownloadError> {
        Box::pin(async move {
            let product_repo = candidate.product.repository();
            let is_orbit_product = product_repo.eq_ignore_ascii_case(APPROVED_REPOSITORY);
            if (is_orbit_product && !self.matches_repository(APPROVED_REPOSITORY))
                || !candidate.repository.eq_ignore_ascii_case(product_repo)
            {
                return Err(ArtifactDownloadError::Integrity {
                    code: "macos_signing.policy_violation",
                    message: "refusing signing artifact download for unapproved repository".into(),
                });
            }
            let expected_name = candidate
                .product
                .contract()
                .verified_artifact_name(candidate.run_id, candidate.run_attempt);
            if candidate.artifact_name != expected_name {
                return Err(ArtifactDownloadError::Integrity {
                    code: "macos_signing.ci_artifact_provenance_mismatch",
                    message: format!(
                        "signing artifact name {:?} does not match expected verified artifact {expected_name:?}",
                        candidate.artifact_name
                    ),
                });
            }
            if candidate.artifact_id <= 0
                || candidate.artifact_size_bytes == 0
                || candidate.artifact_size_bytes > candidate.product.contract().max_outer_zip_bytes
            {
                return Err(ArtifactDownloadError::Integrity {
                    code: "macos_signing.archive_invalid",
                    message: "signing artifact ID or declared byte size is out of bounds".into(),
                });
            }

            let target_repo =
                Repository::parse(product_repo).map_err(|_| ArtifactDownloadError::Integrity {
                    code: "macos_signing.policy_violation",
                    message: "signing product repository is invalid".into(),
                })?;
            let actions_token = Zeroizing::new(
                token_for_repository(&target_repo, api, &["actions"])
                    .await
                    .map_err(|err| {
                        ArtifactDownloadError::Unavailable(format!(
                            "mint actions:read token for artifact download: {err}"
                        ))
                    })?,
            );
            download_artifact_zip_with_token(
                api,
                &target_repo.path(),
                actions_token.as_str(),
                candidate,
                directory,
            )
            .await
        })
        .await
    }
}

struct SigningSource<'a> {
    settings: &'a Settings,
    api: &'a str,
    contents_checks_token: &'a str,
    actions_token: &'a str,
}

impl SigningSource<'_> {
    fn repo_full_name(&self) -> String {
        format!(
            "{}/{}",
            self.settings.repository.owner, self.settings.repository.name
        )
    }

    async fn inspect(
        &self,
        watermarks: &SigningSettledWatermarks,
        now: DateTime<Utc>,
    ) -> Result<SigningInspection> {
        let repo_full_name = self.repo_full_name();
        let commits = self.first_parent_main_commits().await?;
        let branch_head = commits.first().ok_or(GitHubError::Unavailable)?.clone();

        // Single bulk read of recent `ci.yml` main pushes so unbuilt commits and already-settled
        // watermarks cost zero per-commit API calls.
        let recent_runs = self.list_main_push_runs().await?;
        let mut latest_listed_by_commit: HashMap<String, ListedRunSummary> = HashMap::new();
        for run in &recent_runs {
            let sha = run.head_sha.to_ascii_lowercase();
            if !valid_sha(&sha) || !is_canonical_ci_main_push(run, &sha, &repo_full_name) {
                continue;
            }
            let completed = run.status == "completed";
            latest_listed_by_commit
                .entry(sha)
                .and_modify(|cur| {
                    cur.run_count = cur.run_count.saturating_add(1);
                    if (run.run_number, run.id, run.run_attempt)
                        > (cur.run_number, cur.run_id, cur.run_attempt)
                    {
                        cur.run_number = run.run_number;
                        cur.run_id = run.id;
                        cur.run_attempt = run.run_attempt;
                        cur.completed = completed;
                    }
                })
                .or_insert(ListedRunSummary {
                    run_number: run.run_number,
                    run_id: run.id,
                    run_attempt: run.run_attempt,
                    completed,
                    run_count: 1,
                });
        }

        let product_applies =
            |product: SigningProduct| product.repository().eq_ignore_ascii_case(&repo_full_name);
        let mut station: Option<ProductDiscovery> = None;
        let mut technician: Option<ProductDiscovery> = None;
        let mut commander: Option<ProductDiscovery> = None;
        let mut orbit_app: Option<ProductDiscovery> = None;
        let mut remote_control: Option<ProductDiscovery> = None;
        let mut commander_ios: Option<ProductDiscovery> = None;
        let mut annotator: Option<ProductDiscovery> = None;
        let mut operator: Option<ProductDiscovery> = None;
        let mut operator_ios: Option<ProductDiscovery> = None;
        let mut vault: Option<ProductDiscovery> = None;
        let mut vault_ios: Option<ProductDiscovery> = None;
        let mut station_done = !product_applies(SigningProduct::AgentStation);
        let mut technician_done = !product_applies(SigningProduct::DarwinTechnician);
        let mut commander_done = !product_applies(SigningProduct::Commander);
        let mut orbit_app_done = !product_applies(SigningProduct::OrbitApp);
        let mut remote_control_done = !product_applies(SigningProduct::RemoteControl);
        let mut commander_ios_done = !product_applies(SigningProduct::CommanderIos);
        let mut annotator_done = !product_applies(SigningProduct::Annotator);
        let mut operator_done = !product_applies(SigningProduct::Operator);
        let mut operator_ios_done = !product_applies(SigningProduct::OperatorIos);
        let mut vault_done = !product_applies(SigningProduct::Vault);
        let mut vault_ios_done = !product_applies(SigningProduct::VaultIos);
        let repo_path = self.settings.repository.path();

        for sha in &commits {
            if (station.is_some() || station_done)
                && (technician.is_some() || technician_done)
                && (commander.is_some() || commander_done)
                && (orbit_app.is_some() || orbit_app_done)
                && (remote_control.is_some() || remote_control_done)
                && (commander_ios.is_some() || commander_ios_done)
                && (annotator.is_some() || annotator_done)
                && (operator.is_some() || operator_done)
                && (operator_ios.is_some() || operator_ios_done)
                && (vault.is_some() || vault_done)
                && (vault_ios.is_some() || vault_ios_done)
            {
                break;
            }

            let listed_summary = latest_listed_by_commit.get(sha).copied();
            let check_watermark = |product: SigningProduct, done: &mut bool| -> bool {
                if *done {
                    return false;
                }
                if let Some(wm) = watermarks.for_product(product)
                    && wm.source_commit == *sha
                {
                    // Stop walking older commits past this settled watermark in all cases.
                    *done = true;
                    // Only inspect this settled commit itself if bulk `recent_runs` reveals a
                    // strictly newer run or attempt (e.g. rerun / conflict check).
                    return listed_summary.is_some_and(|listed| {
                        (listed.run_id, listed.run_attempt) > (wm.run_id, wm.run_attempt)
                    });
                }
                true
            };

            let need_station = station.is_none()
                && check_watermark(SigningProduct::AgentStation, &mut station_done);
            let need_technician = technician.is_none()
                && check_watermark(SigningProduct::DarwinTechnician, &mut technician_done);
            let need_commander = commander.is_none()
                && check_watermark(SigningProduct::Commander, &mut commander_done);
            let need_orbit_app = orbit_app.is_none()
                && check_watermark(SigningProduct::OrbitApp, &mut orbit_app_done);
            let need_remote_control = remote_control.is_none()
                && check_watermark(SigningProduct::RemoteControl, &mut remote_control_done);
            let need_commander_ios = commander_ios.is_none()
                && check_watermark(SigningProduct::CommanderIos, &mut commander_ios_done);
            let need_annotator = annotator.is_none()
                && check_watermark(SigningProduct::Annotator, &mut annotator_done);
            let need_operator =
                operator.is_none() && check_watermark(SigningProduct::Operator, &mut operator_done);
            let need_operator_ios = operator_ios.is_none()
                && check_watermark(SigningProduct::OperatorIos, &mut operator_ios_done);
            let need_vault =
                vault.is_none() && check_watermark(SigningProduct::Vault, &mut vault_done);
            let need_vault_ios = vault_ios.is_none()
                && check_watermark(SigningProduct::VaultIos, &mut vault_ios_done);

            if !need_station
                && !need_technician
                && !need_commander
                && !need_orbit_app
                && !need_remote_control
                && !need_commander_ios
                && !need_annotator
                && !need_operator
                && !need_operator_ios
                && !need_vault
                && !need_vault_ios
            {
                continue;
            }
            let Some(listed) = listed_summary else {
                continue;
            };

            // Bounded memoization strictly for unambiguous completed `(run_id, run_attempt)` runs
            // already proven to have no active signing intent for any product we still need.
            // Any new run or attempt misses the cache automatically, and any commit with active
            // signing intent for a needed product ALWAYS undergoes a fresh authoritative re-read
            // below before returning a candidate for dispatch.
            let cache_key = RunIntentAttemptKey {
                api: self.api.to_owned(),
                repository: repo_path.clone(),
                head_sha: sha.clone(),
                run_id: listed.run_id,
                run_attempt: listed.run_attempt,
            };
            if listed.run_count == 1
                && listed.completed
                && let Some(cached) = RUN_INTENT_CACHE
                    .lock()
                    .ok()
                    .and_then(|cache| cache.get(&cache_key))
                && !((need_station && cached.station)
                    || (need_technician && cached.technician)
                    || (need_commander && cached.commander)
                    || (need_orbit_app && cached.orbit_app)
                    || (need_remote_control && cached.remote_control)
                    || (need_commander_ios && cached.commander_ios)
                    || (need_annotator && cached.annotator)
                    || (need_operator && cached.operator)
                    || (need_operator_ios && cached.operator_ios)
                    || (need_vault && cached.vault)
                    || (need_vault_ios && cached.vault_ios))
            {
                continue;
            }

            let runs_for_commit = self.list_commit_main_push_runs(sha).await?;
            let valid_runs: Vec<WorkflowRun> = runs_for_commit
                .into_iter()
                .filter(|run| is_canonical_ci_main_push(run, sha, &repo_full_name))
                .collect();
            if valid_runs.is_empty() {
                continue;
            }

            let latest_run = match select_latest_run(&valid_runs, sha) {
                Ok(run) => run,
                Err(err) => {
                    // Fail closed per product if any run for this commit showed signing activity.
                    let active = self.runs_signing_activity(&valid_runs).await?;
                    if active.contains(&SigningProduct::AgentStation) && need_station {
                        station = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::DarwinTechnician) && need_technician {
                        technician = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::Commander) && need_commander {
                        commander = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::OrbitApp) && need_orbit_app {
                        orbit_app = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::RemoteControl) && need_remote_control {
                        remote_control = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::CommanderIos) && need_commander_ios {
                        commander_ios = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::Annotator) && need_annotator {
                        annotator = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::Operator) && need_operator {
                        operator = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::OperatorIos) && need_operator_ios {
                        operator_ios = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::Vault) && need_vault {
                        vault = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::VaultIos) && need_vault_ios {
                        vault_ios = Some(ProductDiscovery::Rejected(err));
                    }
                    continue;
                }
            };

            // Fetch authoritative run summary and latest attempt directly so a newer attempt can
            // never be missed or bypassed by a stale list snapshot.
            let latest_attempt = match self
                .fetch_authoritative_latest_attempt(latest_run, sha)
                .await
            {
                Ok(run) => run,
                Err(AuthoritativeAttemptError::Transport(err)) => return Err(err),
                Err(AuthoritativeAttemptError::Rejected(err)) => {
                    let active = self
                        .run_signing_activity(latest_run.id, latest_run.run_attempt)
                        .await?;
                    if active.contains(&SigningProduct::AgentStation) && need_station {
                        station = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::DarwinTechnician) && need_technician {
                        technician = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::Commander) && need_commander {
                        commander = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::OrbitApp) && need_orbit_app {
                        orbit_app = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::RemoteControl) && need_remote_control {
                        remote_control = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::CommanderIos) && need_commander_ios {
                        commander_ios = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::Annotator) && need_annotator {
                        annotator = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::Operator) && need_operator {
                        operator = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::OperatorIos) && need_operator_ios {
                        operator_ios = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::Vault) && need_vault {
                        vault = Some(ProductDiscovery::Rejected(err.clone()));
                    }
                    if active.contains(&SigningProduct::VaultIos) && need_vault_ios {
                        vault_ios = Some(ProductDiscovery::Rejected(err));
                    }
                    continue;
                }
            };

            let jobs = self
                .list_attempt_jobs(latest_attempt.id, latest_attempt.run_attempt)
                .await?;
            let artifacts = self.list_run_artifacts(latest_attempt.id).await?;

            let any_station_intent = product_applies(SigningProduct::AgentStation)
                && has_product_signing_intent(SigningProduct::AgentStation, &jobs, &artifacts);
            let any_technician_intent = product_applies(SigningProduct::DarwinTechnician)
                && has_product_signing_intent(SigningProduct::DarwinTechnician, &jobs, &artifacts);
            let any_commander_intent = product_applies(SigningProduct::Commander)
                && has_product_signing_intent(SigningProduct::Commander, &jobs, &artifacts);
            let any_orbit_app_intent = product_applies(SigningProduct::OrbitApp)
                && has_product_signing_intent(SigningProduct::OrbitApp, &jobs, &artifacts);
            let any_remote_control_intent = product_applies(SigningProduct::RemoteControl)
                && has_product_signing_intent(SigningProduct::RemoteControl, &jobs, &artifacts);
            let any_commander_ios_intent = product_applies(SigningProduct::CommanderIos)
                && has_product_signing_intent(SigningProduct::CommanderIos, &jobs, &artifacts);
            let any_annotator_intent = product_applies(SigningProduct::Annotator)
                && has_product_signing_intent(SigningProduct::Annotator, &jobs, &artifacts);
            let any_operator_intent = product_applies(SigningProduct::Operator)
                && has_product_signing_intent(SigningProduct::Operator, &jobs, &artifacts);
            let any_operator_ios_intent = product_applies(SigningProduct::OperatorIos)
                && has_product_signing_intent(SigningProduct::OperatorIos, &jobs, &artifacts);
            let any_vault_intent = product_applies(SigningProduct::Vault)
                && has_product_signing_intent(SigningProduct::Vault, &jobs, &artifacts);
            let any_vault_ios_intent = product_applies(SigningProduct::VaultIos)
                && has_product_signing_intent(SigningProduct::VaultIos, &jobs, &artifacts);

            if valid_runs.len() == 1
                && latest_attempt.status == "completed"
                && let Ok(mut cache) = RUN_INTENT_CACHE.lock()
            {
                cache.insert(
                    RunIntentAttemptKey {
                        api: self.api.to_owned(),
                        repository: repo_path.clone(),
                        head_sha: sha.clone(),
                        run_id: latest_attempt.id,
                        run_attempt: latest_attempt.run_attempt,
                    },
                    RunIntentFlags {
                        station: any_station_intent,
                        technician: any_technician_intent,
                        commander: any_commander_intent,
                        orbit_app: any_orbit_app_intent,
                        remote_control: any_remote_control_intent,
                        commander_ios: any_commander_ios_intent,
                        annotator: any_annotator_intent,
                        operator: any_operator_intent,
                        operator_ios: any_operator_ios_intent,
                        vault: any_vault_intent,
                        vault_ios: any_vault_ios_intent,
                    },
                );
            }

            let station_intent = need_station && any_station_intent;
            let technician_intent = need_technician && any_technician_intent;
            let commander_intent = need_commander && any_commander_intent;
            let orbit_app_intent = need_orbit_app && any_orbit_app_intent;
            let remote_control_intent = need_remote_control && any_remote_control_intent;
            let commander_ios_intent = need_commander_ios && any_commander_ios_intent;
            let annotator_intent = need_annotator && any_annotator_intent;
            let operator_intent = need_operator && any_operator_intent;
            let operator_ios_intent = need_operator_ios && any_operator_ios_intent;
            let vault_intent = need_vault && any_vault_intent;
            let vault_ios_intent = need_vault_ios && any_vault_ios_intent;
            if !station_intent
                && !technician_intent
                && !commander_intent
                && !orbit_app_intent
                && !remote_control_intent
                && !commander_ios_intent
                && !annotator_intent
                && !operator_intent
                && !operator_ios_intent
                && !vault_intent
                && !vault_ios_intent
            {
                continue;
            }

            // Verify Required checks check-run on this exact commit (never sufficient alone;
            // exact jobs inside the same run/attempt are verified independently below).
            let check_runs_list = check_runs(
                self.api,
                self.contents_checks_token,
                &self.settings.repository,
                sha,
                &self.settings.check,
            )
            .await?;
            let required_check_passed =
                RequiredCheckState::of(&check_runs_list, sha, &self.settings.check)
                    == RequiredCheckState::Passed;

            if station_intent {
                station = Some(verify_product_in_run(
                    SigningProduct::AgentStation,
                    &latest_attempt,
                    sha,
                    required_check_passed,
                    &jobs,
                    &artifacts,
                    now,
                ));
            }
            if technician_intent {
                technician = Some(verify_product_in_run(
                    SigningProduct::DarwinTechnician,
                    &latest_attempt,
                    sha,
                    required_check_passed,
                    &jobs,
                    &artifacts,
                    now,
                ));
            }
            if commander_intent {
                commander = Some(verify_product_in_run(
                    SigningProduct::Commander,
                    &latest_attempt,
                    sha,
                    required_check_passed,
                    &jobs,
                    &artifacts,
                    now,
                ));
            }
            if orbit_app_intent {
                orbit_app = Some(verify_product_in_run(
                    SigningProduct::OrbitApp,
                    &latest_attempt,
                    sha,
                    required_check_passed,
                    &jobs,
                    &artifacts,
                    now,
                ));
            }
            if remote_control_intent {
                remote_control = Some(verify_product_in_run(
                    SigningProduct::RemoteControl,
                    &latest_attempt,
                    sha,
                    required_check_passed,
                    &jobs,
                    &artifacts,
                    now,
                ));
            }
            if commander_ios_intent {
                commander_ios = Some(verify_product_in_run(
                    SigningProduct::CommanderIos,
                    &latest_attempt,
                    sha,
                    required_check_passed,
                    &jobs,
                    &artifacts,
                    now,
                ));
            }
            if annotator_intent {
                annotator = Some(verify_product_in_run(
                    SigningProduct::Annotator,
                    &latest_attempt,
                    sha,
                    required_check_passed,
                    &jobs,
                    &artifacts,
                    now,
                ));
            }
            if operator_intent {
                operator = Some(verify_product_in_run(
                    SigningProduct::Operator,
                    &latest_attempt,
                    sha,
                    required_check_passed,
                    &jobs,
                    &artifacts,
                    now,
                ));
            }
            if operator_ios_intent {
                operator_ios = Some(verify_product_in_run(
                    SigningProduct::OperatorIos,
                    &latest_attempt,
                    sha,
                    required_check_passed,
                    &jobs,
                    &artifacts,
                    now,
                ));
            }
            if vault_intent {
                vault = Some(verify_product_in_run(
                    SigningProduct::Vault,
                    &latest_attempt,
                    sha,
                    required_check_passed,
                    &jobs,
                    &artifacts,
                    now,
                ));
            }
            if vault_ios_intent {
                vault_ios = Some(verify_product_in_run(
                    SigningProduct::VaultIos,
                    &latest_attempt,
                    sha,
                    required_check_passed,
                    &jobs,
                    &artifacts,
                    now,
                ));
            }
        }

        Ok(SigningInspection {
            branch_head,
            main_commits: commits,
            agent_station: station.unwrap_or(ProductDiscovery::None),
            darwin_technician: technician.unwrap_or(ProductDiscovery::None),
            commander: commander.unwrap_or(ProductDiscovery::None),
            orbit_app: orbit_app.unwrap_or(ProductDiscovery::None),
            remote_control: remote_control.unwrap_or(ProductDiscovery::None),
            commander_ios: commander_ios.unwrap_or(ProductDiscovery::None),
            annotator: annotator.unwrap_or(ProductDiscovery::None),
            operator: operator.unwrap_or(ProductDiscovery::None),
            operator_ios: operator_ios.unwrap_or(ProductDiscovery::None),
            vault: vault.unwrap_or(ProductDiscovery::None),
            vault_ios: vault_ios.unwrap_or(ProductDiscovery::None),
        })
    }

    async fn first_parent_main_commits(&self) -> Result<Vec<String>> {
        let mut rows = self.commits_page(&format!("refs/heads/{BRANCH}")).await?;
        let head = rows.first().ok_or(GitHubError::Unavailable)?.sha.clone();
        if !valid_sha(&head) {
            return Err(GitHubError::Unavailable);
        }
        let mut at = head;
        let mut ordered = Vec::new();
        let mut seen = HashSet::new();

        for page_num in 1..=PAGES {
            if rows.len() > PAGE_SIZE || rows.first().is_none_or(|row| row.sha != at) {
                return Err(GitHubError::Unavailable);
            }
            let mut parents = HashMap::new();
            for row in rows {
                if !valid_sha(&row.sha)
                    || row.parents.iter().any(|parent| !valid_sha(&parent.sha))
                    || parents
                        .insert(row.sha, row.parents.into_iter().next())
                        .is_some()
                {
                    return Err(GitHubError::Unavailable);
                }
            }
            while let Some(parent) = parents.remove(&at) {
                if !seen.insert(at.clone()) {
                    return Err(GitHubError::Unavailable);
                }
                ordered.push(at.clone());
                if ordered.len() == CANDIDATES {
                    return Ok(ordered);
                }
                let Some(parent) = parent else {
                    return Ok(ordered);
                };
                at = parent.sha;
            }
            if page_num == PAGES {
                break;
            }
            rows = self.commits_page(&at).await?;
        }
        Ok(ordered)
    }

    async fn commits_page(&self, start: &str) -> Result<Vec<Commit>> {
        let path = format!("{}/commits", self.settings.repository.path());
        let reply = send(
            request(Method::GET, self.api, &path)
                .token(self.contents_checks_token)
                .query([("sha", start)])
                .query([("per_page", PAGE_SIZE)]),
        )
        .await?;
        serde_json::from_value(ok_json(&reply)?).map_err(|_| GitHubError::Unavailable)
    }

    async fn list_main_push_runs(&self) -> Result<Vec<WorkflowRun>> {
        let path = format!(
            "{}/actions/workflows/{SIGNING_WORKFLOW_FILE}/runs",
            self.settings.repository.path()
        );
        let reply = send(
            request(Method::GET, self.api, &path)
                .token(self.actions_token)
                .query([("event", "push"), ("branch", BRANCH)])
                .query([("per_page", PAGE_SIZE)]),
        )
        .await?;
        if reply.status() == StatusCode::NOT_FOUND
            && !self
                .repo_full_name()
                .eq_ignore_ascii_case(APPROVED_REPOSITORY)
        {
            return Ok(Vec::new());
        }
        let page: WorkflowRunsPage =
            serde_json::from_value(ok_json(&reply)?).map_err(|_| GitHubError::Unavailable)?;
        if page.workflow_runs.len() > PAGE_SIZE {
            return Err(GitHubError::Unavailable);
        }
        Ok(page.workflow_runs)
    }

    async fn list_commit_main_push_runs(&self, sha: &str) -> Result<Vec<WorkflowRun>> {
        let path = format!(
            "{}/actions/workflows/{SIGNING_WORKFLOW_FILE}/runs",
            self.settings.repository.path()
        );
        let reply = send(
            request(Method::GET, self.api, &path)
                .token(self.actions_token)
                .query([("head_sha", sha), ("event", "push"), ("branch", BRANCH)])
                .query([("per_page", PAGE_SIZE)]),
        )
        .await?;
        let page: WorkflowRunsPage =
            serde_json::from_value(ok_json(&reply)?).map_err(|_| GitHubError::Unavailable)?;
        if page.workflow_runs.len() > PAGE_SIZE || page.total_count > page.workflow_runs.len() {
            return Err(GitHubError::Unavailable);
        }
        Ok(page.workflow_runs)
    }

    async fn fetch_authoritative_latest_attempt(
        &self,
        listed: &WorkflowRun,
        sha: &str,
    ) -> std::result::Result<WorkflowRun, AuthoritativeAttemptError> {
        let run_path = format!(
            "{}/actions/runs/{}",
            self.settings.repository.path(),
            listed.id
        );
        let run_reply = send(request(Method::GET, self.api, &run_path).token(self.actions_token))
            .await
            .map_err(AuthoritativeAttemptError::Transport)?;
        let current: WorkflowRun = serde_json::from_value(
            ok_json(&run_reply).map_err(AuthoritativeAttemptError::Transport)?,
        )
        .map_err(|_| AuthoritativeAttemptError::Transport(GitHubError::Unavailable))?;

        let repo_full_name = self.repo_full_name();
        if current.id != listed.id
            || current.run_number != listed.run_number
            || !is_canonical_ci_main_push(&current, sha, &repo_full_name)
        {
            return Err(AuthoritativeAttemptError::Rejected(
                SigningVerificationError {
                    code: "macos_signing.ci_provenance_mismatch",
                    source_commit: Some(sha.to_owned()),
                    run_id: Some(listed.id),
                    run_attempt: Some(listed.run_attempt),
                    artifact_id: None,
                    message:
                        "authoritative workflow run metadata disagreed with listed ci.yml main push"
                            .into(),
                },
            ));
        }
        if current.run_attempt == 0 || current.run_attempt < listed.run_attempt {
            return Err(AuthoritativeAttemptError::Rejected(
                SigningVerificationError {
                    code: "macos_signing.ci_stale_attempt",
                    source_commit: Some(sha.to_owned()),
                    run_id: Some(current.id),
                    run_attempt: Some(current.run_attempt),
                    artifact_id: None,
                    message: "workflow run reported invalid or regressed run_attempt".into(),
                },
            ));
        }

        let attempt_path = format!(
            "{}/actions/runs/{}/attempts/{}",
            self.settings.repository.path(),
            current.id,
            current.run_attempt
        );
        let attempt_reply =
            send(request(Method::GET, self.api, &attempt_path).token(self.actions_token))
                .await
                .map_err(AuthoritativeAttemptError::Transport)?;
        let attempt: WorkflowRun = serde_json::from_value(
            ok_json(&attempt_reply).map_err(AuthoritativeAttemptError::Transport)?,
        )
        .map_err(|_| AuthoritativeAttemptError::Transport(GitHubError::Unavailable))?;

        if attempt.id != current.id
            || attempt.run_number != current.run_number
            || attempt.run_attempt != current.run_attempt
            || !is_canonical_ci_main_push(&attempt, sha, &repo_full_name)
        {
            return Err(AuthoritativeAttemptError::Rejected(
                SigningVerificationError {
                    code: "macos_signing.ci_provenance_mismatch",
                    source_commit: Some(sha.to_owned()),
                    run_id: Some(current.id),
                    run_attempt: Some(current.run_attempt),
                    artifact_id: None,
                    message:
                        "workflow run attempt metadata disagreed with authoritative ci.yml main push"
                            .into(),
                },
            ));
        }
        if attempt.status != "completed" || attempt.conclusion.as_deref() != Some("success") {
            return Err(AuthoritativeAttemptError::Rejected(
                SigningVerificationError {
                    code: "macos_signing.ci_run_unsuccessful",
                    source_commit: Some(sha.to_owned()),
                    run_id: Some(attempt.id),
                    run_attempt: Some(attempt.run_attempt),
                    artifact_id: None,
                    message: format!(
                        "latest ci.yml run {} attempt {} is not completed/success (status={:?}, conclusion={:?})",
                        attempt.id, attempt.run_attempt, attempt.status, attempt.conclusion
                    ),
                },
            ));
        }
        Ok(attempt)
    }

    async fn list_attempt_jobs(&self, run_id: i64, run_attempt: u32) -> Result<Vec<WorkflowJob>> {
        let path = format!(
            "{}/actions/runs/{run_id}/attempts/{run_attempt}/jobs",
            self.settings.repository.path()
        );
        let mut all = Vec::new();
        let mut total = None;
        for page in 1..=PAGES {
            let reply = send(
                request(Method::GET, self.api, &path)
                    .token(self.actions_token)
                    .query([("per_page", PAGE_SIZE), ("page", page)]),
            )
            .await?;
            let body: WorkflowJobsPage =
                serde_json::from_value(ok_json(&reply)?).map_err(|_| GitHubError::Unavailable)?;
            if body.jobs.len() > PAGE_SIZE {
                return Err(GitHubError::Unavailable);
            }
            if total.is_some_and(|t| t != body.total_count) {
                return Err(GitHubError::Unavailable);
            }
            total = Some(body.total_count);
            let received = body.jobs.len();
            all.extend(body.jobs);
            if all.len() > body.total_count {
                return Err(GitHubError::Unavailable);
            }
            if all.len() == body.total_count {
                return Ok(all);
            }
            if received == 0 {
                return Err(GitHubError::Unavailable);
            }
        }
        Err(GitHubError::Unavailable)
    }

    async fn list_run_artifacts(&self, run_id: i64) -> Result<Vec<WorkflowArtifact>> {
        let path = format!(
            "{}/actions/runs/{run_id}/artifacts",
            self.settings.repository.path()
        );
        let mut all = Vec::new();
        let mut total = None;
        for page in 1..=PAGES {
            let reply = send(
                request(Method::GET, self.api, &path)
                    .token(self.actions_token)
                    .query([("per_page", PAGE_SIZE), ("page", page)]),
            )
            .await?;
            let body: ArtifactsPage =
                serde_json::from_value(ok_json(&reply)?).map_err(|_| GitHubError::Unavailable)?;
            if body.artifacts.len() > PAGE_SIZE {
                return Err(GitHubError::Unavailable);
            }
            if total.is_some_and(|t| t != body.total_count) {
                return Err(GitHubError::Unavailable);
            }
            total = Some(body.total_count);
            let received = body.artifacts.len();
            all.extend(body.artifacts);
            if all.len() > body.total_count {
                return Err(GitHubError::Unavailable);
            }
            if all.len() == body.total_count {
                return Ok(all);
            }
            if received == 0 {
                return Err(GitHubError::Unavailable);
            }
        }
        Err(GitHubError::Unavailable)
    }

    async fn runs_signing_activity(&self, runs: &[WorkflowRun]) -> Result<HashSet<SigningProduct>> {
        let mut active = HashSet::new();
        for run in runs {
            active.extend(self.run_signing_activity(run.id, run.run_attempt).await?);
            if active.len() == SigningProduct::ALL.len() {
                break;
            }
        }
        Ok(active)
    }

    async fn run_signing_activity(
        &self,
        run_id: i64,
        run_attempt: u32,
    ) -> Result<HashSet<SigningProduct>> {
        let artifacts = self.list_run_artifacts(run_id).await?;
        let jobs = if run_attempt > 0 {
            self.list_attempt_jobs(run_id, run_attempt).await?
        } else {
            Vec::new()
        };
        Ok(SigningProduct::ALL
            .into_iter()
            .filter(|&product| has_product_signing_intent(product, &jobs, &artifacts))
            .collect())
    }
}

enum AuthoritativeAttemptError {
    Transport(GitHubError),
    Rejected(SigningVerificationError),
}

fn is_canonical_ci_main_push(
    run: &WorkflowRun,
    expected_sha: &str,
    expected_repository: &str,
) -> bool {
    if run.id <= 0 || run.run_number <= 0 || run.run_attempt == 0 {
        return false;
    }
    if run.path != SIGNING_WORKFLOW_PATH
        || run.event != "push"
        || run.head_branch.as_deref() != Some(BRANCH)
        || !run.head_sha.eq_ignore_ascii_case(expected_sha)
    {
        return false;
    }
    if run.repository.id <= 0
        || !run
            .repository
            .full_name
            .eq_ignore_ascii_case(expected_repository)
    {
        return false;
    }
    let Some(head_repo) = &run.head_repository else {
        return false;
    };
    head_repo.id == run.repository.id
        && head_repo
            .full_name
            .eq_ignore_ascii_case(expected_repository)
}

fn select_latest_run<'a>(
    runs: &'a [WorkflowRun],
    sha: &str,
) -> std::result::Result<&'a WorkflowRun, SigningVerificationError> {
    let mut best: Option<&WorkflowRun> = None;
    for run in runs {
        best = match best {
            None => Some(run),
            Some(current) => {
                if (run.run_number, run.id) > (current.run_number, current.id) {
                    Some(run)
                } else {
                    Some(current)
                }
            }
        };
    }
    let latest = best.ok_or_else(|| SigningVerificationError {
        code: "macos_signing.ci_run_missing",
        source_commit: Some(sha.to_owned()),
        run_id: None,
        run_attempt: None,
        artifact_id: None,
        message: "no canonical ci.yml main push run found for commit".into(),
    })?;

    // Reject if another run on the same commit has a strictly newer timestamp despite a lower
    // run_number/id (ambiguous ordering).
    if runs
        .iter()
        .any(|other| other.id != latest.id && other.created_at > latest.created_at)
    {
        return Err(SigningVerificationError {
            code: "macos_signing.ci_run_ambiguous",
            source_commit: Some(sha.to_owned()),
            run_id: Some(latest.id),
            run_attempt: Some(latest.run_attempt),
            artifact_id: None,
            message:
                "multiple ci.yml main push runs have inconsistent ordering; refusing ambiguity"
                    .into(),
        });
    }
    if latest.status != "completed" || latest.conclusion.as_deref() != Some("success") {
        return Err(SigningVerificationError {
            code: "macos_signing.ci_run_unsuccessful",
            source_commit: Some(sha.to_owned()),
            run_id: Some(latest.id),
            run_attempt: Some(latest.run_attempt),
            artifact_id: None,
            message: format!(
                "latest ci.yml main push run {} attempt {} is not completed/success (status={:?}, conclusion={:?})",
                latest.id, latest.run_attempt, latest.status, latest.conclusion
            ),
        });
    }
    Ok(latest)
}

fn has_product_signing_intent(
    product: SigningProduct,
    jobs: &[WorkflowJob],
    artifacts: &[WorkflowArtifact],
) -> bool {
    let contract = product.contract();
    let verified_prefix = format!("{}-", contract.verified_artifact_prefix);
    let stage_prefix = contract
        .stage_artifact_prefix
        .map(|prefix| format!("{prefix}-"));
    if artifacts.iter().any(|artifact| {
        artifact.name == contract.verified_artifact_prefix
            || artifact.name.starts_with(&verified_prefix)
            || stage_prefix
                .as_deref()
                .is_some_and(|prefix| artifact.name.starts_with(prefix))
    }) {
        return true;
    }
    jobs.iter().any(|job| {
        (job.name == contract.attest_job
            || job.name == contract.verify_job
            || (contract.build_job_implies_signing_intent && job.name == contract.build_job))
            && !(job.status == "completed" && job.conclusion.as_deref() == Some("skipped"))
    })
}

fn verify_product_in_run(
    product: SigningProduct,
    run: &WorkflowRun,
    sha: &str,
    required_check_passed: bool,
    jobs: &[WorkflowJob],
    artifacts: &[WorkflowArtifact],
    now: DateTime<Utc>,
) -> ProductDiscovery {
    let contract = product.contract();
    let reject = |code: &'static str, artifact_id: Option<i64>, message: String| {
        ProductDiscovery::Rejected(SigningVerificationError {
            code,
            source_commit: Some(sha.to_owned()),
            run_id: Some(run.id),
            run_attempt: Some(run.run_attempt),
            artifact_id,
            message,
        })
    };

    // Recognize a completed `Verify Commander unsigned provenance` job whose
    // `Record unpinned Commander bootstrap readiness` step succeeded with Authorize/Upload/Confirm
    // skipped and zero verified Commander artifacts as cleanly non-eligible (`None`). Returning
    // `ProductDiscovery::None` here still sets `commander = Some(ProductDiscovery::None)` in the
    // caller so older commits are NEVER scanned or signed as a fallback!
    if product == SigningProduct::Commander
        && required_check_passed
        && is_clean_unpinned_commander_bootstrap(run, sha, jobs, artifacts)
    {
        return ProductDiscovery::None;
    }

    if !run
        .repository
        .full_name
        .eq_ignore_ascii_case(contract.repository)
    {
        return reject(
            "macos_signing.ci_provenance_mismatch",
            None,
            format!(
                "workflow run repository {:?} does not match approved repository {:?} for {}",
                run.repository.full_name, contract.repository, contract.id
            ),
        );
    }

    if !required_check_passed {
        return reject(
            "macos_signing.ci_checks_unverified",
            None,
            format!(
                "GitHub Actions check run {:?} did not pass cleanly on commit {sha}",
                REQUIRED_CHECKS_JOB_NAME
            ),
        );
    }

    let checks_verdict = match verify_unique_job(
        jobs,
        run,
        sha,
        CHECKS_VERDICT_JOB_NAME,
        RunnerPolicy::Hosted(HOSTED_LINUX_LABELS),
        &[],
    ) {
        Ok(job) => job,
        Err(err) => return ProductDiscovery::Rejected(err),
    };
    let required_checks = match verify_unique_job(
        jobs,
        run,
        sha,
        REQUIRED_CHECKS_JOB_NAME,
        RunnerPolicy::Hosted(HOSTED_LINUX_LABELS),
        &[],
    ) {
        Ok(job) => job,
        Err(err) => return ProductDiscovery::Rejected(err),
    };
    let build_job = match verify_unique_job(
        jobs,
        run,
        sha,
        contract.build_job,
        RunnerPolicy::MacOsBuild,
        &[],
    ) {
        Ok(job) => job,
        Err(err) => return ProductDiscovery::Rejected(err),
    };
    let attest_job = match verify_unique_job(
        jobs,
        run,
        sha,
        contract.attest_job,
        RunnerPolicy::Hosted(HOSTED_LINUX_LABELS),
        &[],
    ) {
        Ok(job) => job,
        Err(err) => return ProductDiscovery::Rejected(err),
    };
    let verify_job = match verify_unique_job(
        jobs,
        run,
        sha,
        contract.verify_job,
        RunnerPolicy::Hosted(HOSTED_LINUX_LABELS),
        contract.verify_steps,
    ) {
        Ok(job) => job,
        Err(err) => return ProductDiscovery::Rejected(err),
    };

    // For pinned Commander builds, refuse if the mutually exclusive unpinned-bootstrap step also
    // ran/succeeded in the same verify job.
    if product == SigningProduct::Commander
        && jobs.iter().any(|job| {
            job.name == contract.verify_job
                && job.steps.iter().any(|step| {
                    step.name == COMMANDER_UNPINNED_BOOTSTRAP_STEP_NAME
                        && !(step.status == "completed"
                            && step.conclusion.as_deref() == Some("skipped"))
                })
        })
    {
        return reject(
            "macos_signing.ci_verify_step_ambiguous",
            None,
            format!(
                "mutually exclusive step {:?} was not skipped on authorized Commander run {} attempt {}",
                COMMANDER_UNPINNED_BOOTSTRAP_STEP_NAME, run.id, run.run_attempt
            ),
        );
    }

    // Enforce exact causal DAG ordering within the same run/attempt matching
    // `.github/workflows/ci.yml`:
    // - AgentStation & Commander (built inside `apple-signing-inputs.yml` after `verdict`):
    //   Checks verdict -> build_job -> attest_job -> verify_job -> Required checks.
    // - DarwinTechnician (`Build orbit-agent for macOS` runs in parallel with `Checks verdict`
    //   via `needs: [plan]`, and `apple-signing-inputs` runs `attest_job` only after BOTH
    //   `Checks verdict` and `build_job` succeed):
    //   {Checks verdict, build_job} -> attest_job -> verify_job -> Required checks.
    if contract.build_after_checks_verdict {
        if build_job.started_at < checks_verdict.completed_at {
            return reject(
                "macos_signing.ci_job_order_invalid",
                None,
                format!(
                    "producer job {:?} started before {:?} completed",
                    contract.build_job, CHECKS_VERDICT_JOB_NAME
                ),
            );
        }
    } else if attest_job.started_at < checks_verdict.completed_at {
        return reject(
            "macos_signing.ci_job_order_invalid",
            None,
            format!(
                "attestation job {:?} started before {:?} completed",
                contract.attest_job, CHECKS_VERDICT_JOB_NAME
            ),
        );
    }
    if attest_job.started_at < build_job.completed_at {
        return reject(
            "macos_signing.ci_job_order_invalid",
            None,
            format!(
                "attestation job {:?} started before producer job {:?} completed",
                contract.attest_job, contract.build_job
            ),
        );
    }
    if verify_job.started_at < attest_job.completed_at {
        return reject(
            "macos_signing.ci_job_order_invalid",
            None,
            format!(
                "verification job {:?} started before attestation job {:?} completed",
                contract.verify_job, contract.attest_job
            ),
        );
    }
    if required_checks.completed_at < verify_job.completed_at {
        return reject(
            "macos_signing.ci_job_order_invalid",
            None,
            format!(
                "gate job {:?} completed before verification job {:?} finished",
                REQUIRED_CHECKS_JOB_NAME, contract.verify_job
            ),
        );
    }

    // Consume ONLY the final verified artifact `apple-signing-verified-<target>-<run_id>-<run_attempt>`.
    // Never fall back to staging artifacts or artifacts from another run/attempt.
    let expected_artifact_name = contract.verified_artifact_name(run.id, run.run_attempt);
    let matching_artifacts: Vec<&WorkflowArtifact> = artifacts
        .iter()
        .filter(|artifact| artifact.name == expected_artifact_name)
        .collect();
    let artifact = match matching_artifacts.as_slice() {
        [] => {
            return reject(
                "macos_signing.ci_artifact_missing",
                None,
                format!(
                    "expected verified signing artifact {expected_artifact_name:?} missing from ci.yml run {} attempt {}",
                    run.id, run.run_attempt
                ),
            );
        }
        [single] => *single,
        _ => {
            return reject(
                "macos_signing.ci_artifact_ambiguous",
                None,
                format!(
                    "{} artifacts named {expected_artifact_name:?} exist in ci.yml run {}; refusing ambiguity",
                    matching_artifacts.len(),
                    run.id
                ),
            );
        }
    };

    if artifact.id <= 0 {
        return reject(
            "macos_signing.ci_artifact_invalid",
            Some(artifact.id),
            "signing artifact has non-positive GitHub artifact ID".into(),
        );
    }
    if artifact.expired || artifact.expires_at.is_some_and(|expires| expires <= now) {
        return reject(
            "macos_signing.ci_artifact_expired",
            Some(artifact.id),
            format!(
                "signing artifact {} ({:?}) is expired",
                artifact.id, artifact.name
            ),
        );
    }
    if artifact.size_in_bytes == 0 || artifact.size_in_bytes > contract.max_outer_zip_bytes {
        return reject(
            "macos_signing.archive_invalid",
            Some(artifact.id),
            format!(
                "signing artifact {} size {} is outside 1..={}",
                artifact.id, artifact.size_in_bytes, contract.max_outer_zip_bytes
            ),
        );
    }

    let Some(artifact_digest_sha256) = artifact
        .digest
        .as_deref()
        .and_then(|raw| raw.strip_prefix("sha256:"))
        .and_then(Sha256Hex::parse)
    else {
        return reject(
            "macos_signing.ci_artifact_digest_missing",
            Some(artifact.id),
            format!(
                "signing artifact {} ({:?}) lacks a valid immutable sha256 digest",
                artifact.id, artifact.name
            ),
        );
    };

    let Some(wr) = &artifact.workflow_run else {
        return reject(
            "macos_signing.ci_artifact_provenance_mismatch",
            Some(artifact.id),
            "signing artifact metadata omitted workflow_run binding".into(),
        );
    };
    if wr.id != run.id
        || wr.repository_id != run.repository.id
        || wr.head_repository_id != run.repository.id
        || wr.head_branch.as_deref() != Some(BRANCH)
        || !wr.head_sha.eq_ignore_ascii_case(sha)
    {
        return reject(
            "macos_signing.ci_artifact_provenance_mismatch",
            Some(artifact.id),
            "signing artifact workflow_run binding does not match verified ci.yml main push".into(),
        );
    }

    // Final verified artifacts are uploaded ONLY by the isolated `verify_job` AFTER
    // `gh attestation verify` succeeds, so timestamps must lie strictly within
    // `[verify_job.started_at, verify_job.completed_at]` (blocks pre-verify spoof & post-verify
    // substitution).
    if artifact.created_at < verify_job.started_at
        || artifact.updated_at < artifact.created_at
        || artifact.created_at > verify_job.completed_at
        || artifact.updated_at > verify_job.completed_at
    {
        return reject(
            "macos_signing.ci_post_verify_substitution",
            Some(artifact.id),
            format!(
                "verified signing artifact {} timestamps ({} .. {}) fall outside verification job window ({} .. {})",
                artifact.id,
                artifact.created_at,
                artifact.updated_at,
                verify_job.started_at,
                verify_job.completed_at
            ),
        );
    }

    ProductDiscovery::Candidate(VerifiedCiSigningInput {
        product,
        repository: contract.repository.to_owned(),
        repository_id: run.repository.id,
        source_commit: sha.to_owned(),
        workflow_path: SIGNING_WORKFLOW_PATH.to_owned(),
        run_id: run.id,
        run_number: run.run_number,
        run_attempt: run.run_attempt,
        producer_job_id: build_job.id,
        producer_job_name: contract.build_job.to_owned(),
        attest_job_id: attest_job.id,
        attest_job_name: contract.attest_job.to_owned(),
        verify_job_id: verify_job.id,
        verify_job_name: contract.verify_job.to_owned(),
        checks_verdict_job_id: checks_verdict.id,
        required_checks_job_id: required_checks.id,
        artifact_id: artifact.id,
        artifact_name: artifact.name.clone(),
        artifact_size_bytes: artifact.size_in_bytes,
        artifact_digest_sha256,
        artifact_created_at: artifact.created_at,
        artifact_updated_at: artifact.updated_at,
    })
}

struct VerifiedJobTiming {
    id: i64,
    started_at: DateTime<Utc>,
    completed_at: DateTime<Utc>,
}

fn verify_unique_job(
    jobs: &[WorkflowJob],
    run: &WorkflowRun,
    sha: &str,
    expected_name: &str,
    runner_policy: RunnerPolicy,
    required_steps: &[&str],
) -> std::result::Result<VerifiedJobTiming, SigningVerificationError> {
    let err = |code: &'static str, message: String| SigningVerificationError {
        code,
        source_commit: Some(sha.to_owned()),
        run_id: Some(run.id),
        run_attempt: Some(run.run_attempt),
        artifact_id: None,
        message,
    };

    let matches: Vec<&WorkflowJob> = jobs
        .iter()
        .filter(|job| job.name == expected_name)
        .collect();
    let job = match matches.as_slice() {
        [] => {
            return Err(err(
                "macos_signing.ci_job_missing",
                format!(
                    "required job {expected_name:?} missing from ci.yml run {} attempt {}",
                    run.id, run.run_attempt
                ),
            ));
        }
        [single] => *single,
        _ => {
            return Err(err(
                "macos_signing.ci_job_ambiguous",
                format!(
                    "{} jobs matched required name {expected_name:?} in run {} attempt {}",
                    matches.len(),
                    run.id,
                    run.run_attempt
                ),
            ));
        }
    };

    if job.id <= 0
        || job.run_id != run.id
        || job.run_attempt != run.run_attempt
        || !job.head_sha.eq_ignore_ascii_case(sha)
    {
        return Err(err(
            "macos_signing.ci_job_provenance_mismatch",
            format!(
                "job {expected_name:?} metadata disagrees with run {} attempt {} commit {sha}",
                run.id, run.run_attempt
            ),
        ));
    }
    if job.status != "completed" || job.conclusion.as_deref() != Some("success") {
        return Err(err(
            "macos_signing.ci_job_unsuccessful",
            format!(
                "required job {expected_name:?} did not succeed (status={:?}, conclusion={:?})",
                job.status, job.conclusion
            ),
        ));
    }
    let (Some(started_at), Some(completed_at)) = (job.started_at, job.completed_at) else {
        return Err(err(
            "macos_signing.ci_job_timestamps_missing",
            format!("required job {expected_name:?} omitted started_at or completed_at"),
        ));
    };
    if completed_at < started_at {
        return Err(err(
            "macos_signing.ci_job_order_invalid",
            format!("required job {expected_name:?} completed_at precedes started_at"),
        ));
    }
    if !is_trusted_runner(job, runner_policy) {
        return Err(err(
            "macos_signing.ci_runner_untrusted",
            format!(
                "required job {expected_name:?} did not run on an approved runner (labels={:?}, group={:?})",
                job.labels, job.runner_group_name
            ),
        ));
    }

    let mut prev_step_idx: Option<usize> = None;
    for &step_name in required_steps {
        let matched_steps: Vec<(usize, &WorkflowStep)> = job
            .steps
            .iter()
            .enumerate()
            .filter(|(_, step)| step.name == step_name)
            .collect();
        match matched_steps.as_slice() {
            [(idx, step)]
                if step.status == "completed" && step.conclusion.as_deref() == Some("success") =>
            {
                if prev_step_idx.is_some_and(|prev| *idx <= prev) {
                    return Err(err(
                        "macos_signing.ci_verify_step_order_invalid",
                        format!(
                            "required verification step {step_name:?} appeared out of order in job {expected_name:?}"
                        ),
                    ));
                }
                prev_step_idx = Some(*idx);
            }
            [] => {
                return Err(err(
                    "macos_signing.ci_verify_step_missing",
                    format!(
                        "required verification step {step_name:?} missing from job {expected_name:?}"
                    ),
                ));
            }
            [_] => {
                return Err(err(
                    "macos_signing.ci_verify_step_unsuccessful",
                    format!(
                        "required verification step {step_name:?} in job {expected_name:?} did not succeed"
                    ),
                ));
            }
            _ => {
                return Err(err(
                    "macos_signing.ci_verify_step_ambiguous",
                    format!("duplicate verification step {step_name:?} in job {expected_name:?}"),
                ));
            }
        }
    }

    Ok(VerifiedJobTiming {
        id: job.id,
        started_at,
        completed_at,
    })
}

/// Returns `true` ONLY when `Verify Commander unsigned provenance` completed cleanly on a hosted
/// runner for an `unpinned-bootstrap` build:
/// - `Verify Commander provenance and bundle` succeeded uniquely,
/// - `Record unpinned Commander bootstrap readiness` succeeded uniquely,
/// - `Authorize pinned Commander signing input`, `Upload verified Commander signing input`, and
///   `Confirm verified Commander artifact record` were ALL uniquely `completed`/`skipped`, and
/// - zero verified Commander artifacts (`apple-signing-verified-commander-darwin-arm64*`) exist
///   on the run.
fn is_clean_unpinned_commander_bootstrap(
    run: &WorkflowRun,
    sha: &str,
    jobs: &[WorkflowJob],
    artifacts: &[WorkflowArtifact],
) -> bool {
    let verified_prefix = format!("{}-", COMMANDER_CONTRACT.verified_artifact_prefix);
    if artifacts.iter().any(|artifact| {
        artifact.name == COMMANDER_CONTRACT.verified_artifact_prefix
            || artifact.name.starts_with(&verified_prefix)
    }) {
        return false;
    }

    let matches: Vec<&WorkflowJob> = jobs
        .iter()
        .filter(|job| job.name == COMMANDER_CONTRACT.verify_job)
        .collect();
    let [job] = matches.as_slice() else {
        return false;
    };
    if job.id <= 0
        || job.run_id != run.id
        || job.run_attempt != run.run_attempt
        || !job.head_sha.eq_ignore_ascii_case(sha)
        || job.status != "completed"
        || job.conclusion.as_deref() != Some("success")
        || !is_trusted_hosted_runner(job, HOSTED_LINUX_LABELS)
    {
        return false;
    }

    let unique_step_with_conclusion = |name: &str, want: &str| -> Option<usize> {
        let found: Vec<(usize, &WorkflowStep)> = job
            .steps
            .iter()
            .enumerate()
            .filter(|(_, step)| step.name == name)
            .collect();
        match found.as_slice() {
            [(idx, step)]
                if step.status == "completed" && step.conclusion.as_deref() == Some(want) =>
            {
                Some(*idx)
            }
            _ => None,
        }
    };

    let Some(verify_idx) =
        unique_step_with_conclusion("Verify Commander provenance and bundle", "success")
    else {
        return false;
    };
    let Some(record_idx) =
        unique_step_with_conclusion(COMMANDER_UNPINNED_BOOTSTRAP_STEP_NAME, "success")
    else {
        return false;
    };
    if record_idx <= verify_idx {
        return false;
    }

    unique_step_with_conclusion(COMMANDER_AUTHORIZE_STEP_NAME, "skipped").is_some()
        && unique_step_with_conclusion("Upload verified Commander signing input", "skipped")
            .is_some()
        && unique_step_with_conclusion("Confirm verified Commander artifact record", "skipped")
            .is_some()
}

fn is_trusted_runner(job: &WorkflowJob, policy: RunnerPolicy) -> bool {
    match policy {
        RunnerPolicy::Hosted(allowed_labels) => is_trusted_hosted_runner(job, allowed_labels),
        RunnerPolicy::MacOsBuild => {
            is_trusted_hosted_runner(job, HOSTED_MACOS_LABELS)
                || is_trusted_self_hosted_macos_build_runner(job)
        }
    }
}

fn is_trusted_self_hosted_macos_build_runner(job: &WorkflowJob) -> bool {
    let [label] = job.labels.as_slice() else {
        return false;
    };
    SELF_HOSTED_MACOS_BUILD_LABELS.contains(&label.as_str())
        && job.runner_group_name.as_deref() == Some("Default")
}

fn is_trusted_hosted_runner(job: &WorkflowJob, allowed_labels: &[&str]) -> bool {
    if job.labels.is_empty() {
        return false;
    }
    if job
        .labels
        .iter()
        .any(|label| !allowed_labels.contains(&label.as_str()))
    {
        return false;
    }
    if let Some(group) = job.runner_group_name.as_deref()
        && !group.eq_ignore_ascii_case("GitHub Actions")
    {
        return false;
    }
    true
}

async fn download_artifact_zip_with_token(
    api: &str,
    repo_path: &str,
    actions_token: &str,
    candidate: &VerifiedCiSigningInput,
    directory: &Path,
) -> std::result::Result<DownloadedArtifactZip, ArtifactDownloadError> {
    // Hardened client refuses automatic redirects so the `actions: read` bearer token never leaves
    // GitHub's REST API host.
    let client = orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(30))
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|_| ArtifactDownloadError::Unavailable("build hardened HTTP client".into()))?;

    let url = format!(
        "{}{}/actions/artifacts/{}/zip",
        api.trim_end_matches('/'),
        repo_path,
        candidate.artifact_id
    );
    let initial = client
        .request(Method::GET, url)
        .header(header::ACCEPT, "application/vnd.github+json")
        .header(header::USER_AGENT, "orbit-gateway")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .bearer_auth(actions_token)
        .send()
        .await
        .map_err(|_| {
            ArtifactDownloadError::Unavailable("request GitHub artifact download".into())
        })?;

    let mut response = follow_artifact_redirect(&client, initial).await?;
    let max_bytes = candidate
        .artifact_size_bytes
        .min(candidate.product.contract().max_outer_zip_bytes);

    if let Some(declared_len) = response.content_length()
        && (declared_len == 0 || declared_len != candidate.artifact_size_bytes)
    {
        return Err(ArtifactDownloadError::Integrity {
            code: "macos_signing.input_mismatch",
            message: format!(
                "artifact download Content-Length {declared_len} does not match expected {} bytes",
                candidate.artifact_size_bytes
            ),
        });
    }

    let file = tempfile::NamedTempFile::new_in(directory).map_err(|err| {
        ArtifactDownloadError::Unavailable(format!("create private artifact temp file: {err}"))
    })?;
    let mut out = tokio::fs::File::from_std(file.reopen().map_err(|err| {
        ArtifactDownloadError::Unavailable(format!("reopen private artifact temp file: {err}"))
    })?);

    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ArtifactDownloadError::Unavailable("stream GitHub artifact ZIP".into()))?
    {
        written = written.saturating_add(chunk.len() as u64);
        if written > max_bytes {
            return Err(ArtifactDownloadError::Integrity {
                code: "macos_signing.archive_invalid",
                message: format!("downloaded artifact ZIP exceeded bound of {max_bytes} bytes"),
            });
        }
        hasher.update(&chunk);
        out.write_all(&chunk).await.map_err(|err| {
            ArtifactDownloadError::Unavailable(format!("write downloaded artifact ZIP: {err}"))
        })?;
    }
    out.flush().await.map_err(|err| {
        ArtifactDownloadError::Unavailable(format!("flush downloaded artifact ZIP: {err}"))
    })?;
    drop(out);

    if written == 0 || written != candidate.artifact_size_bytes {
        return Err(ArtifactDownloadError::Integrity {
            code: "macos_signing.input_mismatch",
            message: format!(
                "downloaded artifact ZIP length {written} did not match expected {} bytes",
                candidate.artifact_size_bytes
            ),
        });
    }

    let actual_hex = HEXLOWER.encode(&hasher.finalize());
    if !constant_time_eq(
        actual_hex.as_bytes(),
        candidate.artifact_digest_sha256.as_str().as_bytes(),
    ) {
        return Err(ArtifactDownloadError::Integrity {
            code: "macos_signing.input_mismatch",
            message: format!(
                "downloaded artifact ZIP SHA-256 {actual_hex} did not match GitHub digest {}",
                candidate.artifact_digest_sha256
            ),
        });
    }
    let sha256 = Sha256Hex::parse(&actual_hex).ok_or_else(|| ArtifactDownloadError::Integrity {
        code: "macos_signing.input_mismatch",
        message: "computed artifact SHA-256 was invalid".into(),
    })?;

    Ok(DownloadedArtifactZip {
        file,
        bytes: written,
        sha256,
    })
}

async fn follow_artifact_redirect(
    client: &Client,
    response: Response,
) -> std::result::Result<Response, ArtifactDownloadError> {
    let response = if matches!(
        response.status(),
        StatusCode::FOUND | StatusCode::TEMPORARY_REDIRECT
    ) {
        let request = artifact_storage_request(client, response.headers()).ok_or_else(|| {
            ArtifactDownloadError::Integrity {
                code: "macos_signing.ci_redirect_refused",
                message: "GitHub artifact download redirect was not a safe HTTPS storage URL"
                    .into(),
            }
        })?;
        request.send().await.map_err(|_| {
            ArtifactDownloadError::Unavailable("download artifact from signed storage URL".into())
        })?
    } else if response.status().is_redirection() {
        return Err(ArtifactDownloadError::Integrity {
            code: "macos_signing.ci_redirect_refused",
            message: format!(
                "unexpected redirect status {} from GitHub artifact download",
                response.status().as_u16()
            ),
        });
    } else {
        response
    };

    if response.status() == StatusCode::OK {
        Ok(response)
    } else if response.status().is_redirection() {
        Err(ArtifactDownloadError::Integrity {
            code: "macos_signing.ci_redirect_refused",
            message: "refusing chained redirect on GitHub artifact storage download".into(),
        })
    } else {
        Err(ArtifactDownloadError::Unavailable(format!(
            "GitHub artifact download returned HTTP {}",
            response.status().as_u16()
        )))
    }
}

/// Builds a fresh unauthenticated HTTPS-only storage request from a GitHub artifact redirect
/// `Location` header. Never copies the `Authorization` header.
fn artifact_storage_request(
    client: &Client,
    headers: &header::HeaderMap,
) -> Option<reqwest::RequestBuilder> {
    let destination = Url::parse(headers.get(header::LOCATION)?.to_str().ok()?).ok()?;
    if destination.scheme() != "https"
        || !destination.username().is_empty()
        || destination.password().is_some()
        || destination.host_str().is_none()
    {
        return None;
    }
    Some(client.get(destination))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, extract::Query, routing::get};
    use chrono::TimeDelta;
    use serde_json::{Value, json};

    const COMMIT_A: &str = "1111111111111111111111111111111111111111";
    const COMMIT_B: &str = "2222222222222222222222222222222222222222";
    const SIDE_COMMIT: &str = "3333333333333333333333333333333333333333";
    const REPO_ID: i64 = 1_486_801_149;

    fn sample_digest(byte: u8) -> String {
        format!("sha256:{}", format!("{byte:02x}").repeat(32))
    }

    fn base_time() -> DateTime<Utc> {
        Utc::now() - TimeDelta::minutes(10)
    }

    fn make_run(id: i64, run_number: i64, attempt: u32, sha: &str) -> Value {
        json!({
            "id": id,
            "run_number": run_number,
            "run_attempt": attempt,
            "path": SIGNING_WORKFLOW_PATH,
            "event": "push",
            "head_branch": "main",
            "head_sha": sha,
            "status": "completed",
            "conclusion": "success",
            "created_at": base_time().to_rfc3339(),
            "repository": {"id": REPO_ID, "full_name": "hardimpactdev/orbit"},
            "head_repository": {"id": REPO_ID, "full_name": "hardimpactdev/orbit"}
        })
    }

    #[expect(clippy::too_many_arguments, reason = "test fixture builder")]
    fn make_job(
        id: i64,
        run_id: i64,
        attempt: u32,
        sha: &str,
        name: &str,
        label: &str,
        start_secs: i64,
        end_secs: i64,
        steps: &[&str],
    ) -> Value {
        let t0 = base_time();
        let step_rows: Vec<Value> = steps
            .iter()
            .map(|step| {
                json!({
                    "name": step,
                    "status": "completed",
                    "conclusion": "success"
                })
            })
            .collect();
        json!({
            "id": id,
            "run_id": run_id,
            "run_attempt": attempt,
            "head_sha": sha,
            "name": name,
            "status": "completed",
            "conclusion": "success",
            "started_at": (t0 + TimeDelta::seconds(start_secs)).to_rfc3339(),
            "completed_at": (t0 + TimeDelta::seconds(end_secs)).to_rfc3339(),
            "labels": [label],
            "runner_group_name": "GitHub Actions",
            "steps": step_rows
        })
    }

    #[expect(clippy::too_many_arguments, reason = "test fixture builder")]
    fn make_artifact(
        id: i64,
        run_id: i64,
        sha: &str,
        name: &str,
        size: u64,
        digest: &str,
        created_secs: i64,
        updated_secs: i64,
    ) -> Value {
        let t0 = base_time();
        json!({
            "id": id,
            "name": name,
            "size_in_bytes": size,
            "expired": false,
            "digest": digest,
            "created_at": (t0 + TimeDelta::seconds(created_secs)).to_rfc3339(),
            "updated_at": (t0 + TimeDelta::seconds(updated_secs)).to_rfc3339(),
            "expires_at": (Utc::now() + TimeDelta::days(7)).to_rfc3339(),
            "workflow_run": {
                "id": run_id,
                "repository_id": REPO_ID,
                "head_repository_id": REPO_ID,
                "head_branch": "main",
                "head_sha": sha
            }
        })
    }

    #[laravel::test(app = crate::app::testing)]
    async fn redirect_request_is_https_only_and_strips_authorization(_app: laravel::Application) {
        #[expect(clippy::disallowed_methods, reason = "unit test request builder")]
        let client = Client::new();
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            header::HeaderValue::from_static("Bearer ghs_actions_secret"),
        );
        headers.insert(
            header::LOCATION,
            header::HeaderValue::from_static(
                "https://pipelinesghubeus26.actions.githubusercontent.com/artifact.zip?sig=abc",
            ),
        );
        let req = artifact_storage_request(&client, &headers)
            .expect("valid https redirect")
            .build()
            .expect("build request");
        assert!(!req.headers().contains_key(header::AUTHORIZATION));

        for bad in [
            "http://storage.example/artifact.zip",
            "https://user:pass@storage.example/artifact.zip",
            "file:///etc/passwd",
        ] {
            headers.insert(
                header::LOCATION,
                header::HeaderValue::from_str(bad).unwrap(),
            );
            assert!(
                artifact_storage_request(&client, &headers).is_none(),
                "must refuse unsafe redirect {bad}"
            );
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn discovers_verified_station_and_technician_candidates_and_rejects_defects(
        _app: laravel::Application,
    ) {
        let run_id = 5001;
        let run = make_run(run_id, 42, 1, COMMIT_A);
        let jobs = vec![
            make_job(
                10,
                run_id,
                1,
                COMMIT_A,
                CHECKS_VERDICT_JOB_NAME,
                "ubuntu-24.04",
                0,
                10,
                &[],
            ),
            make_job(
                11,
                run_id,
                1,
                COMMIT_A,
                AGENT_STATION_CONTRACT.build_job,
                "xcode-27",
                10,
                30,
                &[],
            ),
            make_job(
                12,
                run_id,
                1,
                COMMIT_A,
                AGENT_STATION_CONTRACT.attest_job,
                "ubuntu-24.04",
                30,
                40,
                &[],
            ),
            make_job(
                13,
                run_id,
                1,
                COMMIT_A,
                AGENT_STATION_CONTRACT.verify_job,
                "ubuntu-24.04",
                40,
                50,
                AGENT_STATION_CONTRACT.verify_steps,
            ),
            make_job(
                21,
                run_id,
                1,
                COMMIT_A,
                DARWIN_TECHNICIAN_CONTRACT.build_job,
                "xcode-27",
                10,
                35,
                &[],
            ),
            make_job(
                22,
                run_id,
                1,
                COMMIT_A,
                DARWIN_TECHNICIAN_CONTRACT.attest_job,
                "ubuntu-24.04",
                35,
                45,
                &[],
            ),
            make_job(
                23,
                run_id,
                1,
                COMMIT_A,
                DARWIN_TECHNICIAN_CONTRACT.verify_job,
                "ubuntu-24.04",
                45,
                55,
                DARWIN_TECHNICIAN_CONTRACT.verify_steps,
            ),
            make_job(
                99,
                run_id,
                1,
                COMMIT_A,
                REQUIRED_CHECKS_JOB_NAME,
                "ubuntu-24.04",
                55,
                60,
                &[],
            ),
        ];
        let artifacts = vec![
            // Staging artifacts must be ignored in favor of the verified artifact.
            make_artifact(
                801,
                run_id,
                COMMIT_A,
                "apple-signing-stage-station-darwin-arm64-5001-1",
                4096,
                &sample_digest(0x11),
                29,
                29,
            ),
            make_artifact(
                802,
                run_id,
                COMMIT_A,
                "release-orbit-agent-darwin-arm64",
                2048,
                &sample_digest(0x22),
                34,
                34,
            ),
            make_artifact(
                901,
                run_id,
                COMMIT_A,
                &AGENT_STATION_CONTRACT.verified_artifact_name(run_id, 1),
                4096,
                &sample_digest(0xaa),
                45,
                46,
            ),
            make_artifact(
                902,
                run_id,
                COMMIT_A,
                &DARWIN_TECHNICIAN_CONTRACT.verified_artifact_name(run_id, 1),
                2048,
                &sample_digest(0xbb),
                50,
                51,
            ),
        ];

        let run_clone = run.clone();
        let jobs_clone = jobs.clone();
        let artifacts_clone = artifacts.clone();
        let routes = Router::new()
            .route(
                "/repos/hardimpactdev/orbit/commits",
                get(async || {
                    Json(json!([
                        {"sha": COMMIT_A, "parents": [{"sha": COMMIT_B}, {"sha": SIDE_COMMIT}]},
                        {"sha": SIDE_COMMIT, "parents": [{"sha": COMMIT_B}]},
                        {"sha": COMMIT_B, "parents": []}
                    ]))
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/workflows/ci.yml/runs",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let run_val = run_clone.clone();
                    async move {
                        if let Some(sha) = q.get("head_sha")
                            && sha != COMMIT_A
                        {
                            return Json(json!({"total_count": 0, "workflow_runs": []}));
                        }
                        Json(json!({"total_count": 1, "workflow_runs": [run_val]}))
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/5001",
                get({
                    let run_val = run.clone();
                    move || async move { Json(run_val.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/5001/attempts/1",
                get({
                    let run_val = run.clone();
                    move || async move { Json(run_val.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/5001/attempts/1/jobs",
                get(move || {
                    let jobs_val = jobs_clone.clone();
                    async move { Json(json!({"total_count": jobs_val.len(), "jobs": jobs_val})) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/5001/artifacts",
                get(move || {
                    let artifacts_val = artifacts_clone.clone();
                    async move {
                        Json(
                            json!({"total_count": artifacts_val.len(), "artifacts": artifacts_val}),
                        )
                    }
                }),
            )
            .route(
                &format!("/repos/hardimpactdev/orbit/commits/{COMMIT_A}/check-runs"),
                get(async || {
                    Json(json!({
                        "total_count": 1,
                        "check_runs": [{
                            "name": REQUIRED_CHECKS_JOB_NAME,
                            "app": {"slug": "github-actions"},
                            "head_sha": COMMIT_A,
                            "status": "completed",
                            "conclusion": "success"
                        }]
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });

        let settings = Settings::new(APPROVED_REPOSITORY, REQUIRED_CHECKS_JOB_NAME.into()).unwrap();
        let source = SigningSource {
            settings: &settings,
            api: &api,
            contents_checks_token: "cc-token",
            actions_token: "actions-token",
        };
        let inspection = source
            .inspect(&SigningSettledWatermarks::default(), Utc::now())
            .await
            .unwrap();
        assert_eq!(inspection.branch_head, COMMIT_A);
        let ProductDiscovery::Candidate(station) = inspection.agent_station else {
            panic!("expected station candidate: {:?}", inspection.agent_station);
        };
        assert_eq!(station.artifact_id, 901);
        assert_eq!(
            station.artifact_name,
            "apple-signing-verified-station-darwin-arm64-5001-1"
        );
        let ProductDiscovery::Candidate(tech) = inspection.darwin_technician else {
            panic!(
                "expected technician candidate: {:?}",
                inspection.darwin_technician
            );
        };
        assert_eq!(tech.artifact_id, 902);
        assert_eq!(
            tech.artifact_name,
            "apple-signing-verified-technician-darwin-arm64-5001-1"
        );

        let parsed_run: WorkflowRun = serde_json::from_value(run.clone()).unwrap();
        let parsed_jobs: Vec<WorkflowJob> = serde_json::from_value(json!(jobs)).unwrap();
        let parsed_artifacts: Vec<WorkflowArtifact> =
            serde_json::from_value(json!(artifacts)).unwrap();

        // Negative: post-verify artifact substitution must be rejected.
        let mut post_verify = parsed_artifacts.clone();
        post_verify[2].updated_at = base_time() + TimeDelta::seconds(51);
        let res = verify_product_in_run(
            SigningProduct::AgentStation,
            &parsed_run,
            COMMIT_A,
            true,
            &parsed_jobs,
            &post_verify,
            Utc::now(),
        );
        assert!(matches!(
            res,
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_post_verify_substitution"
        ));

        // Negative: pre-verify artifact creation (before verify_job started) must be rejected.
        let mut pre_verify = parsed_artifacts.clone();
        pre_verify[2].created_at = base_time() + TimeDelta::seconds(39);
        let res = verify_product_in_run(
            SigningProduct::AgentStation,
            &parsed_run,
            COMMIT_A,
            true,
            &parsed_jobs,
            &pre_verify,
            Utc::now(),
        );
        assert!(matches!(
            res,
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_post_verify_substitution"
        ));

        // Negative: missing verify step must be rejected even if job status says success.
        let mut missing_step_jobs = parsed_jobs.clone();
        missing_step_jobs[3].steps.pop();
        let res = verify_product_in_run(
            SigningProduct::AgentStation,
            &parsed_run,
            COMMIT_A,
            true,
            &missing_step_jobs,
            &parsed_artifacts,
            Utc::now(),
        );
        assert!(matches!(
            res,
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_verify_step_missing"
        ));

        // Negative: self-hosted runner on producer/verifier must be rejected.
        let mut self_hosted_jobs = parsed_jobs.clone();
        self_hosted_jobs[1].labels = vec!["self-hosted".into(), "orbit-mini-vm".into()];
        let res = verify_product_in_run(
            SigningProduct::AgentStation,
            &parsed_run,
            COMMIT_A,
            true,
            &self_hosted_jobs,
            &parsed_artifacts,
            Utc::now(),
        );
        assert!(matches!(
            res,
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_runner_untrusted"
        ));

        // Negative: expired artifact must be rejected.
        let mut expired_artifacts = parsed_artifacts.clone();
        expired_artifacts[2].expired = true;
        let res = verify_product_in_run(
            SigningProduct::AgentStation,
            &parsed_run,
            COMMIT_A,
            true,
            &parsed_jobs,
            &expired_artifacts,
            Utc::now(),
        );
        assert!(matches!(
            res,
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_artifact_expired"
        ));

        // Negative: fork / non-push / non-main runs are never canonical.
        for mutate in [
            |r: &mut WorkflowRun| r.event = "pull_request".into(),
            |r: &mut WorkflowRun| r.event = "workflow_dispatch".into(),
            |r: &mut WorkflowRun| r.head_branch = Some("feature".into()),
            |r: &mut WorkflowRun| r.path = ".github/workflows/other.yml".into(),
            |r: &mut WorkflowRun| {
                r.head_repository = Some(RunRepository {
                    id: 999,
                    full_name: "attacker/orbit".into(),
                });
            },
            |r: &mut WorkflowRun| r.head_repository = None,
        ] {
            let mut bad_run = parsed_run.clone();
            mutate(&mut bad_run);
            assert!(!is_canonical_ci_main_push(
                &bad_run,
                COMMIT_A,
                APPROVED_REPOSITORY
            ));
        }

        // Negative: only latest run is allowed (failed newer run rejects older green run).
        let old_green = parsed_run.clone();
        let mut newer_failed = parsed_run.clone();
        newer_failed.id = 5002;
        newer_failed.run_number = 43;
        newer_failed.created_at = base_time() + TimeDelta::seconds(120);
        newer_failed.conclusion = Some("failure".into());
        assert!(matches!(
            select_latest_run(&[old_green, newer_failed], COMMIT_A),
            Err(err) if err.code == "macos_signing.ci_run_unsuccessful"
        ));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn inspect_and_download_enforces_narrow_token_scopes_and_immutable_digest(
        _app: laravel::Application,
    ) {
        use axum::routing::post;
        use orbit_gateway_test_support::github::{TEST_KEY, store_app};
        use std::sync::{Arc, Mutex};

        store_app(TEST_KEY).await;
        let requested_scopes: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let scopes_cb = Arc::clone(&requested_scopes);
        let zip_payload: Vec<u8> = b"PK\x03\x04verified-outer-zip-bytes".to_vec();
        let zip_digest = format!("sha256:{}", HEXLOWER.encode(&Sha256::digest(&zip_payload)));
        let run_id = 6001;
        let run = make_run(run_id, 50, 1, COMMIT_A);
        let jobs = vec![
            make_job(
                10,
                run_id,
                1,
                COMMIT_A,
                CHECKS_VERDICT_JOB_NAME,
                "ubuntu-24.04",
                0,
                10,
                &[],
            ),
            make_job(
                11,
                run_id,
                1,
                COMMIT_A,
                AGENT_STATION_CONTRACT.build_job,
                "xcode-27",
                10,
                30,
                &[],
            ),
            make_job(
                12,
                run_id,
                1,
                COMMIT_A,
                AGENT_STATION_CONTRACT.attest_job,
                "ubuntu-24.04",
                30,
                40,
                &[],
            ),
            make_job(
                13,
                run_id,
                1,
                COMMIT_A,
                AGENT_STATION_CONTRACT.verify_job,
                "ubuntu-24.04",
                40,
                50,
                AGENT_STATION_CONTRACT.verify_steps,
            ),
            make_job(
                99,
                run_id,
                1,
                COMMIT_A,
                REQUIRED_CHECKS_JOB_NAME,
                "ubuntu-24.04",
                50,
                60,
                &[],
            ),
        ];
        let artifacts = vec![make_artifact(
            9901,
            run_id,
            COMMIT_A,
            &AGENT_STATION_CONTRACT.verified_artifact_name(run_id, 1),
            zip_payload.len() as u64,
            &zip_digest,
            45,
            46,
        )];

        let payload_good = zip_payload.clone();
        let routes = Router::new()
            .route(
                "/repos/hardimpactdev/orbit/installation",
                get(async || Json(json!({"id": 7}))),
            )
            .route(
                "/app/installations/7/access_tokens",
                post(move |Json(body): Json<Value>| {
                    let scopes = Arc::clone(&scopes_cb);
                    async move {
                        scopes.lock().expect("scopes lock").push(body.clone());
                        Json(json!({
                            "token": "ghs_scoped_fixture",
                            "permissions": body["permissions"],
                            "expires_at": (Utc::now() + TimeDelta::minutes(55)).to_rfc3339()
                        }))
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/commits",
                get(async || {
                    Json(json!([
                        {"sha": COMMIT_A, "parents": [{"sha": COMMIT_B}]},
                        {"sha": COMMIT_B, "parents": []}
                    ]))
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/workflows/ci.yml/runs",
                get({
                    let run_val = run.clone();
                    move || async move {
                        Json(json!({"total_count": 1, "workflow_runs": [run_val.clone()]}))
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/6001",
                get({
                    let run_val = run.clone();
                    move || async move { Json(run_val.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/6001/attempts/1",
                get({
                    let run_val = run.clone();
                    move || async move { Json(run_val.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/6001/attempts/1/jobs",
                get({
                    let jobs_val = jobs.clone();
                    move || async move {
                        Json(json!({"total_count": jobs_val.len(), "jobs": jobs_val.clone()}))
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/6001/artifacts",
                get({
                    let art_val = artifacts.clone();
                    move || async move {
                        Json(json!({"total_count": art_val.len(), "artifacts": art_val.clone()}))
                    }
                }),
            )
            .route(
                &format!("/repos/hardimpactdev/orbit/commits/{COMMIT_A}/check-runs"),
                get(async || {
                    Json(json!({
                        "total_count": 1,
                        "check_runs": [{
                            "name": REQUIRED_CHECKS_JOB_NAME,
                            "app": {"slug": "github-actions"},
                            "head_sha": COMMIT_A,
                            "status": "completed",
                            "conclusion": "success"
                        }]
                    }))
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/artifacts/9901/zip",
                get(move || {
                    let bytes = payload_good.clone();
                    async move { bytes }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/artifacts/9902/zip",
                get(async || b"PK\x03\x04tampered-outer-zip-byte!".to_vec()),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });

        let settings = Settings::new(APPROVED_REPOSITORY, REQUIRED_CHECKS_JOB_NAME.into()).unwrap();
        let inspection = settings.inspect_signing_inputs(&api).await.unwrap();
        assert!(inspection.is_same_or_descendant_on_main(COMMIT_A, COMMIT_B));
        assert!(inspection.is_same_or_descendant_on_main(COMMIT_A, COMMIT_A));
        assert!(!inspection.is_same_or_descendant_on_main(COMMIT_B, COMMIT_A));
        let ProductDiscovery::Candidate(cand) = inspection.agent_station else {
            panic!("expected verified station candidate");
        };
        assert_eq!(inspection.darwin_technician, ProductDiscovery::None);

        let dir = tempfile::tempdir().unwrap();
        let dl = settings
            .download_signing_artifact_zip(&api, &cand, dir.path())
            .await
            .unwrap();
        assert_eq!(dl.bytes, zip_payload.len() as u64);
        assert_eq!(dl.sha256, cand.artifact_digest_sha256);

        // Tampered download bytes with same length must fail closed on digest check.
        let mut tampered = cand.clone();
        tampered.artifact_id = 9902;
        let err = settings
            .download_signing_artifact_zip(&api, &tampered, dir.path())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ArtifactDownloadError::Integrity {
                code: "macos_signing.input_mismatch",
                ..
            }
        ));

        // Verify exact narrowly scoped read-only tokens requested on `orbit` only.
        {
            let scopes = requested_scopes.lock().unwrap();
            assert_eq!(scopes.len(), 4);
            assert_eq!(
                scopes[0],
                json!({"repositories": ["orbit"], "permissions": {"contents": "read", "checks": "read"}})
            );
            assert_eq!(
                scopes[1],
                json!({"repositories": ["orbit"], "permissions": {"actions": "read"}})
            );
            assert_eq!(
                scopes[2],
                json!({"repositories": ["orbit"], "permissions": {"actions": "read"}})
            );
            assert_eq!(
                scopes[3],
                json!({"repositories": ["orbit"], "permissions": {"actions": "read"}})
            );
        }

        // Non-approved repository must be refused before any GitHub call.
        let other = Settings::new("other/repo", REQUIRED_CHECKS_JOB_NAME.into()).unwrap();
        assert_eq!(
            other.inspect_signing_inputs(&api).await.unwrap_err(),
            GitHubError::Invalid("signing repository")
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn rejects_stale_attempt_and_ignores_historical_build_without_signing_jobs(
        _app: laravel::Application,
    ) {
        let run_id = 7001;
        let listed_run = make_run(run_id, 60, 1, COMMIT_A);
        let mut latest_attempt = make_run(run_id, 60, 2, COMMIT_A);
        latest_attempt["status"] = json!("completed");
        latest_attempt["conclusion"] = json!("failure");
        let jobs = vec![make_job(
            12,
            run_id,
            1,
            COMMIT_A,
            AGENT_STATION_CONTRACT.verify_job,
            "ubuntu-24.04",
            40,
            50,
            AGENT_STATION_CONTRACT.verify_steps,
        )];
        let hist_run = make_run(7002, 59, 1, COMMIT_B);
        let hist_jobs = vec![
            make_job(
                30,
                7002,
                1,
                COMMIT_B,
                CHECKS_VERDICT_JOB_NAME,
                "ubuntu-24.04",
                0,
                10,
                &[],
            ),
            make_job(
                31,
                7002,
                1,
                COMMIT_B,
                DARWIN_TECHNICIAN_CONTRACT.build_job,
                "xcode-27",
                10,
                30,
                &[],
            ),
            make_job(
                32,
                7002,
                1,
                COMMIT_B,
                REQUIRED_CHECKS_JOB_NAME,
                "ubuntu-24.04",
                30,
                40,
                &[],
            ),
        ];

        let listed_clone = listed_run.clone();
        let latest_clone = latest_attempt.clone();
        let hist_clone = hist_run.clone();
        let routes = Router::new()
            .route(
                "/repos/hardimpactdev/orbit/commits",
                get(async || {
                    Json(json!([
                        {"sha": COMMIT_A, "parents": [{"sha": COMMIT_B}]},
                        {"sha": COMMIT_B, "parents": []}
                    ]))
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/workflows/ci.yml/runs",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let r1 = listed_clone.clone();
                    let r2 = hist_clone.clone();
                    async move {
                        match q.get("head_sha").map(String::as_str) {
                            Some(COMMIT_A) => {
                                Json(json!({"total_count": 1, "workflow_runs": [r1]}))
                            }
                            Some(COMMIT_B) => {
                                Json(json!({"total_count": 1, "workflow_runs": [r2]}))
                            }
                            _ => Json(json!({"total_count": 2, "workflow_runs": [r1, r2]})),
                        }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/7001",
                get({
                    let r = latest_clone.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/7001/attempts/2",
                get({
                    let r = latest_clone.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/7001/attempts/1/jobs",
                get({
                    let j = jobs.clone();
                    move || async move { Json(json!({"total_count": j.len(), "jobs": j.clone()})) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/7001/artifacts",
                get(async || Json(json!({"total_count": 0, "artifacts": []}))),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/7002",
                get({
                    let r = hist_run.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/7002/attempts/1",
                get({
                    let r = hist_run.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/7002/attempts/1/jobs",
                get({
                    let j = hist_jobs.clone();
                    move || async move { Json(json!({"total_count": j.len(), "jobs": j.clone()})) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/7002/artifacts",
                get(async || {
                    Json(json!({
                        "total_count": 1,
                        "artifacts": [make_artifact(
                            8801,
                            7002,
                            COMMIT_B,
                            "release-orbit-agent-darwin-arm64",
                            1024,
                            &sample_digest(0xcc),
                            25,
                            25
                        )]
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });

        let settings = Settings::new(APPROVED_REPOSITORY, REQUIRED_CHECKS_JOB_NAME.into()).unwrap();
        let source = SigningSource {
            settings: &settings,
            api: &api,
            contents_checks_token: "cc-token",
            actions_token: "actions-token",
        };
        let inspection = source
            .inspect(&SigningSettledWatermarks::default(), Utc::now())
            .await
            .unwrap();
        // Attempt 1 succeeded in the list, but authoritative attempt 2 failed -> Station rejected!
        assert!(matches!(
            inspection.agent_station,
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_run_unsuccessful"
        ));
        // Historical COMMIT_B only had `Build orbit-agent for macOS` + `release-orbit-agent-darwin-arm64`
        // without any signing jobs/verified artifacts -> ignored cleanly as None!
        assert_eq!(inspection.darwin_technician, ProductDiscovery::None);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn ignores_skipped_inactive_target_jobs_and_discovers_older_active_product(
        _app: laravel::Application,
    ) {
        let mut skipped_station_build = make_job(
            21,
            8001,
            1,
            COMMIT_A,
            AGENT_STATION_CONTRACT.build_job,
            "xcode-27",
            10,
            10,
            &[],
        );
        skipped_station_build["conclusion"] = json!("skipped");
        let mut skipped_station_attest = make_job(
            22,
            8001,
            1,
            COMMIT_A,
            AGENT_STATION_CONTRACT.attest_job,
            "ubuntu-24.04",
            10,
            10,
            &[],
        );
        skipped_station_attest["conclusion"] = json!("skipped");
        let mut skipped_station_verify = make_job(
            23,
            8001,
            1,
            COMMIT_A,
            AGENT_STATION_CONTRACT.verify_job,
            "ubuntu-24.04",
            10,
            10,
            &[],
        );
        skipped_station_verify["conclusion"] = json!("skipped");

        // Newer COMMIT_A built & verified Darwin Technician, while GitHub emitted completed/skipped
        // Station signing jobs because Station did not change on COMMIT_A.
        let run_a = make_run(8001, 70, 1, COMMIT_A);
        let jobs_a = vec![
            make_job(
                10,
                8001,
                1,
                COMMIT_A,
                CHECKS_VERDICT_JOB_NAME,
                "ubuntu-24.04",
                0,
                10,
                &[],
            ),
            make_job(
                11,
                8001,
                1,
                COMMIT_A,
                DARWIN_TECHNICIAN_CONTRACT.build_job,
                "xcode-27",
                10,
                30,
                &[],
            ),
            make_job(
                12,
                8001,
                1,
                COMMIT_A,
                DARWIN_TECHNICIAN_CONTRACT.attest_job,
                "ubuntu-24.04",
                30,
                40,
                &[],
            ),
            make_job(
                13,
                8001,
                1,
                COMMIT_A,
                DARWIN_TECHNICIAN_CONTRACT.verify_job,
                "ubuntu-24.04",
                40,
                50,
                DARWIN_TECHNICIAN_CONTRACT.verify_steps,
            ),
            skipped_station_build,
            skipped_station_attest,
            skipped_station_verify,
            make_job(
                19,
                8001,
                1,
                COMMIT_A,
                REQUIRED_CHECKS_JOB_NAME,
                "ubuntu-24.04",
                50,
                60,
                &[],
            ),
        ];
        let artifacts_a = vec![make_artifact(
            9101,
            8001,
            COMMIT_A,
            &DARWIN_TECHNICIAN_CONTRACT.verified_artifact_name(8001, 1),
            2048,
            &sample_digest(0xaa),
            45,
            46,
        )];

        // Older COMMIT_B built & verified Agent Station, with skipped Darwin Technician jobs.
        let mut skipped_tech_verify = make_job(
            35,
            8000,
            1,
            COMMIT_B,
            DARWIN_TECHNICIAN_CONTRACT.verify_job,
            "ubuntu-24.04",
            10,
            10,
            &[],
        );
        skipped_tech_verify["conclusion"] = json!("skipped");
        let run_b = make_run(8000, 69, 1, COMMIT_B);
        let jobs_b = vec![
            make_job(
                30,
                8000,
                1,
                COMMIT_B,
                CHECKS_VERDICT_JOB_NAME,
                "ubuntu-24.04",
                0,
                10,
                &[],
            ),
            make_job(
                31,
                8000,
                1,
                COMMIT_B,
                AGENT_STATION_CONTRACT.build_job,
                "xcode-27",
                10,
                30,
                &[],
            ),
            make_job(
                32,
                8000,
                1,
                COMMIT_B,
                AGENT_STATION_CONTRACT.attest_job,
                "ubuntu-24.04",
                30,
                40,
                &[],
            ),
            make_job(
                33,
                8000,
                1,
                COMMIT_B,
                AGENT_STATION_CONTRACT.verify_job,
                "ubuntu-24.04",
                40,
                50,
                AGENT_STATION_CONTRACT.verify_steps,
            ),
            skipped_tech_verify,
            make_job(
                39,
                8000,
                1,
                COMMIT_B,
                REQUIRED_CHECKS_JOB_NAME,
                "ubuntu-24.04",
                50,
                60,
                &[],
            ),
        ];
        let artifacts_b = vec![make_artifact(
            9100,
            8000,
            COMMIT_B,
            &AGENT_STATION_CONTRACT.verified_artifact_name(8000, 1),
            4096,
            &sample_digest(0xbb),
            45,
            46,
        )];

        let routes = Router::new()
            .route(
                "/repos/hardimpactdev/orbit/commits",
                get(async || {
                    Json(json!([
                        {"sha": COMMIT_A, "parents": [{"sha": COMMIT_B}]},
                        {"sha": COMMIT_B, "parents": []}
                    ]))
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/workflows/ci.yml/runs",
                get({
                    let ra = run_a.clone();
                    let rb = run_b.clone();
                    move |Query(q): Query<HashMap<String, String>>| {
                        let ra = ra.clone();
                        let rb = rb.clone();
                        async move {
                            match q.get("head_sha").map(String::as_str) {
                                Some(COMMIT_A) => {
                                    Json(json!({"total_count": 1, "workflow_runs": [ra]}))
                                }
                                Some(COMMIT_B) => {
                                    Json(json!({"total_count": 1, "workflow_runs": [rb]}))
                                }
                                _ => Json(json!({"total_count": 2, "workflow_runs": [ra, rb]})),
                            }
                        }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/8001",
                get({
                    let r = run_a.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/8001/attempts/1",
                get({
                    let r = run_a.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/8001/attempts/1/jobs",
                get({
                    let j = jobs_a.clone();
                    move || async move { Json(json!({"total_count": j.len(), "jobs": j.clone()})) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/8001/artifacts",
                get({
                    let a = artifacts_a.clone();
                    move || async move {
                        Json(json!({"total_count": a.len(), "artifacts": a.clone()}))
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/8000",
                get({
                    let r = run_b.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/8000/attempts/1",
                get({
                    let r = run_b.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/8000/attempts/1/jobs",
                get({
                    let j = jobs_b.clone();
                    move || async move { Json(json!({"total_count": j.len(), "jobs": j.clone()})) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/8000/artifacts",
                get({
                    let a = artifacts_b.clone();
                    move || async move {
                        Json(json!({"total_count": a.len(), "artifacts": a.clone()}))
                    }
                }),
            )
            .route(
                &format!("/repos/hardimpactdev/orbit/commits/{COMMIT_A}/check-runs"),
                get(async || {
                    Json(json!({
                        "total_count": 1,
                        "check_runs": [{
                            "name": REQUIRED_CHECKS_JOB_NAME,
                            "app": {"slug": "github-actions"},
                            "head_sha": COMMIT_A,
                            "status": "completed",
                            "conclusion": "success"
                        }]
                    }))
                }),
            )
            .route(
                &format!("/repos/hardimpactdev/orbit/commits/{COMMIT_B}/check-runs"),
                get(async || {
                    Json(json!({
                        "total_count": 1,
                        "check_runs": [{
                            "name": REQUIRED_CHECKS_JOB_NAME,
                            "app": {"slug": "github-actions"},
                            "head_sha": COMMIT_B,
                            "status": "completed",
                            "conclusion": "success"
                        }]
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });

        let settings = Settings::new(APPROVED_REPOSITORY, REQUIRED_CHECKS_JOB_NAME.into()).unwrap();
        let source = SigningSource {
            settings: &settings,
            api: &api,
            contents_checks_token: "cc-token",
            actions_token: "actions-token",
        };
        let inspection = source
            .inspect(&SigningSettledWatermarks::default(), Utc::now())
            .await
            .unwrap();

        // Skipped Station jobs on newer COMMIT_A MUST NOT hide active Station on older COMMIT_B!
        match inspection.darwin_technician {
            ProductDiscovery::Candidate(tech) => {
                assert_eq!(tech.source_commit, COMMIT_A);
                assert_eq!(tech.run_id, 8001);
                assert_eq!(tech.artifact_id, 9101);
            }
            other => panic!("expected Technician candidate from COMMIT_A, got {other:?}"),
        }
        match inspection.agent_station {
            ProductDiscovery::Candidate(station) => {
                assert_eq!(station.source_commit, COMMIT_B);
                assert_eq!(station.run_id, 8000);
                assert_eq!(station.artifact_id, 9100);
            }
            other => panic!("expected Station candidate from older COMMIT_B, got {other:?}"),
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn watermarks_and_intent_memoization_bound_api_calls_and_re_read_candidates_fresh(
        _app: laravel::Application,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

        const COMMIT_C: &str = "3333333333333333333333333333333333333333";
        let per_commit_calls = Arc::new(AtomicUsize::new(0));
        let tech_attempt = Arc::new(AtomicU32::new(1));

        // History: COMMIT_C (unrelated docs push, no signing intent) -> COMMIT_A (Technician only)
        // -> COMMIT_B (Station only).
        let run_c = make_run(9003, 83, 1, COMMIT_C);
        let jobs_c = vec![
            make_job(
                1,
                9003,
                1,
                COMMIT_C,
                CHECKS_VERDICT_JOB_NAME,
                "ubuntu-24.04",
                0,
                5,
                &[],
            ),
            make_job(
                2,
                9003,
                1,
                COMMIT_C,
                REQUIRED_CHECKS_JOB_NAME,
                "ubuntu-24.04",
                5,
                10,
                &[],
            ),
        ];

        let make_tech_jobs = |attempt: u32| {
            vec![
                make_job(
                    10,
                    9002,
                    attempt,
                    COMMIT_A,
                    CHECKS_VERDICT_JOB_NAME,
                    "ubuntu-24.04",
                    0,
                    10,
                    &[],
                ),
                make_job(
                    11,
                    9002,
                    attempt,
                    COMMIT_A,
                    DARWIN_TECHNICIAN_CONTRACT.build_job,
                    "xcode-27",
                    10,
                    30,
                    &[],
                ),
                make_job(
                    12,
                    9002,
                    attempt,
                    COMMIT_A,
                    DARWIN_TECHNICIAN_CONTRACT.attest_job,
                    "ubuntu-24.04",
                    30,
                    40,
                    &[],
                ),
                make_job(
                    13,
                    9002,
                    attempt,
                    COMMIT_A,
                    DARWIN_TECHNICIAN_CONTRACT.verify_job,
                    "ubuntu-24.04",
                    40,
                    50,
                    DARWIN_TECHNICIAN_CONTRACT.verify_steps,
                ),
                make_job(
                    19,
                    9002,
                    attempt,
                    COMMIT_A,
                    REQUIRED_CHECKS_JOB_NAME,
                    "ubuntu-24.04",
                    50,
                    60,
                    &[],
                ),
            ]
        };

        let run_b = make_run(9001, 81, 1, COMMIT_B);
        let jobs_b = vec![
            make_job(
                30,
                9001,
                1,
                COMMIT_B,
                CHECKS_VERDICT_JOB_NAME,
                "ubuntu-24.04",
                0,
                10,
                &[],
            ),
            make_job(
                31,
                9001,
                1,
                COMMIT_B,
                AGENT_STATION_CONTRACT.build_job,
                "xcode-27",
                10,
                30,
                &[],
            ),
            make_job(
                32,
                9001,
                1,
                COMMIT_B,
                AGENT_STATION_CONTRACT.attest_job,
                "ubuntu-24.04",
                30,
                40,
                &[],
            ),
            make_job(
                33,
                9001,
                1,
                COMMIT_B,
                AGENT_STATION_CONTRACT.verify_job,
                "ubuntu-24.04",
                40,
                50,
                AGENT_STATION_CONTRACT.verify_steps,
            ),
            make_job(
                39,
                9001,
                1,
                COMMIT_B,
                REQUIRED_CHECKS_JOB_NAME,
                "ubuntu-24.04",
                50,
                60,
                &[],
            ),
        ];
        let artifacts_b = vec![make_artifact(
            9901,
            9001,
            COMMIT_B,
            &AGENT_STATION_CONTRACT.verified_artifact_name(9001, 1),
            4096,
            &sample_digest(0xdd),
            45,
            46,
        )];

        let calls_runs = Arc::clone(&per_commit_calls);
        let calls_9003 = Arc::clone(&per_commit_calls);
        let calls_9002 = Arc::clone(&per_commit_calls);
        let calls_9001 = Arc::clone(&per_commit_calls);
        let ta_list = Arc::clone(&tech_attempt);
        let ta_run = Arc::clone(&tech_attempt);
        let ta_att = Arc::clone(&tech_attempt);
        let ta_jobs = Arc::clone(&tech_attempt);
        let ta_arts = Arc::clone(&tech_attempt);

        let routes = Router::new()
            .route(
                "/repos/hardimpactdev/orbit/commits",
                get(async || {
                    Json(json!([
                        {"sha": COMMIT_C, "parents": [{"sha": COMMIT_A}]},
                        {"sha": COMMIT_A, "parents": [{"sha": COMMIT_B}]},
                        {"sha": COMMIT_B, "parents": []}
                    ]))
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/workflows/ci.yml/runs",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let rc = run_c.clone();
                    let ra = make_run(9002, 82, ta_list.load(Ordering::SeqCst), COMMIT_A);
                    let rb = run_b.clone();
                    let calls = Arc::clone(&calls_runs);
                    async move {
                        if let Some(sha) = q.get("head_sha").map(String::as_str) {
                            calls.fetch_add(1, Ordering::SeqCst);
                            return match sha {
                                COMMIT_C => Json(json!({"total_count": 1, "workflow_runs": [rc]})),
                                COMMIT_A => Json(json!({"total_count": 1, "workflow_runs": [ra]})),
                                COMMIT_B => Json(json!({"total_count": 1, "workflow_runs": [rb]})),
                                _ => Json(json!({"total_count": 0, "workflow_runs": []})),
                            };
                        }
                        Json(json!({"total_count": 3, "workflow_runs": [rc, ra, rb]}))
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9003",
                get({
                    let rc = make_run(9003, 83, 1, COMMIT_C);
                    let calls = Arc::clone(&calls_9003);
                    move || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let rc = rc.clone();
                        async move { Json(rc) }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9003/attempts/1",
                get({
                    let rc = make_run(9003, 83, 1, COMMIT_C);
                    move || async move { Json(rc.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9003/attempts/1/jobs",
                get({
                    let jc = jobs_c.clone();
                    move || async move { Json(json!({"total_count": jc.len(), "jobs": jc.clone()})) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9003/artifacts",
                get(async || Json(json!({"total_count": 0, "artifacts": []}))),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9002",
                get(move || {
                    calls_9002.fetch_add(1, Ordering::SeqCst);
                    let ra = make_run(9002, 82, ta_run.load(Ordering::SeqCst), COMMIT_A);
                    async move { Json(ra) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9002/attempts/{attempt}",
                get(move || {
                    let ra = make_run(9002, 82, ta_att.load(Ordering::SeqCst), COMMIT_A);
                    async move { Json(ra) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9002/attempts/{attempt}/jobs",
                get(move || {
                    let jobs = make_tech_jobs(ta_jobs.load(Ordering::SeqCst));
                    async move { Json(json!({"total_count": jobs.len(), "jobs": jobs})) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9002/artifacts",
                get(move || {
                    let attempt = ta_arts.load(Ordering::SeqCst);
                    let art = make_artifact(
                        9900 + i64::from(attempt),
                        9002,
                        COMMIT_A,
                        &DARWIN_TECHNICIAN_CONTRACT.verified_artifact_name(9002, attempt),
                        2048,
                        &sample_digest(0xe0 + attempt as u8),
                        45,
                        46,
                    );
                    async move { Json(json!({"total_count": 1, "artifacts": [art]})) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9001",
                get({
                    let rb = make_run(9001, 81, 1, COMMIT_B);
                    let calls = Arc::clone(&calls_9001);
                    move || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let rb = rb.clone();
                        async move { Json(rb) }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9001/attempts/1",
                get({
                    let rb = make_run(9001, 81, 1, COMMIT_B);
                    move || async move { Json(rb.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9001/attempts/1/jobs",
                get({
                    let jb = jobs_b.clone();
                    move || async move { Json(json!({"total_count": jb.len(), "jobs": jb.clone()})) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9001/artifacts",
                get({
                    let ab = artifacts_b.clone();
                    move || async move {
                        Json(json!({"total_count": ab.len(), "artifacts": ab.clone()}))
                    }
                }),
            )
            .route(
                &format!("/repos/hardimpactdev/orbit/commits/{COMMIT_A}/check-runs"),
                get(async || {
                    Json(json!({
                        "total_count": 1,
                        "check_runs": [{
                            "name": REQUIRED_CHECKS_JOB_NAME,
                            "app": {"slug": "github-actions"},
                            "head_sha": COMMIT_A,
                            "status": "completed",
                            "conclusion": "success"
                        }]
                    }))
                }),
            )
            .route(
                &format!("/repos/hardimpactdev/orbit/commits/{COMMIT_B}/check-runs"),
                get(async || {
                    Json(json!({
                        "total_count": 1,
                        "check_runs": [{
                            "name": REQUIRED_CHECKS_JOB_NAME,
                            "app": {"slug": "github-actions"},
                            "head_sha": COMMIT_B,
                            "status": "completed",
                            "conclusion": "success"
                        }]
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });

        let settings = Settings::new(APPROVED_REPOSITORY, REQUIRED_CHECKS_JOB_NAME.into()).unwrap();
        let source = SigningSource {
            settings: &settings,
            api: &api,
            contents_checks_token: "cc-token",
            actions_token: "actions-token",
        };

        // 1. Initial scan with no watermarks inspects C, A, B and discovers both candidates.
        let first = source
            .inspect(&SigningSettledWatermarks::default(), Utc::now())
            .await
            .unwrap();
        assert!(
            matches!(first.darwin_technician, ProductDiscovery::Candidate(c) if c.source_commit == COMMIT_A)
        );
        assert!(
            matches!(first.agent_station, ProductDiscovery::Candidate(c) if c.source_commit == COMMIT_B)
        );
        assert!(per_commit_calls.load(Ordering::SeqCst) >= 6);

        // 2. Steady-state wake with settled watermarks on A (Technician) and B (Station):
        //    C is memoized as no-intent, A & B stop at settled watermarks -> ZERO per-commit calls!
        per_commit_calls.store(0, Ordering::SeqCst);
        let watermarks = SigningSettledWatermarks {
            agent_station: Some(SigningWatermark {
                source_commit: COMMIT_B.into(),
                run_id: 9001,
                run_attempt: 1,
            }),
            darwin_technician: Some(SigningWatermark {
                source_commit: COMMIT_A.into(),
                run_id: 9002,
                run_attempt: 1,
            }),
            commander: None,
            orbit_app: None,
            remote_control: None,
            commander_ios: None,
            annotator: None,
            operator: None,
            operator_ios: None,
            vault: None,
            vault_ios: None,
        };
        let steady = source.inspect(&watermarks, Utc::now()).await.unwrap();
        assert_eq!(steady.agent_station, ProductDiscovery::None);
        assert_eq!(steady.darwin_technician, ProductDiscovery::None);
        assert_eq!(steady.commander, ProductDiscovery::None);
        assert_eq!(steady.orbit_app, ProductDiscovery::None);
        assert_eq!(steady.remote_control, ProductDiscovery::None);
        assert_eq!(
            per_commit_calls.load(Ordering::SeqCst),
            0,
            "steady-state wake with settled watermarks + memoized no-intent head must make zero per-commit calls"
        );

        // 3. Unsettled Station (watermark None) + settled Technician on A:
        //    C (no intent) and A (Technician-only, Station=false) are both skipped from cache,
        //    while Station candidate on B is STILL freshly re-read from GitHub before dispatch!
        per_commit_calls.store(0, Ordering::SeqCst);
        let partial_wm = SigningSettledWatermarks {
            agent_station: None,
            darwin_technician: watermarks.darwin_technician.clone(),
            commander: None,
            orbit_app: None,
            remote_control: None,
            commander_ios: None,
            annotator: None,
            operator: None,
            operator_ios: None,
            vault: None,
            vault_ios: None,
        };
        let partial = source.inspect(&partial_wm, Utc::now()).await.unwrap();
        assert_eq!(partial.darwin_technician, ProductDiscovery::None);
        assert!(
            matches!(partial.agent_station, ProductDiscovery::Candidate(c) if c.source_commit == COMMIT_B)
        );
        assert_eq!(
            per_commit_calls.load(Ordering::SeqCst),
            2,
            "only the unsettled candidate B should be re-read fresh (head_sha list + authoritative run)"
        );

        // 4. Strictly newer run_attempt=2 on settled watermark commit A STILL triggers fresh read!
        per_commit_calls.store(0, Ordering::SeqCst);
        tech_attempt.store(2, Ordering::SeqCst);
        let rerun = source.inspect(&watermarks, Utc::now()).await.unwrap();
        assert_eq!(rerun.agent_station, ProductDiscovery::None);
        match rerun.darwin_technician {
            ProductDiscovery::Candidate(cand) => {
                assert_eq!(cand.source_commit, COMMIT_A);
                assert_eq!(cand.run_id, 9002);
                assert_eq!(cand.run_attempt, 2);
                assert_eq!(cand.artifact_id, 9902);
            }
            other => {
                panic!("expected fresh Technician rerun candidate on attempt 2, got {other:?}")
            }
        }
        assert_eq!(
            per_commit_calls.load(Ordering::SeqCst),
            2,
            "only watermark commit A with newer attempt=2 should be inspected"
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn discovers_commander_independently_with_separate_watermark_skipped_jobs_and_rejects_defects(
        _app: laravel::Application,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let per_commit_calls = Arc::new(AtomicUsize::new(0));

        // Newer COMMIT_A built Station while GitHub emitted completed/skipped Commander jobs.
        let mut skipped_cmd_build = make_job(
            41,
            9501,
            1,
            COMMIT_A,
            COMMANDER_CONTRACT.build_job,
            "xcode-27",
            10,
            10,
            &[],
        );
        skipped_cmd_build["conclusion"] = json!("skipped");
        let mut skipped_cmd_verify = make_job(
            42,
            9501,
            1,
            COMMIT_A,
            COMMANDER_CONTRACT.verify_job,
            "ubuntu-24.04",
            10,
            10,
            &[],
        );
        skipped_cmd_verify["conclusion"] = json!("skipped");
        let run_a = make_run(9501, 91, 1, COMMIT_A);
        let jobs_a = vec![
            make_job(
                10,
                9501,
                1,
                COMMIT_A,
                CHECKS_VERDICT_JOB_NAME,
                "ubuntu-24.04",
                0,
                10,
                &[],
            ),
            make_job(
                11,
                9501,
                1,
                COMMIT_A,
                AGENT_STATION_CONTRACT.build_job,
                "xcode-27",
                10,
                30,
                &[],
            ),
            make_job(
                12,
                9501,
                1,
                COMMIT_A,
                AGENT_STATION_CONTRACT.attest_job,
                "ubuntu-24.04",
                30,
                40,
                &[],
            ),
            make_job(
                13,
                9501,
                1,
                COMMIT_A,
                AGENT_STATION_CONTRACT.verify_job,
                "ubuntu-24.04",
                40,
                50,
                AGENT_STATION_CONTRACT.verify_steps,
            ),
            skipped_cmd_build,
            skipped_cmd_verify,
            make_job(
                19,
                9501,
                1,
                COMMIT_A,
                REQUIRED_CHECKS_JOB_NAME,
                "ubuntu-24.04",
                50,
                60,
                &[],
            ),
        ];
        let artifacts_a = vec![make_artifact(
            9951,
            9501,
            COMMIT_A,
            &AGENT_STATION_CONTRACT.verified_artifact_name(9501, 1),
            4096,
            &sample_digest(0xa1),
            45,
            46,
        )];

        // Older COMMIT_B built and verified Commander Desktop (`apple-signing-verified-commander-darwin-arm64-9500-1`).
        let run_b = make_run(9500, 90, 1, COMMIT_B);
        let jobs_b = vec![
            make_job(
                30,
                9500,
                1,
                COMMIT_B,
                CHECKS_VERDICT_JOB_NAME,
                "ubuntu-24.04",
                0,
                10,
                &[],
            ),
            make_job(
                31,
                9500,
                1,
                COMMIT_B,
                COMMANDER_CONTRACT.build_job,
                "xcode-27",
                10,
                30,
                &[],
            ),
            make_job(
                32,
                9500,
                1,
                COMMIT_B,
                COMMANDER_CONTRACT.attest_job,
                "ubuntu-24.04",
                30,
                40,
                &[],
            ),
            make_job(
                33,
                9500,
                1,
                COMMIT_B,
                COMMANDER_CONTRACT.verify_job,
                "ubuntu-24.04",
                40,
                50,
                COMMANDER_CONTRACT.verify_steps,
            ),
            make_job(
                39,
                9500,
                1,
                COMMIT_B,
                REQUIRED_CHECKS_JOB_NAME,
                "ubuntu-24.04",
                50,
                60,
                &[],
            ),
        ];
        let artifacts_b = vec![make_artifact(
            9950,
            9500,
            COMMIT_B,
            &COMMANDER_CONTRACT.verified_artifact_name(9500, 1),
            8192,
            &sample_digest(0xc1),
            45,
            46,
        )];

        let calls_runs = Arc::clone(&per_commit_calls);
        let routes = Router::new()
            .route(
                "/repos/hardimpactdev/orbit/commits",
                get(async || {
                    Json(json!([
                        {"sha": COMMIT_A, "parents": [{"sha": COMMIT_B}]},
                        {"sha": COMMIT_B, "parents": []}
                    ]))
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/workflows/ci.yml/runs",
                get({
                    let ra = run_a.clone();
                    let rb = run_b.clone();
                    move |Query(q): Query<HashMap<String, String>>| {
                        let ra = ra.clone();
                        let rb = rb.clone();
                        let calls = Arc::clone(&calls_runs);
                        async move {
                            if let Some(sha) = q.get("head_sha").map(String::as_str) {
                                calls.fetch_add(1, Ordering::SeqCst);
                                return match sha {
                                    COMMIT_A => {
                                        Json(json!({"total_count": 1, "workflow_runs": [ra]}))
                                    }
                                    COMMIT_B => {
                                        Json(json!({"total_count": 1, "workflow_runs": [rb]}))
                                    }
                                    _ => Json(json!({"total_count": 0, "workflow_runs": []})),
                                };
                            }
                            Json(json!({"total_count": 2, "workflow_runs": [ra, rb]}))
                        }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9501",
                get({
                    let r = run_a.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9501/attempts/1",
                get({
                    let r = run_a.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9501/attempts/1/jobs",
                get({
                    let j = jobs_a.clone();
                    move || async move { Json(json!({"total_count": j.len(), "jobs": j.clone()})) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9501/artifacts",
                get({
                    let a = artifacts_a.clone();
                    move || async move {
                        Json(json!({"total_count": a.len(), "artifacts": a.clone()}))
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9500",
                get({
                    let r = run_b.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9500/attempts/1",
                get({
                    let r = run_b.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9500/attempts/1/jobs",
                get({
                    let j = jobs_b.clone();
                    move || async move { Json(json!({"total_count": j.len(), "jobs": j.clone()})) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9500/artifacts",
                get({
                    let a = artifacts_b.clone();
                    move || async move {
                        Json(json!({"total_count": a.len(), "artifacts": a.clone()}))
                    }
                }),
            )
            .route(
                &format!("/repos/hardimpactdev/orbit/commits/{COMMIT_A}/check-runs"),
                get(async || {
                    Json(json!({
                        "total_count": 1,
                        "check_runs": [{
                            "name": REQUIRED_CHECKS_JOB_NAME,
                            "app": {"slug": "github-actions"},
                            "head_sha": COMMIT_A,
                            "status": "completed",
                            "conclusion": "success"
                        }]
                    }))
                }),
            )
            .route(
                &format!("/repos/hardimpactdev/orbit/commits/{COMMIT_B}/check-runs"),
                get(async || {
                    Json(json!({
                        "total_count": 1,
                        "check_runs": [{
                            "name": REQUIRED_CHECKS_JOB_NAME,
                            "app": {"slug": "github-actions"},
                            "head_sha": COMMIT_B,
                            "status": "completed",
                            "conclusion": "success"
                        }]
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });

        let settings = Settings::new(APPROVED_REPOSITORY, REQUIRED_CHECKS_JOB_NAME.into()).unwrap();
        let source = SigningSource {
            settings: &settings,
            api: &api,
            contents_checks_token: "cc-token",
            actions_token: "actions-token",
        };

        // 1. Skipped Commander jobs on COMMIT_A MUST NOT hide active Commander on COMMIT_B.
        let inspection = source
            .inspect(&SigningSettledWatermarks::default(), Utc::now())
            .await
            .unwrap();
        assert!(
            matches!(inspection.agent_station, ProductDiscovery::Candidate(c) if c.source_commit == COMMIT_A && c.artifact_id == 9951)
        );
        assert_eq!(inspection.darwin_technician, ProductDiscovery::None);
        match inspection.commander {
            ProductDiscovery::Candidate(cmd) => {
                assert_eq!(cmd.product, SigningProduct::Commander);
                assert_eq!(cmd.source_commit, COMMIT_B);
                assert_eq!(cmd.run_id, 9500);
                assert_eq!(cmd.run_attempt, 1);
                assert_eq!(cmd.artifact_id, 9950);
                assert_eq!(
                    cmd.artifact_name,
                    "apple-signing-verified-commander-darwin-arm64-9500-1"
                );
            }
            other => panic!("expected verified Commander candidate from COMMIT_B, got {other:?}"),
        }

        // 2. Separate Commander watermark stops Commander scanning while Station watermark stops
        //    Station scanning -> ZERO per-commit calls on steady state!
        per_commit_calls.store(0, Ordering::SeqCst);
        let watermarks = SigningSettledWatermarks {
            agent_station: Some(SigningWatermark {
                source_commit: COMMIT_A.into(),
                run_id: 9501,
                run_attempt: 1,
            }),
            darwin_technician: None,
            commander: Some(SigningWatermark {
                source_commit: COMMIT_B.into(),
                run_id: 9500,
                run_attempt: 1,
            }),
            orbit_app: None,
            remote_control: None,
            commander_ios: None,
            annotator: None,
            operator: None,
            operator_ios: None,
            vault: None,
            vault_ios: None,
        };
        let steady = source.inspect(&watermarks, Utc::now()).await.unwrap();
        assert_eq!(steady.agent_station, ProductDiscovery::None);
        assert_eq!(steady.darwin_technician, ProductDiscovery::None);
        assert_eq!(steady.commander, ProductDiscovery::None);
        assert_eq!(steady.orbit_app, ProductDiscovery::None);
        assert_eq!(steady.remote_control, ProductDiscovery::None);
        assert_eq!(per_commit_calls.load(Ordering::SeqCst), 0);

        // 3. Direct negative verification checks on Commander: missing verify step, untrusted
        //    runner, post-verify substitution, and expired artifact all fail closed.
        let run_parsed: WorkflowRun = serde_json::from_value(run_b.clone()).unwrap();
        let base_jobs: Vec<WorkflowJob> = serde_json::from_value(json!(jobs_b)).unwrap();
        let base_artifacts: Vec<WorkflowArtifact> =
            serde_json::from_value(json!(artifacts_b)).unwrap();
        let now = Utc::now();

        let mut missing_step_jobs = base_jobs.clone();
        missing_step_jobs[3].steps.pop();
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::Commander,
                &run_parsed,
                COMMIT_B,
                true,
                &missing_step_jobs,
                &base_artifacts,
                now,
            ),
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_verify_step_missing"
        ));

        let mut self_hosted_jobs = base_jobs.clone();
        self_hosted_jobs[1].labels = vec!["self-hosted".into(), "xcode-27".into()];
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::Commander,
                &run_parsed,
                COMMIT_B,
                true,
                &self_hosted_jobs,
                &base_artifacts,
                now,
            ),
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_runner_untrusted"
        ));

        let mut post_verify_art = base_artifacts.clone();
        post_verify_art[0].updated_at = base_jobs[3].completed_at.unwrap() + TimeDelta::seconds(1);
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::Commander,
                &run_parsed,
                COMMIT_B,
                true,
                &base_jobs,
                &post_verify_art,
                now,
            ),
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_post_verify_substitution"
        ));

        let mut expired_art = base_artifacts.clone();
        expired_art[0].expired = true;
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::Commander,
                &run_parsed,
                COMMIT_B,
                true,
                &base_jobs,
                &expired_art,
                now,
            ),
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_artifact_expired"
        ));

        // 4. Historical pre-activation Commander run missing `"Authorize pinned Commander signing input"`
        //    must NEVER be signed (rejected with `ci_verify_step_missing`).
        let mut pre_activation_jobs = base_jobs.clone();
        pre_activation_jobs[3]
            .steps
            .retain(|step| step.name != COMMANDER_AUTHORIZE_STEP_NAME);
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::Commander,
                &run_parsed,
                COMMIT_B,
                true,
                &pre_activation_jobs,
                &base_artifacts,
                now,
            ),
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_verify_step_missing"
        ));

        // 5. Out-of-order `"Authorize pinned Commander signing input"` appearing AFTER Upload
        //    must fail closed with `ci_verify_step_order_invalid`.
        let mut swapped_step_jobs = base_jobs.clone();
        swapped_step_jobs[3].steps.swap(1, 2);
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::Commander,
                &run_parsed,
                COMMIT_B,
                true,
                &swapped_step_jobs,
                &base_artifacts,
                now,
            ),
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_verify_step_order_invalid"
        ));

        // 6. Clean `unpinned-bootstrap` Commander build on newer COMMIT_A (with
        //    `Record unpinned Commander bootstrap readiness` succeeded, Authorize/Upload/Confirm
        //    skipped, and zero verified Commander artifacts) must return `ProductDiscovery::None`
        //    WITHOUT falling back to signing an older pinned Commander build on COMMIT_B!
        let unpinned_run_a = make_run(9601, 96, 1, COMMIT_A);
        let unpinned_verify_job = json!({
            "id": 96013,
            "run_id": 9601,
            "run_attempt": 1,
            "head_sha": COMMIT_A,
            "name": COMMANDER_CONTRACT.verify_job,
            "status": "completed",
            "conclusion": "success",
            "started_at": (Utc::now() - TimeDelta::seconds(60)).to_rfc3339(),
            "completed_at": (Utc::now() - TimeDelta::seconds(50)).to_rfc3339(),
            "runner_group_name": "GitHub Actions",
            "labels": ["ubuntu-24.04"],
            "steps": [
                {"name": "Verify Commander provenance and bundle", "status": "completed", "conclusion": "success"},
                {"name": COMMANDER_AUTHORIZE_STEP_NAME, "status": "completed", "conclusion": "skipped"},
                {"name": "Upload verified Commander signing input", "status": "completed", "conclusion": "skipped"},
                {"name": "Confirm verified Commander artifact record", "status": "completed", "conclusion": "skipped"},
                {"name": COMMANDER_UNPINNED_BOOTSTRAP_STEP_NAME, "status": "completed", "conclusion": "success"}
            ]
        });
        let unpinned_jobs_a = vec![
            make_job(
                96010,
                9601,
                1,
                COMMIT_A,
                CHECKS_VERDICT_JOB_NAME,
                "ubuntu-24.04",
                0,
                10,
                &[],
            ),
            make_job(
                96011,
                9601,
                1,
                COMMIT_A,
                COMMANDER_CONTRACT.build_job,
                "xcode-27",
                10,
                30,
                &[],
            ),
            make_job(
                96012,
                9601,
                1,
                COMMIT_A,
                COMMANDER_CONTRACT.attest_job,
                "ubuntu-24.04",
                30,
                40,
                &[],
            ),
            unpinned_verify_job,
            make_job(
                96019,
                9601,
                1,
                COMMIT_A,
                REQUIRED_CHECKS_JOB_NAME,
                "ubuntu-24.04",
                50,
                60,
                &[],
            ),
        ];

        // First verify tampered unpinned-bootstrap with a verified artifact fails closed!
        let unpinned_run_parsed: WorkflowRun =
            serde_json::from_value(unpinned_run_a.clone()).unwrap();
        let unpinned_jobs_parsed: Vec<WorkflowJob> =
            serde_json::from_value(json!(unpinned_jobs_a)).unwrap();
        let spoof_art: Vec<WorkflowArtifact> = serde_json::from_value(json!([make_artifact(
            9961,
            9601,
            COMMIT_A,
            &COMMANDER_CONTRACT.verified_artifact_name(9601, 1),
            4096,
            &sample_digest(0xde),
            45,
            46,
        )]))
        .unwrap();
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::Commander,
                &unpinned_run_parsed,
                COMMIT_A,
                true,
                &unpinned_jobs_parsed,
                &spoof_art,
                now,
            ),
            ProductDiscovery::Rejected(_)
        ));

        // Now verify end-to-end discovery with unpinned COMMIT_A above pinned COMMIT_B:
        // returns `ProductDiscovery::None` without falling back to stale earlier COMMIT_B!
        let unpinned_routes = Router::new()
            .route(
                "/repos/hardimpactdev/orbit/commits",
                get(async || {
                    Json(json!([
                        {"sha": COMMIT_A, "parents": [{"sha": COMMIT_B}]},
                        {"sha": COMMIT_B, "parents": []}
                    ]))
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/workflows/ci.yml/runs",
                get({
                    let ra = unpinned_run_a.clone();
                    let rb = run_b.clone();
                    move |Query(q): Query<HashMap<String, String>>| {
                        let ra = ra.clone();
                        let rb = rb.clone();
                        async move {
                            match q.get("head_sha").map(String::as_str) {
                                Some(COMMIT_A) => {
                                    Json(json!({"total_count": 1, "workflow_runs": [ra]}))
                                }
                                Some(COMMIT_B) => {
                                    Json(json!({"total_count": 1, "workflow_runs": [rb]}))
                                }
                                _ => Json(json!({"total_count": 2, "workflow_runs": [ra, rb]})),
                            }
                        }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9601",
                get({
                    let r = unpinned_run_a.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9601/attempts/1",
                get({
                    let r = unpinned_run_a.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9601/attempts/1/jobs",
                get({
                    let j = unpinned_jobs_a.clone();
                    move || async move { Json(json!({"total_count": j.len(), "jobs": j.clone()})) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9601/artifacts",
                get(async || Json(json!({"total_count": 0, "artifacts": []}))),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9500",
                get({
                    let r = run_b.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9500/attempts/1",
                get({
                    let r = run_b.clone();
                    move || async move { Json(r.clone()) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9500/attempts/1/jobs",
                get({
                    let j = jobs_b.clone();
                    move || async move { Json(json!({"total_count": j.len(), "jobs": j.clone()})) }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9500/artifacts",
                get({
                    let a = artifacts_b.clone();
                    move || async move {
                        Json(json!({"total_count": a.len(), "artifacts": a.clone()}))
                    }
                }),
            )
            .route(
                &format!("/repos/hardimpactdev/orbit/commits/{COMMIT_A}/check-runs"),
                get(async || {
                    Json(json!({
                        "total_count": 1,
                        "check_runs": [{
                            "name": REQUIRED_CHECKS_JOB_NAME,
                            "app": {"slug": "github-actions"},
                            "head_sha": COMMIT_A,
                            "status": "completed",
                            "conclusion": "success"
                        }]
                    }))
                }),
            )
            .route(
                &format!("/repos/hardimpactdev/orbit/commits/{COMMIT_B}/check-runs"),
                get(async || {
                    Json(json!({
                        "total_count": 1,
                        "check_runs": [{
                            "name": REQUIRED_CHECKS_JOB_NAME,
                            "app": {"slug": "github-actions"},
                            "head_sha": COMMIT_B,
                            "status": "completed",
                            "conclusion": "success"
                        }]
                    }))
                }),
            );

        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api2 = format!("http://{}", listener2.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener2, unpinned_routes).await.unwrap() });

        let source2 = SigningSource {
            settings: &settings,
            api: &api2,
            contents_checks_token: "cc-token",
            actions_token: "actions-token",
        };
        let unpinned_inspection = source2
            .inspect(&SigningSettledWatermarks::default(), Utc::now())
            .await
            .unwrap();
        assert_eq!(
            unpinned_inspection.commander,
            ProductDiscovery::None,
            "clean unpinned-bootstrap Commander build on COMMIT_A must return None without falling back to older COMMIT_B"
        );
    }

    #[test]
    fn macos_build_runner_policy_accepts_orbit_nick_and_keeps_linux_gates_hosted() {
        let now = Utc::now();
        let make_job = |labels: &[&str], group: Option<&str>| WorkflowJob {
            id: 1,
            run_id: 100,
            run_attempt: 1,
            head_sha: COMMIT_A.to_owned(),
            name: "build".to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            started_at: Some(now),
            completed_at: Some(now),
            labels: labels.iter().map(|s| (*s).to_owned()).collect(),
            runner_group_name: group.map(str::to_owned),
            steps: vec![],
        };

        // macOS build producer accepts hosted xcode-27 or repo-level orbit-nick / orbit-studio
        // in the Default group.
        assert!(is_trusted_runner(
            &make_job(&["xcode-27"], Some("GitHub Actions")),
            RunnerPolicy::MacOsBuild
        ));
        assert!(is_trusted_runner(
            &make_job(&["orbit-nick"], Some("Default")),
            RunnerPolicy::MacOsBuild
        ));
        assert!(is_trusted_runner(
            &make_job(&["orbit-studio"], Some("Default")),
            RunnerPolicy::MacOsBuild
        ));

        // Rejects missing/wrong runner group, extra labels, orbit-mini-vm, or self-hosted tags.
        for (labels, group) in [
            (&["orbit-nick"][..], None),
            (&["orbit-nick"][..], Some("GitHub Actions")),
            (&["orbit-nick"][..], Some("Custom Group")),
            (&["orbit-nick"][..], Some("default")),
            (&["orbit-studio"][..], None),
            (&["orbit-studio"][..], Some("GitHub Actions")),
            (&["orbit-studio"][..], Some("Custom Group")),
            (&["orbit-studio"][..], Some("default")),
            (&["xcode-27"][..], Some("Default")),
            (&["self-hosted", "orbit-nick"][..], Some("Default")),
            (&["self-hosted", "orbit-studio"][..], Some("Default")),
            (&["orbit-nick", "orbit-studio"][..], Some("Default")),
            (&["self-hosted", "xcode-27"][..], Some("GitHub Actions")),
            (&["orbit-mini-vm"][..], Some("Default")),
            (&["ubuntu-24.04"][..], Some("GitHub Actions")),
            (&[][..], Some("Default")),
        ] {
            assert!(
                !is_trusted_runner(&make_job(labels, group), RunnerPolicy::MacOsBuild),
                "expected rejection for labels={labels:?}, group={group:?}"
            );
        }

        // Linux gate/attest/verify jobs never accept self-hosted macOS labels or Default group.
        assert!(is_trusted_runner(
            &make_job(&["ubuntu-24.04"], Some("GitHub Actions")),
            RunnerPolicy::Hosted(HOSTED_LINUX_LABELS)
        ));
        assert!(!is_trusted_runner(
            &make_job(&["orbit-nick"], Some("Default")),
            RunnerPolicy::Hosted(HOSTED_LINUX_LABELS)
        ));
        assert!(!is_trusted_runner(
            &make_job(&["orbit-studio"], Some("Default")),
            RunnerPolicy::Hosted(HOSTED_LINUX_LABELS)
        ));
        assert!(!is_trusted_runner(
            &make_job(&["ubuntu-24.04"], Some("Default")),
            RunnerPolicy::Hosted(HOSTED_LINUX_LABELS)
        ));
    }

    #[test]
    fn commander_discovery_accepts_orbit_studio_build_runner() {
        let now = Utc::now();
        let t0 = now - TimeDelta::minutes(10);
        let run_id = 9802;
        let attempt = 1;
        let contract = SigningProduct::Commander.contract();
        let run = WorkflowRun {
            id: run_id,
            run_number: 99,
            run_attempt: attempt,
            path: SIGNING_WORKFLOW_PATH.to_owned(),
            event: "push".to_owned(),
            head_branch: Some(BRANCH.to_owned()),
            head_sha: COMMIT_A.to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            created_at: t0,
            repository: RunRepository {
                id: REPO_ID,
                full_name: APPROVED_REPOSITORY.to_owned(),
            },
            head_repository: Some(RunRepository {
                id: REPO_ID,
                full_name: APPROVED_REPOSITORY.to_owned(),
            }),
        };

        let make_job = |id: i64,
                        name: &str,
                        labels: &[&str],
                        group: Option<&str>,
                        start_secs: i64,
                        end_secs: i64,
                        steps: &[&str]| WorkflowJob {
            id,
            run_id,
            run_attempt: attempt,
            head_sha: COMMIT_A.to_owned(),
            name: name.to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            started_at: Some(t0 + TimeDelta::seconds(start_secs)),
            completed_at: Some(t0 + TimeDelta::seconds(end_secs)),
            labels: labels.iter().map(|s| (*s).to_owned()).collect(),
            runner_group_name: group.map(str::to_owned),
            steps: steps
                .iter()
                .map(|step| WorkflowStep {
                    name: (*step).to_owned(),
                    status: "completed".to_owned(),
                    conclusion: Some("success".to_owned()),
                })
                .collect(),
        };

        let base_jobs = vec![
            make_job(
                20,
                CHECKS_VERDICT_JOB_NAME,
                &["ubuntu-24.04"],
                Some("GitHub Actions"),
                0,
                10,
                &[],
            ),
            make_job(
                21,
                contract.build_job,
                &["orbit-studio"],
                Some("Default"),
                10,
                25,
                &[],
            ),
            make_job(
                22,
                contract.attest_job,
                &["ubuntu-24.04"],
                Some("GitHub Actions"),
                25,
                35,
                &[],
            ),
            make_job(
                23,
                contract.verify_job,
                &["ubuntu-24.04"],
                Some("GitHub Actions"),
                35,
                45,
                contract.verify_steps,
            ),
            make_job(
                24,
                REQUIRED_CHECKS_JOB_NAME,
                &["ubuntu-24.04"],
                Some("GitHub Actions"),
                45,
                55,
                &[],
            ),
        ];
        let artifacts = vec![WorkflowArtifact {
            id: 98002,
            name: contract.verified_artifact_name(run_id, attempt),
            size_in_bytes: 2048,
            expired: false,
            digest: Some(sample_digest(0xcd)),
            created_at: t0 + TimeDelta::seconds(36),
            updated_at: t0 + TimeDelta::seconds(44),
            expires_at: Some(now + TimeDelta::days(7)),
            workflow_run: Some(ArtifactWorkflowRun {
                id: run_id,
                repository_id: REPO_ID,
                head_repository_id: REPO_ID,
                head_branch: Some(BRANCH.to_owned()),
                head_sha: COMMIT_A.to_owned(),
            }),
        }];

        // End-to-end Commander discovery accepts build-commander on `orbit-studio` in `Default`.
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::Commander,
                &run,
                COMMIT_A,
                true,
                &base_jobs,
                &artifacts,
                now,
            ),
            ProductDiscovery::Candidate(cand)
                if cand.product == SigningProduct::Commander
                    && cand.producer_job_id == 21
                    && cand.artifact_id == 98002
        ));

        // Still fails closed if `orbit-studio` runs outside `Default` or carries extra labels.
        let mut wrong_group_jobs = base_jobs.clone();
        wrong_group_jobs[1].runner_group_name = Some("Custom Group".to_owned());
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::Commander,
                &run,
                COMMIT_A,
                true,
                &wrong_group_jobs,
                &artifacts,
                now,
            ),
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_runner_untrusted"
        ));

        let mut multi_label_jobs = base_jobs.clone();
        multi_label_jobs[1].labels = vec!["self-hosted".into(), "orbit-studio".into()];
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::Commander,
                &run,
                COMMIT_A,
                true,
                &multi_label_jobs,
                &artifacts,
                now,
            ),
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_runner_untrusted"
        ));

        // Linux attestation job still rejects `orbit-studio` even in `Default` group.
        let mut attest_on_studio_jobs = base_jobs;
        attest_on_studio_jobs[2].labels = vec!["orbit-studio".into()];
        attest_on_studio_jobs[2].runner_group_name = Some("Default".to_owned());
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::Commander,
                &run,
                COMMIT_A,
                true,
                &attest_on_studio_jobs,
                &artifacts,
                now,
            ),
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_runner_untrusted"
        ));
    }

    #[test]
    fn enforces_per_product_causal_dag_ordering_for_parallel_darwin_technician_build() {
        let now = Utc::now();
        let t0 = now - TimeDelta::minutes(10);
        let run_id = 9801;
        let attempt = 1;
        let run = WorkflowRun {
            id: run_id,
            run_number: 98,
            run_attempt: attempt,
            path: SIGNING_WORKFLOW_PATH.to_owned(),
            event: "push".to_owned(),
            head_branch: Some(BRANCH.to_owned()),
            head_sha: COMMIT_A.to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            created_at: t0,
            repository: RunRepository {
                id: REPO_ID,
                full_name: APPROVED_REPOSITORY.to_owned(),
            },
            head_repository: Some(RunRepository {
                id: REPO_ID,
                full_name: APPROVED_REPOSITORY.to_owned(),
            }),
        };

        let job = |id: i64,
                   name: &str,
                   label: &str,
                   group: &str,
                   start_secs: i64,
                   end_secs: i64,
                   steps: &[&str]| WorkflowJob {
            id,
            run_id,
            run_attempt: attempt,
            head_sha: COMMIT_A.to_owned(),
            name: name.to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            started_at: Some(t0 + TimeDelta::seconds(start_secs)),
            completed_at: Some(t0 + TimeDelta::seconds(end_secs)),
            labels: vec![label.to_owned()],
            runner_group_name: Some(group.to_owned()),
            steps: steps
                .iter()
                .map(|step| WorkflowStep {
                    name: (*step).to_owned(),
                    status: "completed".to_owned(),
                    conclusion: Some("success".to_owned()),
                })
                .collect(),
        };

        let artifact =
            |product: SigningProduct, created_secs: i64, updated_secs: i64| WorkflowArtifact {
                id: 98001,
                name: product.contract().verified_artifact_name(run_id, attempt),
                size_in_bytes: 2048,
                expired: false,
                digest: Some(sample_digest(0xab)),
                created_at: t0 + TimeDelta::seconds(created_secs),
                updated_at: t0 + TimeDelta::seconds(updated_secs),
                expires_at: Some(now + TimeDelta::days(7)),
                workflow_run: Some(ArtifactWorkflowRun {
                    id: run_id,
                    repository_id: REPO_ID,
                    head_repository_id: REPO_ID,
                    head_branch: Some(BRANCH.to_owned()),
                    head_sha: COMMIT_A.to_owned(),
                }),
            };

        let build_fixture = |product: SigningProduct,
                             verdict: (i64, i64),
                             build: (i64, i64),
                             attest: (i64, i64),
                             verify: (i64, i64),
                             required: (i64, i64)| {
            let contract = product.contract();
            let jobs = vec![
                job(
                    10,
                    CHECKS_VERDICT_JOB_NAME,
                    "ubuntu-24.04",
                    "GitHub Actions",
                    verdict.0,
                    verdict.1,
                    &[],
                ),
                job(
                    11,
                    contract.build_job,
                    "orbit-nick",
                    "Default",
                    build.0,
                    build.1,
                    &[],
                ),
                job(
                    12,
                    contract.attest_job,
                    "ubuntu-24.04",
                    "GitHub Actions",
                    attest.0,
                    attest.1,
                    &[],
                ),
                job(
                    13,
                    contract.verify_job,
                    "ubuntu-24.04",
                    "GitHub Actions",
                    verify.0,
                    verify.1,
                    contract.verify_steps,
                ),
                job(
                    14,
                    REQUIRED_CHECKS_JOB_NAME,
                    "ubuntu-24.04",
                    "GitHub Actions",
                    required.0,
                    required.1,
                    &[],
                ),
            ];
            let artifacts = vec![artifact(product, verify.0 + 1, verify.1 - 1)];
            (jobs, artifacts)
        };

        // 1a. DarwinTechnician PASSES when `Build orbit-agent for macOS` starts before
        //     `Checks verdict` completes and finishes BEFORE `Checks verdict` completes,
        //     as long as `attest_job` starts at/after BOTH complete.
        let (jobs, artifacts) = build_fixture(
            SigningProduct::DarwinTechnician,
            (0, 20),
            (2, 8),
            (20, 30),
            (30, 40),
            (40, 50),
        );
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::DarwinTechnician,
                &run,
                COMMIT_A,
                true,
                &jobs,
                &artifacts,
                now,
            ),
            ProductDiscovery::Candidate(cand) if cand.product == SigningProduct::DarwinTechnician
        ));

        // 1b. DarwinTechnician PASSES when `Build orbit-agent for macOS` starts before
        //     `Checks verdict` completes and finishes AFTER `Checks verdict` completes,
        //     as long as `attest_job` starts at/after BOTH complete.
        let (jobs, artifacts) = build_fixture(
            SigningProduct::DarwinTechnician,
            (0, 10),
            (2, 25),
            (25, 35),
            (35, 45),
            (45, 55),
        );
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::DarwinTechnician,
                &run,
                COMMIT_A,
                true,
                &jobs,
                &artifacts,
                now,
            ),
            ProductDiscovery::Candidate(cand) if cand.product == SigningProduct::DarwinTechnician
        ));

        // 2. DarwinTechnician REJECTS when `Attest Darwin Technician provenance` starts before
        //    `Checks verdict` completes (even though `Build orbit-agent for macOS` already finished).
        let (jobs, artifacts) = build_fixture(
            SigningProduct::DarwinTechnician,
            (0, 20),
            (2, 8),
            (19, 30),
            (30, 40),
            (40, 50),
        );
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::DarwinTechnician,
                &run,
                COMMIT_A,
                true,
                &jobs,
                &artifacts,
                now,
            ),
            ProductDiscovery::Rejected(err)
                if err.code == "macos_signing.ci_job_order_invalid"
                    && err.message.contains("attestation job")
                    && err.message.contains(CHECKS_VERDICT_JOB_NAME)
        ));

        // 3. DarwinTechnician REJECTS when `Attest Darwin Technician provenance` starts before
        //    `Build orbit-agent for macOS` completes (even though `Checks verdict` already finished).
        let (jobs, artifacts) = build_fixture(
            SigningProduct::DarwinTechnician,
            (0, 10),
            (2, 25),
            (24, 35),
            (35, 45),
            (45, 55),
        );
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::DarwinTechnician,
                &run,
                COMMIT_A,
                true,
                &jobs,
                &artifacts,
                now,
            ),
            ProductDiscovery::Rejected(err)
                if err.code == "macos_signing.ci_job_order_invalid"
                    && err.message.contains("attestation job")
                    && err.message.contains(DARWIN_TECHNICIAN_CONTRACT.build_job)
        ));

        // 4. AgentStation, Commander, and OrbitApp STILL REJECT when `build_job` starts before
        //    `Checks verdict` completes (even if `attest_job` starts after both complete),
        //    and OrbitApp accepts the valid ordered DAG.
        for product in [
            SigningProduct::AgentStation,
            SigningProduct::Commander,
            SigningProduct::OrbitApp,
            SigningProduct::RemoteControl,
            SigningProduct::CommanderIos,
        ] {
            let (jobs, artifacts) =
                build_fixture(product, (0, 20), (19, 25), (25, 35), (35, 45), (45, 55));
            assert!(
                matches!(
                    verify_product_in_run(product, &run, COMMIT_A, true, &jobs, &artifacts, now),
                    ProductDiscovery::Rejected(err)
                        if err.code == "macos_signing.ci_job_order_invalid"
                            && err.message.contains("producer job")
                            && err.message.contains(CHECKS_VERDICT_JOB_NAME)
                ),
                "{product:?} must reject build_job starting before Checks verdict completed"
            );
        }
        for product in [SigningProduct::OrbitApp, SigningProduct::RemoteControl] {
            let (jobs, artifacts) =
                build_fixture(product, (0, 10), (10, 25), (25, 35), (35, 45), (45, 55));
            assert!(matches!(
                verify_product_in_run(product, &run, COMMIT_A, true, &jobs, &artifacts, now),
                ProductDiscovery::Candidate(cand) if cand.product == product
            ));
        }

        // 5. CommanderIos accepts valid ordered DAG on both `xcode-27` (GitHub-hosted) and
        //    `orbit-studio` (self-hosted in `Default` runner group), and evaluates revalidation.
        for (labels, runner_group) in [
            (vec!["xcode-27".to_owned()], "GitHub Actions"),
            (vec!["orbit-studio".to_owned()], "Default"),
        ] {
            let (mut ios_jobs, ios_artifacts) = build_fixture(
                SigningProduct::CommanderIos,
                (0, 10),
                (10, 25),
                (25, 35),
                (35, 45),
                (45, 55),
            );
            let build = ios_jobs
                .iter_mut()
                .find(|j| j.name == SigningProduct::CommanderIos.contract().build_job)
                .unwrap();
            build.labels = labels.clone();
            build.runner_group_name = Some(runner_group.to_owned());
            let verified = verify_product_in_run(
                SigningProduct::CommanderIos,
                &run,
                COMMIT_A,
                true,
                &ios_jobs,
                &ios_artifacts,
                now,
            );
            let ProductDiscovery::Candidate(cand) = verified else {
                panic!(
                    "expected CommanderIos candidate on {labels:?}/{runner_group}, got {verified:?}"
                );
            };
            assert_eq!(cand.product, SigningProduct::CommanderIos);
            assert_eq!(
                cand.artifact_name,
                format!(
                    "apple-signing-verified-commander-ios-arm64-{}-{}",
                    run.id, run.run_attempt
                )
            );
            let insp = SigningInspection {
                branch_head: COMMIT_A.into(),
                main_commits: vec![COMMIT_A.into(), COMMIT_B.into()],
                agent_station: ProductDiscovery::None,
                darwin_technician: ProductDiscovery::None,
                commander: ProductDiscovery::None,
                orbit_app: ProductDiscovery::None,
                remote_control: ProductDiscovery::None,
                commander_ios: ProductDiscovery::Candidate(cand.clone()),
                annotator: ProductDiscovery::None,
                operator: ProductDiscovery::None,
                operator_ios: ProductDiscovery::None,
                vault: ProductDiscovery::None,
                vault_ios: ProductDiscovery::None,
            };
            assert!(matches!(
                evaluate_commander_ios_revalidation(
                    insp.clone(),
                    COMMIT_A,
                    cand.run_id as u64,
                    cand.run_attempt,
                    cand.artifact_id as u64,
                ),
                PolarRevalidation::Eligible { .. }
            ));
            assert!(matches!(
                evaluate_commander_ios_revalidation(
                    insp.clone(),
                    COMMIT_B,
                    cand.run_id as u64,
                    cand.run_attempt,
                    cand.artifact_id as u64,
                ),
                PolarRevalidation::Superseded { newer_commit, .. } if newer_commit == COMMIT_A
            ));
            assert!(matches!(
                evaluate_commander_ios_revalidation(
                    insp,
                    COMMIT_A,
                    cand.run_id as u64,
                    cand.run_attempt,
                    (cand.artifact_id as u64) + 1,
                ),
                PolarRevalidation::Ineligible {
                    code: "polar.policy_violation",
                    ..
                }
            ));
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn annotator_external_repo_verification_and_idle_handling() {
        assert_eq!(SigningProduct::Annotator.repository(), ANNOTATOR_REPOSITORY);
        assert_eq!(
            SigningProduct::approved_repository("HARDIMPACTDEV/ANNOTATOR"),
            Some(ANNOTATOR_REPOSITORY)
        );
        assert!(SigningProduct::is_external_signing_repository(
            ANNOTATOR_REPOSITORY
        ));
        assert!(!SigningProduct::is_external_signing_repository(
            APPROVED_REPOSITORY
        ));
        assert!(!SigningProduct::is_external_signing_repository(
            "evil/annotator"
        ));

        // Unapproved repository is refused immediately before touching GitHub API.
        let settings = Settings::new(APPROVED_REPOSITORY, REQUIRED_CHECKS_JOB_NAME.into()).unwrap();
        let err = settings
            .inspect_signing_inputs_for_repo(
                "http://127.0.0.1:1",
                "evil/annotator",
                &SigningSettledWatermarks::default(),
            )
            .await
            .expect_err("unapproved external repo must be refused");
        assert_eq!(err, GitHubError::Invalid("signing repository"));

        // External repo with no ci.yml workflow (404) returns None cleanly without error.
        let routes_404 = axum::Router::new()
            .route(
                "/repos/hardimpactdev/annotator/commits",
                axum::routing::get(async || {
                    axum::Json(serde_json::json!([
                        { "sha": COMMIT_A, "parents": [] }
                    ]))
                }),
            )
            .route(
                "/repos/hardimpactdev/annotator/actions/workflows/ci.yml/runs",
                axum::routing::get(async || axum::http::StatusCode::NOT_FOUND),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_404 = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes_404).await.unwrap() });
        let ann_settings =
            Settings::new(ANNOTATOR_REPOSITORY, REQUIRED_CHECKS_JOB_NAME.into()).unwrap();
        let source_404 = SigningSource {
            settings: &ann_settings,
            api: &api_404,
            contents_checks_token: "cc-token",
            actions_token: "actions-token",
        };
        let idle = source_404
            .inspect(&SigningSettledWatermarks::default(), Utc::now())
            .await
            .expect("external repo without ci.yml must return None cleanly");
        assert_eq!(idle.branch_head, COMMIT_A);
        assert_eq!(idle.annotator, ProductDiscovery::None);
        assert_eq!(idle.agent_station, ProductDiscovery::None);

        // Positive verification for Annotator run from hardimpactdev/annotator + rejection when
        // run claims hardimpactdev/orbit instead of hardimpactdev/annotator.
        let now = DateTime::parse_from_rfc3339("2026-04-20T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let at = |secs: i64| now - chrono::TimeDelta::seconds(600 - secs);
        let ann_contract = SigningProduct::Annotator.contract();
        let ann_run = WorkflowRun {
            id: 77_001,
            run_number: 42,
            run_attempt: 1,
            path: SIGNING_WORKFLOW_PATH.to_owned(),
            event: "push".to_owned(),
            head_branch: Some(BRANCH.to_owned()),
            head_sha: COMMIT_A.to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            created_at: at(0),
            repository: RunRepository {
                id: 999_111,
                full_name: ANNOTATOR_REPOSITORY.to_owned(),
            },
            head_repository: Some(RunRepository {
                id: 999_111,
                full_name: ANNOTATOR_REPOSITORY.to_owned(),
            }),
        };
        let mk_job =
            |id: i64, name: &str, labels: &[&str], s: i64, e: i64, steps: &[&str]| WorkflowJob {
                id,
                run_id: ann_run.id,
                run_attempt: ann_run.run_attempt,
                head_sha: COMMIT_A.to_owned(),
                name: name.to_owned(),
                status: "completed".to_owned(),
                conclusion: Some("success".to_owned()),
                started_at: Some(at(s)),
                completed_at: Some(at(e)),
                labels: labels.iter().map(|s| (*s).to_owned()).collect(),
                runner_group_name: Some("GitHub Actions".to_owned()),
                steps: steps
                    .iter()
                    .map(|step| WorkflowStep {
                        name: (*step).to_owned(),
                        status: "completed".to_owned(),
                        conclusion: Some("success".to_owned()),
                    })
                    .collect(),
            };
        let jobs = vec![
            mk_job(1, CHECKS_VERDICT_JOB_NAME, &["ubuntu-24.04"], 0, 10, &[]),
            mk_job(2, ann_contract.build_job, &["xcode-27"], 10, 25, &[]),
            mk_job(3, ann_contract.attest_job, &["ubuntu-24.04"], 25, 35, &[]),
            mk_job(
                4,
                ann_contract.verify_job,
                &["ubuntu-24.04"],
                35,
                45,
                ann_contract.verify_steps,
            ),
            mk_job(5, REQUIRED_CHECKS_JOB_NAME, &["ubuntu-24.04"], 45, 55, &[]),
        ];
        let artifacts = vec![WorkflowArtifact {
            id: 55_001,
            name: ann_contract.verified_artifact_name(ann_run.id, ann_run.run_attempt),
            size_in_bytes: 123_456,
            expired: false,
            digest: Some(format!("sha256:{}", "a".repeat(64))),
            created_at: at(40),
            updated_at: at(41),
            expires_at: Some(now + chrono::TimeDelta::days(7)),
            workflow_run: Some(ArtifactWorkflowRun {
                id: ann_run.id,
                repository_id: ann_run.repository.id,
                head_repository_id: ann_run.repository.id,
                head_branch: Some(BRANCH.to_owned()),
                head_sha: COMMIT_A.to_owned(),
            }),
        }];
        let verified = verify_product_in_run(
            SigningProduct::Annotator,
            &ann_run,
            COMMIT_A,
            true,
            &jobs,
            &artifacts,
            now,
        );
        let ProductDiscovery::Candidate(cand) = verified else {
            panic!("expected verified Annotator candidate, got {verified:?}");
        };
        assert_eq!(cand.product, SigningProduct::Annotator);
        assert_eq!(cand.repository, ANNOTATOR_REPOSITORY);
        assert_eq!(
            cand.artifact_name,
            "apple-signing-verified-annotator-darwin-arm64-77001-1"
        );

        let mut wrong_repo_run = ann_run;
        wrong_repo_run.repository.full_name = APPROVED_REPOSITORY.to_owned();
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::Annotator,
                &wrong_repo_run,
                COMMIT_A,
                true,
                &jobs,
                &artifacts,
                now,
            ),
            ProductDiscovery::Rejected(SigningVerificationError {
                code: "macos_signing.ci_provenance_mismatch",
                ..
            })
        ));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn operator_external_repo_contract_verifies_and_handles_missing_workflow() {
        assert_eq!(
            SigningProduct::approved_repository("hardimpactdev/operator"),
            Some(OPERATOR_REPOSITORY)
        );
        assert!(SigningProduct::is_external_signing_repository(
            "hardimpactdev/operator"
        ));
        assert!(SigningProduct::is_external_signing_repository(
            "HardImpactDev/Operator"
        ));

        let op_contract = SigningProduct::Operator.contract();
        assert_eq!(op_contract.id, "operator");
        assert_eq!(op_contract.repository, OPERATOR_REPOSITORY);
        assert_eq!(
            op_contract.verified_artifact_prefix,
            "apple-signing-verified-operator-darwin-arm64"
        );
        assert_eq!(
            op_contract.build_job,
            "Apple signing inputs / Build Operator unsigned (macos-arm64)"
        );
        assert_eq!(
            op_contract.attest_job,
            "Apple signing inputs / Attest Operator unsigned provenance"
        );
        assert_eq!(
            op_contract.verify_job,
            "Apple signing inputs / Verify Operator unsigned provenance"
        );
        assert_eq!(
            op_contract.verify_steps,
            &[
                "Verify Operator provenance and bundle",
                "Upload verified Operator signing input",
                "Confirm verified Operator artifact record",
            ]
        );

        // External repo without `.github/workflows/ci.yml` (404 on runs list) returns None cleanly.
        let routes_404 = axum::Router::new()
            .route(
                "/repos/hardimpactdev/operator/commits",
                axum::routing::get(async || {
                    axum::Json(serde_json::json!([{
                        "sha": COMMIT_A,
                        "parents": []
                    }]))
                }),
            )
            .route(
                "/repos/hardimpactdev/operator/actions/workflows/ci.yml/runs",
                axum::routing::get(async || axum::http::StatusCode::NOT_FOUND),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_404 = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes_404).await.unwrap() });
        let op_settings =
            Settings::new(OPERATOR_REPOSITORY, REQUIRED_CHECKS_JOB_NAME.into()).unwrap();
        let source_404 = SigningSource {
            settings: &op_settings,
            api: &api_404,
            contents_checks_token: "cc-token",
            actions_token: "actions-token",
        };
        let idle = source_404
            .inspect(&SigningSettledWatermarks::default(), Utc::now())
            .await
            .expect("external operator repo without ci.yml must return None cleanly");
        assert_eq!(idle.branch_head, COMMIT_A);
        assert_eq!(idle.operator, ProductDiscovery::None);
        assert_eq!(idle.operator_ios, ProductDiscovery::None);
        assert_eq!(idle.annotator, ProductDiscovery::None);
        assert_eq!(idle.agent_station, ProductDiscovery::None);

        // Positive verification for Operator run from hardimpactdev/operator + rejection on repo mismatch.
        let now = DateTime::parse_from_rfc3339("2026-04-20T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let at = |secs: i64| now - chrono::TimeDelta::seconds(600 - secs);
        let op_run = WorkflowRun {
            id: 88_001,
            run_number: 51,
            run_attempt: 1,
            path: SIGNING_WORKFLOW_PATH.to_owned(),
            event: "push".to_owned(),
            head_branch: Some(BRANCH.to_owned()),
            head_sha: COMMIT_A.to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            created_at: at(0),
            repository: RunRepository {
                id: 888_222,
                full_name: OPERATOR_REPOSITORY.to_owned(),
            },
            head_repository: Some(RunRepository {
                id: 888_222,
                full_name: OPERATOR_REPOSITORY.to_owned(),
            }),
        };
        let mk_job =
            |id: i64, name: &str, labels: &[&str], s: i64, e: i64, steps: &[&str]| WorkflowJob {
                id,
                run_id: op_run.id,
                run_attempt: op_run.run_attempt,
                head_sha: COMMIT_A.to_owned(),
                name: name.to_owned(),
                status: "completed".to_owned(),
                conclusion: Some("success".to_owned()),
                started_at: Some(at(s)),
                completed_at: Some(at(e)),
                labels: labels.iter().map(|s| (*s).to_owned()).collect(),
                runner_group_name: Some("GitHub Actions".to_owned()),
                steps: steps
                    .iter()
                    .map(|step| WorkflowStep {
                        name: (*step).to_owned(),
                        status: "completed".to_owned(),
                        conclusion: Some("success".to_owned()),
                    })
                    .collect(),
            };
        let jobs = vec![
            mk_job(1, CHECKS_VERDICT_JOB_NAME, &["ubuntu-24.04"], 0, 10, &[]),
            mk_job(2, op_contract.build_job, &["xcode-27"], 10, 25, &[]),
            mk_job(3, op_contract.attest_job, &["ubuntu-24.04"], 25, 35, &[]),
            mk_job(
                4,
                op_contract.verify_job,
                &["ubuntu-24.04"],
                35,
                45,
                op_contract.verify_steps,
            ),
            mk_job(5, REQUIRED_CHECKS_JOB_NAME, &["ubuntu-24.04"], 45, 55, &[]),
        ];
        let artifacts = vec![WorkflowArtifact {
            id: 66_001,
            name: op_contract.verified_artifact_name(op_run.id, op_run.run_attempt),
            size_in_bytes: 234_567,
            expired: false,
            digest: Some(format!("sha256:{}", "b".repeat(64))),
            created_at: at(40),
            updated_at: at(41),
            expires_at: Some(now + chrono::TimeDelta::days(7)),
            workflow_run: Some(ArtifactWorkflowRun {
                id: op_run.id,
                repository_id: op_run.repository.id,
                head_repository_id: op_run.repository.id,
                head_branch: Some(BRANCH.to_owned()),
                head_sha: COMMIT_A.to_owned(),
            }),
        }];
        let verified = verify_product_in_run(
            SigningProduct::Operator,
            &op_run,
            COMMIT_A,
            true,
            &jobs,
            &artifacts,
            now,
        );
        let ProductDiscovery::Candidate(cand) = verified else {
            panic!("expected verified Operator candidate, got {verified:?}");
        };
        assert_eq!(cand.product, SigningProduct::Operator);
        assert_eq!(cand.repository, OPERATOR_REPOSITORY);
        assert_eq!(
            cand.artifact_name,
            "apple-signing-verified-operator-darwin-arm64-88001-1"
        );

        let mut wrong_repo_run = op_run.clone();
        wrong_repo_run.repository.full_name = ANNOTATOR_REPOSITORY.to_owned();
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::Operator,
                &wrong_repo_run,
                COMMIT_A,
                true,
                &jobs,
                &artifacts,
                now,
            ),
            ProductDiscovery::Rejected(SigningVerificationError {
                code: "macos_signing.ci_provenance_mismatch",
                ..
            })
        ));

        // Verify OperatorIos contract, DAG, xcode-27 acceptance, repo binding, and revalidation.
        let op_ios_contract = SigningProduct::OperatorIos.contract();
        assert_eq!(op_ios_contract.id, "operator-ios-arm64");
        assert_eq!(op_ios_contract.repository, OPERATOR_SIGNING_REPOSITORY);
        assert_eq!(
            op_ios_contract.stage_artifact_prefix,
            Some("apple-signing-stage-operator-ios-arm64")
        );
        assert_eq!(
            op_ios_contract.verified_artifact_prefix,
            "apple-signing-verified-operator-ios-arm64"
        );
        assert_eq!(
            op_ios_contract.build_job,
            "Apple signing inputs / Build Operator iOS unsigned (ios-arm64)"
        );
        assert_eq!(
            op_ios_contract.attest_job,
            "Apple signing inputs / Attest Operator iOS unsigned provenance"
        );
        assert_eq!(
            op_ios_contract.verify_job,
            "Apple signing inputs / Verify Operator iOS unsigned provenance"
        );
        assert_eq!(
            op_ios_contract.verify_steps,
            &[
                "Verify Operator iOS provenance and bundle",
                "Upload verified Operator iOS signing input",
                "Confirm verified Operator iOS artifact record",
            ]
        );
        let ios_jobs = vec![
            mk_job(1, CHECKS_VERDICT_JOB_NAME, &["ubuntu-24.04"], 0, 10, &[]),
            mk_job(2, op_ios_contract.build_job, &["xcode-27"], 10, 25, &[]),
            mk_job(
                3,
                op_ios_contract.attest_job,
                &["ubuntu-24.04"],
                25,
                35,
                &[],
            ),
            mk_job(
                4,
                op_ios_contract.verify_job,
                &["ubuntu-24.04"],
                35,
                45,
                op_ios_contract.verify_steps,
            ),
            mk_job(5, REQUIRED_CHECKS_JOB_NAME, &["ubuntu-24.04"], 45, 55, &[]),
        ];
        let ios_artifacts = vec![WorkflowArtifact {
            id: 66_002,
            name: op_ios_contract.verified_artifact_name(op_run.id, op_run.run_attempt),
            size_in_bytes: 345_678,
            expired: false,
            digest: Some(format!("sha256:{}", "c".repeat(64))),
            created_at: at(40),
            updated_at: at(41),
            expires_at: Some(now + chrono::TimeDelta::days(7)),
            workflow_run: Some(ArtifactWorkflowRun {
                id: op_run.id,
                repository_id: op_run.repository.id,
                head_repository_id: op_run.repository.id,
                head_branch: Some(BRANCH.to_owned()),
                head_sha: COMMIT_A.to_owned(),
            }),
        }];
        let verified_ios = verify_product_in_run(
            SigningProduct::OperatorIos,
            &op_run,
            COMMIT_A,
            true,
            &ios_jobs,
            &ios_artifacts,
            now,
        );
        let ProductDiscovery::Candidate(ios_cand) = verified_ios else {
            panic!("expected verified OperatorIos candidate, got {verified_ios:?}");
        };
        assert_eq!(ios_cand.product, SigningProduct::OperatorIos);
        assert_eq!(ios_cand.repository, OPERATOR_SIGNING_REPOSITORY);
        assert_eq!(
            ios_cand.artifact_name,
            "apple-signing-verified-operator-ios-arm64-88001-1"
        );

        let ios_insp = SigningInspection {
            branch_head: COMMIT_A.into(),
            main_commits: vec![COMMIT_A.into(), COMMIT_B.into()],
            agent_station: ProductDiscovery::None,
            darwin_technician: ProductDiscovery::None,
            commander: ProductDiscovery::None,
            orbit_app: ProductDiscovery::None,
            remote_control: ProductDiscovery::None,
            commander_ios: ProductDiscovery::None,
            annotator: ProductDiscovery::None,
            operator: ProductDiscovery::None,
            operator_ios: ProductDiscovery::Candidate(ios_cand.clone()),
            vault: ProductDiscovery::None,
            vault_ios: ProductDiscovery::None,
        };
        assert!(matches!(
            evaluate_ios_product_revalidation(
                SigningProduct::OperatorIos,
                ios_insp.clone(),
                COMMIT_A,
                ios_cand.run_id as u64,
                ios_cand.run_attempt,
                ios_cand.artifact_id as u64,
            ),
            PolarRevalidation::Eligible { .. }
        ));
        assert!(matches!(
            evaluate_ios_product_revalidation(
                SigningProduct::OperatorIos,
                ios_insp.clone(),
                COMMIT_B,
                ios_cand.run_id as u64,
                ios_cand.run_attempt,
                ios_cand.artifact_id as u64,
            ),
            PolarRevalidation::Superseded { newer_commit, .. } if newer_commit == COMMIT_A
        ));
        assert!(matches!(
            evaluate_ios_product_revalidation(
                SigningProduct::Operator,
                ios_insp,
                COMMIT_A,
                ios_cand.run_id as u64,
                ios_cand.run_attempt,
                ios_cand.artifact_id as u64,
            ),
            PolarRevalidation::Ineligible {
                code: "polar.policy_violation",
                ..
            }
        ));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn vault_ios_external_repo_contract_verifies_and_handles_missing_workflow() {
        assert_eq!(
            SigningProduct::approved_repository("hardimpactdev/vault"),
            Some(VAULT_SIGNING_REPOSITORY)
        );
        assert!(SigningProduct::is_external_signing_repository(
            "hardimpactdev/vault"
        ));
        assert!(SigningProduct::is_external_signing_repository(
            "HardImpactDev/Vault"
        ));

        let vault_contract = SigningProduct::VaultIos.contract();
        assert_eq!(vault_contract.id, "vault-ios-arm64");
        assert_eq!(vault_contract.repository, VAULT_SIGNING_REPOSITORY);
        assert_eq!(
            vault_contract.stage_artifact_prefix,
            Some("apple-signing-stage-vault-ios-arm64")
        );
        assert_eq!(
            vault_contract.verified_artifact_prefix,
            "apple-signing-verified-vault-ios-arm64"
        );
        assert_eq!(
            vault_contract.build_job,
            "Apple signing inputs / Build Vault iOS unsigned (ios-arm64)"
        );
        assert_eq!(
            vault_contract.attest_job,
            "Apple signing inputs / Attest Vault iOS unsigned provenance"
        );
        assert_eq!(
            vault_contract.verify_job,
            "Apple signing inputs / Verify Vault iOS unsigned provenance"
        );
        assert_eq!(
            vault_contract.verify_steps,
            &[
                "Verify Vault iOS provenance and bundle",
                "Upload verified Vault iOS signing input",
                "Confirm verified Vault iOS artifact record",
            ]
        );

        // External repo without `.github/workflows/ci.yml` (404 on runs list) returns None cleanly.
        let routes_404 = axum::Router::new()
            .route(
                "/repos/hardimpactdev/vault/commits",
                axum::routing::get(async || {
                    axum::Json(serde_json::json!([{
                        "sha": COMMIT_A,
                        "parents": []
                    }]))
                }),
            )
            .route(
                "/repos/hardimpactdev/vault/actions/workflows/ci.yml/runs",
                axum::routing::get(async || axum::http::StatusCode::NOT_FOUND),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_404 = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes_404).await.unwrap() });
        let vault_settings =
            Settings::new(VAULT_SIGNING_REPOSITORY, REQUIRED_CHECKS_JOB_NAME.into()).unwrap();
        let source_404 = SigningSource {
            settings: &vault_settings,
            api: &api_404,
            contents_checks_token: "cc-token",
            actions_token: "actions-token",
        };
        let idle = source_404
            .inspect(&SigningSettledWatermarks::default(), Utc::now())
            .await
            .expect("external vault repo without ci.yml must return None cleanly");
        assert_eq!(idle.branch_head, COMMIT_A);
        assert_eq!(idle.vault_ios, ProductDiscovery::None);
        assert_eq!(idle.operator_ios, ProductDiscovery::None);
        assert_eq!(idle.commander_ios, ProductDiscovery::None);

        let now = DateTime::parse_from_rfc3339("2026-04-20T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let at = |secs: i64| now - chrono::TimeDelta::seconds(600 - secs);
        let vault_run = WorkflowRun {
            id: 99_001,
            run_number: 71,
            run_attempt: 1,
            path: SIGNING_WORKFLOW_PATH.to_owned(),
            event: "push".to_owned(),
            head_branch: Some(BRANCH.to_owned()),
            head_sha: COMMIT_A.to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            created_at: at(0),
            repository: RunRepository {
                id: 999_333,
                full_name: VAULT_SIGNING_REPOSITORY.to_owned(),
            },
            head_repository: Some(RunRepository {
                id: 999_333,
                full_name: VAULT_SIGNING_REPOSITORY.to_owned(),
            }),
        };
        let mk_job =
            |id: i64, name: &str, labels: &[&str], s: i64, e: i64, steps: &[&str]| WorkflowJob {
                id,
                run_id: vault_run.id,
                run_attempt: vault_run.run_attempt,
                head_sha: COMMIT_A.to_owned(),
                name: name.to_owned(),
                status: "completed".to_owned(),
                conclusion: Some("success".to_owned()),
                started_at: Some(at(s)),
                completed_at: Some(at(e)),
                labels: labels.iter().map(|s| (*s).to_owned()).collect(),
                runner_group_name: Some("GitHub Actions".to_owned()),
                steps: steps
                    .iter()
                    .map(|step| WorkflowStep {
                        name: (*step).to_owned(),
                        status: "completed".to_owned(),
                        conclusion: Some("success".to_owned()),
                    })
                    .collect(),
            };
        let jobs = vec![
            mk_job(1, CHECKS_VERDICT_JOB_NAME, &["ubuntu-24.04"], 0, 10, &[]),
            mk_job(2, vault_contract.build_job, &["xcode-27"], 10, 25, &[]),
            mk_job(3, vault_contract.attest_job, &["ubuntu-24.04"], 25, 35, &[]),
            mk_job(
                4,
                vault_contract.verify_job,
                &["ubuntu-24.04"],
                35,
                45,
                vault_contract.verify_steps,
            ),
            mk_job(5, REQUIRED_CHECKS_JOB_NAME, &["ubuntu-24.04"], 45, 55, &[]),
        ];
        let artifacts = vec![WorkflowArtifact {
            id: 77_002,
            name: vault_contract.verified_artifact_name(vault_run.id, vault_run.run_attempt),
            size_in_bytes: 456_789,
            expired: false,
            digest: Some(format!("sha256:{}", "d".repeat(64))),
            created_at: at(40),
            updated_at: at(41),
            expires_at: Some(now + chrono::TimeDelta::days(7)),
            workflow_run: Some(ArtifactWorkflowRun {
                id: vault_run.id,
                repository_id: vault_run.repository.id,
                head_repository_id: vault_run.repository.id,
                head_branch: Some(BRANCH.to_owned()),
                head_sha: COMMIT_A.to_owned(),
            }),
        }];
        let verified = verify_product_in_run(
            SigningProduct::VaultIos,
            &vault_run,
            COMMIT_A,
            true,
            &jobs,
            &artifacts,
            now,
        );
        let ProductDiscovery::Candidate(cand) = verified else {
            panic!("expected verified VaultIos candidate, got {verified:?}");
        };
        assert_eq!(cand.product, SigningProduct::VaultIos);
        assert_eq!(cand.repository, VAULT_SIGNING_REPOSITORY);
        assert_eq!(
            cand.artifact_name,
            "apple-signing-verified-vault-ios-arm64-99001-1"
        );

        let mut wrong_repo_run = vault_run.clone();
        wrong_repo_run.repository.full_name = OPERATOR_SIGNING_REPOSITORY.to_owned();
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::VaultIos,
                &wrong_repo_run,
                COMMIT_A,
                true,
                &jobs,
                &artifacts,
                now,
            ),
            ProductDiscovery::Rejected(SigningVerificationError {
                code: "macos_signing.ci_provenance_mismatch",
                ..
            })
        ));

        let vault_insp = SigningInspection {
            branch_head: COMMIT_A.into(),
            main_commits: vec![COMMIT_A.into(), COMMIT_B.into()],
            agent_station: ProductDiscovery::None,
            darwin_technician: ProductDiscovery::None,
            commander: ProductDiscovery::None,
            orbit_app: ProductDiscovery::None,
            remote_control: ProductDiscovery::None,
            commander_ios: ProductDiscovery::None,
            annotator: ProductDiscovery::None,
            operator: ProductDiscovery::None,
            operator_ios: ProductDiscovery::None,
            vault: ProductDiscovery::None,
            vault_ios: ProductDiscovery::Candidate(cand.clone()),
        };
        assert!(matches!(
            evaluate_ios_product_revalidation(
                SigningProduct::VaultIos,
                vault_insp.clone(),
                COMMIT_A,
                cand.run_id as u64,
                cand.run_attempt,
                cand.artifact_id as u64,
            ),
            PolarRevalidation::Eligible { .. }
        ));
        assert!(matches!(
            evaluate_ios_product_revalidation(
                SigningProduct::VaultIos,
                vault_insp,
                COMMIT_B,
                cand.run_id as u64,
                cand.run_attempt,
                cand.artifact_id as u64,
            ),
            PolarRevalidation::Superseded { newer_commit, .. } if newer_commit == COMMIT_A
        ));
    }

    #[test]
    fn vault_macos_external_repo_contract_verifies_and_rejects_wrong_repo_or_steps() {
        let mac_contract = SigningProduct::Vault.contract();
        assert_eq!(mac_contract.id, "vault");
        assert_eq!(mac_contract.repository, VAULT_SIGNING_REPOSITORY);
        assert_eq!(
            mac_contract.stage_artifact_prefix,
            Some("apple-signing-stage-vault-darwin-arm64")
        );
        assert_eq!(
            mac_contract.verified_artifact_prefix,
            "apple-signing-verified-vault-darwin-arm64"
        );
        assert_eq!(
            mac_contract.build_job,
            "Apple signing inputs / Build Vault unsigned (macos-arm64)"
        );
        assert_eq!(
            mac_contract.attest_job,
            "Apple signing inputs / Attest Vault unsigned provenance"
        );
        assert_eq!(
            mac_contract.verify_job,
            "Apple signing inputs / Verify Vault unsigned provenance"
        );
        assert_eq!(
            mac_contract.verify_steps,
            &[
                "Verify Vault provenance and bundle",
                "Upload verified Vault signing input",
                "Confirm verified Vault artifact record",
            ]
        );

        let now = DateTime::parse_from_rfc3339("2026-04-20T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let at = |secs: i64| now - chrono::TimeDelta::seconds(600 - secs);
        let vault_run = WorkflowRun {
            id: 99_101,
            run_number: 72,
            run_attempt: 1,
            path: SIGNING_WORKFLOW_PATH.to_owned(),
            event: "push".to_owned(),
            head_branch: Some(BRANCH.to_owned()),
            head_sha: COMMIT_A.to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            created_at: at(0),
            repository: RunRepository {
                id: 999_333,
                full_name: VAULT_SIGNING_REPOSITORY.to_owned(),
            },
            head_repository: Some(RunRepository {
                id: 999_333,
                full_name: VAULT_SIGNING_REPOSITORY.to_owned(),
            }),
        };
        let mk_job =
            |id: i64, name: &str, labels: &[&str], s: i64, e: i64, steps: &[&str]| WorkflowJob {
                id,
                run_id: vault_run.id,
                run_attempt: vault_run.run_attempt,
                head_sha: COMMIT_A.to_owned(),
                name: name.to_owned(),
                status: "completed".to_owned(),
                conclusion: Some("success".to_owned()),
                started_at: Some(at(s)),
                completed_at: Some(at(e)),
                labels: labels.iter().map(|s| (*s).to_owned()).collect(),
                runner_group_name: Some("GitHub Actions".to_owned()),
                steps: steps
                    .iter()
                    .map(|step| WorkflowStep {
                        name: (*step).to_owned(),
                        status: "completed".to_owned(),
                        conclusion: Some("success".to_owned()),
                    })
                    .collect(),
            };
        let jobs = vec![
            mk_job(1, CHECKS_VERDICT_JOB_NAME, &["ubuntu-24.04"], 0, 10, &[]),
            mk_job(2, mac_contract.build_job, &["xcode-27"], 10, 25, &[]),
            mk_job(3, mac_contract.attest_job, &["ubuntu-24.04"], 25, 35, &[]),
            mk_job(
                4,
                mac_contract.verify_job,
                &["ubuntu-24.04"],
                35,
                45,
                mac_contract.verify_steps,
            ),
            mk_job(5, REQUIRED_CHECKS_JOB_NAME, &["ubuntu-24.04"], 45, 55, &[]),
        ];
        let artifacts = vec![WorkflowArtifact {
            id: 77_102,
            name: mac_contract.verified_artifact_name(vault_run.id, vault_run.run_attempt),
            size_in_bytes: 543_210,
            expired: false,
            digest: Some(format!("sha256:{}", "e".repeat(64))),
            created_at: at(40),
            updated_at: at(41),
            expires_at: Some(now + chrono::TimeDelta::days(7)),
            workflow_run: Some(ArtifactWorkflowRun {
                id: vault_run.id,
                repository_id: vault_run.repository.id,
                head_repository_id: vault_run.repository.id,
                head_branch: Some(BRANCH.to_owned()),
                head_sha: COMMIT_A.to_owned(),
            }),
        }];

        let verified = verify_product_in_run(
            SigningProduct::Vault,
            &vault_run,
            COMMIT_A,
            true,
            &jobs,
            &artifacts,
            now,
        );
        let ProductDiscovery::Candidate(cand) = verified else {
            panic!("expected verified Vault macOS candidate, got {verified:?}");
        };
        assert_eq!(cand.product, SigningProduct::Vault);
        assert_eq!(cand.repository, VAULT_SIGNING_REPOSITORY);
        assert_eq!(
            cand.artifact_name,
            "apple-signing-verified-vault-darwin-arm64-99101-1"
        );

        // Wrong repository rejected.
        let mut wrong_repo_run = vault_run.clone();
        wrong_repo_run.repository.full_name = APPROVED_REPOSITORY.to_owned();
        assert!(matches!(
            verify_product_in_run(
                SigningProduct::Vault,
                &wrong_repo_run,
                COMMIT_A,
                true,
                &jobs,
                &artifacts,
                now,
            ),
            ProductDiscovery::Rejected(SigningVerificationError {
                code: "macos_signing.ci_provenance_mismatch",
                ..
            })
        ));

        // Vault macOS is NOT a Polar iOS product.
        let vault_insp = SigningInspection {
            branch_head: COMMIT_A.into(),
            main_commits: vec![COMMIT_A.into()],
            agent_station: ProductDiscovery::None,
            darwin_technician: ProductDiscovery::None,
            commander: ProductDiscovery::None,
            orbit_app: ProductDiscovery::None,
            remote_control: ProductDiscovery::None,
            commander_ios: ProductDiscovery::None,
            annotator: ProductDiscovery::None,
            operator: ProductDiscovery::None,
            operator_ios: ProductDiscovery::None,
            vault: ProductDiscovery::Candidate(cand.clone()),
            vault_ios: ProductDiscovery::None,
        };
        assert_eq!(
            vault_insp.get(SigningProduct::Vault),
            &ProductDiscovery::Candidate(cand.clone())
        );
        assert!(matches!(
            evaluate_ios_product_revalidation(
                SigningProduct::Vault,
                vault_insp,
                COMMIT_A,
                cand.run_id as u64,
                cand.run_attempt,
                cand.artifact_id as u64,
            ),
            PolarRevalidation::Ineligible {
                code: "polar.policy_violation",
                ..
            }
        ));
    }

    #[test]
    fn signing_inspection_futures_stay_compact_on_stack() {
        let settings =
            Settings::new(APPROVED_REPOSITORY, REQUIRED_CHECKS_JOB_NAME.to_owned()).unwrap();
        let watermarks = SigningSettledWatermarks::default();

        let inspect_since =
            settings.inspect_signing_inputs_since("https://api.example", &watermarks);
        let inspect_repo = settings.inspect_signing_inputs_for_repo(
            "https://api.example",
            ANNOTATOR_REPOSITORY,
            &watermarks,
        );
        let revalidate =
            settings.revalidate_commander_ios("https://api.example", COMMIT_A, 1, 1, 1);
        let revalidate_op_ios = settings.revalidate_ios_product(
            SigningProduct::OperatorIos,
            "https://api.example",
            COMMIT_A,
            1,
            1,
            1,
        );
        let revalidate_vault_ios = settings.revalidate_ios_product(
            SigningProduct::VaultIos,
            "https://api.example",
            COMMIT_A,
            1,
            1,
            1,
        );

        // Keep top-level signing inspection futures compact so multi-step async callers and
        // 2 MiB Linux test threads never accumulate multi-kilobyte `SigningSource::inspect`
        // state machines on the stack.
        assert!(
            std::mem::size_of_val(&inspect_since) < 1024,
            "inspect_signing_inputs_since future too large: {} bytes",
            std::mem::size_of_val(&inspect_since)
        );
        assert!(
            std::mem::size_of_val(&inspect_repo) < 1024,
            "inspect_signing_inputs_for_repo future too large: {} bytes",
            std::mem::size_of_val(&inspect_repo)
        );
        assert!(
            std::mem::size_of_val(&revalidate) < 1024,
            "revalidate_commander_ios future too large: {} bytes",
            std::mem::size_of_val(&revalidate)
        );
        assert!(
            std::mem::size_of_val(&revalidate_op_ios) < 1024,
            "revalidate_ios_product(OperatorIos) future too large: {} bytes",
            std::mem::size_of_val(&revalidate_op_ios)
        );
        assert!(
            std::mem::size_of_val(&revalidate_vault_ios) < 1024,
            "revalidate_ios_product(VaultIos) future too large: {} bytes",
            std::mem::size_of_val(&revalidate_vault_ios)
        );
    }
}

//! Fail-closed GitHub CI provenance verification and bounded artifact download for automated
//! Hub macOS release signing and iOS device delivery.
//!
//! Aligns strictly with `.github/workflows/ci.yml`, `.github/workflows/apple-signing-inputs.yml`,
//! and `tools/ci-plan/apple_signing_plan.py`:
//! - Only a completed, successful latest run and latest attempt of `.github/workflows/ci.yml`
//!   triggered by a `push` to protected `refs/heads/main` on `hardimpactdev/orbit`.
//! - Only commits on the current first-parent `refs/heads/main` ancestry.
//! - Independent positive verification of `Checks verdict`, `Required checks`, the macOS build
//!   producer job (GitHub-hosted `xcode-27` or an operator-configured repo-level self-hosted macOS
//!   runner label from `ORBIT_MACOS_BUILD_RUNNER_LABELS` in the `Default` runner group), the
//!   isolated no-checkout attestation job, and the isolated no-checkout verification job (including
//!   its exact required `verify_steps`) in the SAME `(run_id, run_attempt)`, with `Checks verdict`,
//!   `Required checks`, attestation, and verification strictly on GitHub-hosted runners.
//! - Consumes ONLY the final verified artifact `apple-signing-verified-<target>-<run_id>-<run_attempt>`
//!   uploaded by the isolated verification job (never `apple-signing-stage-*` or `release-*`),
//!   with non-expired status, immutable `sha256:` digest, exact `workflow_run` binding, and
//!   timestamps bounded within `verify_job.started_at..=verify_job.completed_at`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use data_encoding::HEXLOWER;
use laravel::http::client::reqwest::Method;
use orbit_hub_core::api::constant_time_eq;
use orbit_hub_core::macos_signing::APPROVED_REPOSITORY;
use orbit_hub_core::release_pipelines::{PipelineKind, ReleasePipeline};
use orbit_proto::ios_delivery::MAX_UNSIGNED_ARCHIVE_BYTES;
use orbit_proto::macos_signing::{MAX_ARCHIVE_BYTES, Sha256Hex};
use reqwest::{Client, Response, StatusCode, Url, header};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use zeroize::Zeroizing;

use super::super::checks::{RequiredCheckState, check_runs, valid_sha};
use super::super::repository::{CANDIDATES, Commit};
use super::super::{GitHubError, PAGE_SIZE, PAGES, Result, ok_json, request, send};
use super::{BRANCH, Settings, token};

/// Canonical workflow path permitted to produce automated Apple signing inputs.
pub const SIGNING_WORKFLOW_PATH: &str = ".github/workflows/ci.yml";

/// Workflow filename segment used for GitHub's `/actions/workflows/{id}/runs` API.
#[cfg(test)]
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

/// Environment variable specifying comma-separated allowed repo-level self-hosted runner labels
/// for macOS unsigned build jobs (in the `Default` runner group). Empty by default so open-source
/// deployments only accept GitHub-hosted `xcode-27` unless an operator opts into specific labels.
pub const ENV_MACOS_BUILD_RUNNER_LABELS: &str = "ORBIT_MACOS_BUILD_RUNNER_LABELS";

#[cfg(test)]
std::thread_local! {
    static TEST_SELF_HOSTED_MACOS_BUILD_LABELS: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn with_test_self_hosted_macos_build_labels<T>(labels: &[&str], f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_SELF_HOSTED_MACOS_BUILD_LABELS.with(|cell| *cell.borrow_mut() = None);
        }
    }
    TEST_SELF_HOSTED_MACOS_BUILD_LABELS.with(|cell| {
        *cell.borrow_mut() = Some(labels.iter().map(|s| (*s).to_owned()).collect());
    });
    let _reset = Reset;
    f()
}

fn parse_runner_label_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Returns the operator-configured self-hosted macOS build runner labels from
/// [`ENV_MACOS_BUILD_RUNNER_LABELS`]. Returns an empty list by default.
#[must_use]
pub fn configured_self_hosted_macos_build_labels() -> Vec<String> {
    #[cfg(test)]
    if let Some(overridden) = TEST_SELF_HOSTED_MACOS_BUILD_LABELS.with(|cell| cell.borrow().clone())
    {
        return overridden;
    }
    std::env::var(ENV_MACOS_BUILD_RUNNER_LABELS)
        .ok()
        .map(|raw| parse_runner_label_list(&raw))
        .unwrap_or_default()
}

/// Allowed GitHub-hosted runner labels for isolated Linux gate/attest/verify jobs.
const HOSTED_LINUX_LABELS: &[&str] = &["ubuntu-24.04"];

#[derive(Clone, Copy)]
enum RunnerPolicy<'a> {
    /// Strictly GitHub-hosted runner in the `GitHub Actions` runner group.
    Hosted(&'static [&'static str]),
    /// Either GitHub-hosted `xcode-27` (`GitHub Actions` group), an operator-configured
    /// repo-level self-hosted Mac runner label in the `Default` runner group, or an explicit
    /// pipeline-configured label in `allowed_build_runner_labels`.
    MacOsBuild(&'a [String]),
}

/// Closed set of Orbit products enabled for production automatic Hub macOS signing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SigningProduct {
    /// Agent Station (`Conn Server.app`, `.zip`).
    AgentStation,
    /// Darwin Technician standalone arm64 `orbit-agent` (`.tar.gz`).
    DarwinTechnician,
    /// Conn Desktop (`Conn.app`, `.zip`).
    Commander,
    /// Orbit macOS menu-bar app (`Orbit.app`, `.zip`).
    OrbitApp,
    /// Orbit Remote Control.app with its sealed helper.
    RemoteControl,
}

/// Static CI workflow correlation contract for one [`SigningProduct`], matching
/// `tools/ci-plan/apple_signing_plan.py` and `.github/workflows/apple-signing-inputs.yml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProductContract {
    /// Stable product identifier used in keys, audit logs, and diagnostics.
    pub id: &'static str,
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
    /// Exact readiness step for a non-eligible unpinned CEF bootstrap.
    pub unpinned_bootstrap_step: Option<&'static str>,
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
    verified_artifact_prefix: "apple-signing-verified-conn-server-darwin-arm64",
    stage_artifact_prefix: Some("apple-signing-stage-conn-server-darwin-arm64"),
    build_job: "Apple signing inputs / Build Conn Server unsigned (macos-arm64)",
    attest_job: "Apple signing inputs / Attest Conn Server unsigned provenance",
    verify_job: "Apple signing inputs / Verify Conn Server unsigned provenance",
    verify_steps: &[
        "Verify Conn Server provenance and manifest",
        "Upload verified Conn Server signing input",
        "Confirm verified Conn Server artifact record",
    ],
    unpinned_bootstrap_step: None,
    build_job_implies_signing_intent: true,
    build_after_checks_verdict: true,
    max_outer_zip_bytes: MAX_ARCHIVE_BYTES + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: MAX_ARCHIVE_BYTES,
};

const DARWIN_TECHNICIAN_CONTRACT: ProductContract = ProductContract {
    id: "darwin-technician",
    verified_artifact_prefix: "apple-signing-verified-agent-darwin-arm64",
    // `release-orbit-agent-darwin-arm64` also exists on historical commits predating
    // `apple-signing-inputs.yml`, so only signing-specific jobs/artifacts imply signing intent.
    stage_artifact_prefix: None,
    build_job: "Build orbit-agent for macOS",
    attest_job: "Apple signing inputs / Attest Orbit Agent provenance",
    verify_job: "Apple signing inputs / Verify Orbit Agent provenance",
    verify_steps: &[
        "Verify Orbit Agent provenance and archive",
        "Upload verified Orbit Agent signing input",
        "Confirm verified Orbit Agent artifact record",
    ],
    unpinned_bootstrap_step: None,
    build_job_implies_signing_intent: false,
    build_after_checks_verdict: false,
    max_outer_zip_bytes: MAX_ARCHIVE_BYTES + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: MAX_ARCHIVE_BYTES,
};

/// Step inside `Verify Conn unsigned provenance` that positively authorizes signing ONLY for
/// verified builds carrying the approved matching signed CEF release tuple (`cef_pin_status == "pinned"`).
pub const COMMANDER_AUTHORIZE_STEP_NAME: &str = "Authorize pinned Conn signing input";

/// Step inside `Verify Conn unsigned provenance` recorded ONLY for non-eligible
/// `unpinned-bootstrap` builds (before a fixed CEF prerelease exists), with Authorize/Upload/Confirm
/// skipped and zero verified Conn artifacts uploaded.
pub const COMMANDER_UNPINNED_BOOTSTRAP_STEP_NAME: &str = "Record unpinned Conn bootstrap readiness";

const COMMANDER_CONTRACT: ProductContract = ProductContract {
    id: "commander",
    verified_artifact_prefix: "apple-signing-verified-conn-darwin-arm64",
    stage_artifact_prefix: Some("apple-signing-stage-conn-darwin-arm64"),
    build_job: "Apple signing inputs / Build Conn unsigned (macos-arm64)",
    attest_job: "Apple signing inputs / Attest Conn unsigned provenance",
    verify_job: "Apple signing inputs / Verify Conn unsigned provenance",
    verify_steps: &[
        "Verify Conn provenance and bundle",
        COMMANDER_AUTHORIZE_STEP_NAME,
        "Upload verified Conn signing input",
        "Confirm verified Conn artifact record",
    ],
    unpinned_bootstrap_step: Some(COMMANDER_UNPINNED_BOOTSTRAP_STEP_NAME),
    build_job_implies_signing_intent: true,
    build_after_checks_verdict: true,
    max_outer_zip_bytes: MAX_ARCHIVE_BYTES + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: MAX_ARCHIVE_BYTES,
};

// The names that runs of commits before the workflow renames carry. The live workflow never writes them.
const LEGACY_AGENT_STATION_CONTRACT: ProductContract = ProductContract {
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
    ..AGENT_STATION_CONTRACT
};

const LEGACY_DARWIN_TECHNICIAN_CONTRACT: ProductContract = ProductContract {
    verified_artifact_prefix: "apple-signing-verified-technician-darwin-arm64",
    attest_job: "Apple signing inputs / Attest Darwin Technician provenance",
    verify_job: "Apple signing inputs / Verify Darwin Technician provenance",
    verify_steps: &[
        "Verify Darwin Technician provenance and archive",
        "Upload verified Darwin Technician signing input",
        "Confirm verified Darwin Technician artifact record",
    ],
    ..DARWIN_TECHNICIAN_CONTRACT
};

const LEGACY_COMMANDER_CONTRACT: ProductContract = ProductContract {
    verified_artifact_prefix: "apple-signing-verified-commander-darwin-arm64",
    stage_artifact_prefix: Some("apple-signing-stage-commander-darwin-arm64"),
    build_job: "Apple signing inputs / Build Commander unsigned (macos-arm64)",
    attest_job: "Apple signing inputs / Attest Commander unsigned provenance",
    verify_job: "Apple signing inputs / Verify Commander unsigned provenance",
    verify_steps: &[
        "Verify Commander provenance and bundle",
        "Authorize pinned Commander signing input",
        "Upload verified Commander signing input",
        "Confirm verified Commander artifact record",
    ],
    unpinned_bootstrap_step: Some("Record unpinned Commander bootstrap readiness"),
    ..COMMANDER_CONTRACT
};

const ORBIT_APP_CONTRACT: ProductContract = ProductContract {
    id: "orbit-app",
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
    unpinned_bootstrap_step: None,
    build_job_implies_signing_intent: true,
    build_after_checks_verdict: true,
    max_outer_zip_bytes: MAX_ARCHIVE_BYTES + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: MAX_ARCHIVE_BYTES,
};

const REMOTE_CONTROL_CONTRACT: ProductContract = ProductContract {
    id: "remote-control",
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
    unpinned_bootstrap_step: None,
    build_job_implies_signing_intent: true,
    build_after_checks_verdict: true,
    max_outer_zip_bytes: MAX_ARCHIVE_BYTES + OUTER_ZIP_OVERHEAD_BYTES,
    max_inner_payload_bytes: MAX_ARCHIVE_BYTES,
};

impl SigningProduct {
    /// All closed products eligible for production automatic Hub macOS signing, in deterministic
    /// order.
    pub const ALL: [Self; 5] = [
        Self::AgentStation,
        Self::DarwinTechnician,
        Self::Commander,
        Self::OrbitApp,
        Self::RemoteControl,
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
        }
    }

    // The complete older generation of names, for the products whose CI names changed.
    const fn legacy_contract(self) -> Option<&'static ProductContract> {
        match self {
            Self::AgentStation => Some(&LEGACY_AGENT_STATION_CONTRACT),
            Self::DarwinTechnician => Some(&LEGACY_DARWIN_TECHNICIAN_CONTRACT),
            Self::Commander => Some(&LEGACY_COMMANDER_CONTRACT),
            Self::OrbitApp | Self::RemoteControl => None,
        }
    }

    /// Stable machine-readable product identifier.
    #[must_use]
    pub const fn id(self) -> &'static str {
        self.contract().id
    }

    /// Parses a built-in product from its stable identifier.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id() == id)
    }
}

/// Owned CI workflow correlation contract for one release pipeline (either a built-in Orbit
/// [`SigningProduct`] or a configured [`ReleasePipeline`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiPipelineContract {
    pub id: String,
    pub repository: String,
    pub branch: String,
    pub workflow_path: String,
    pub gate_jobs: Vec<String>,
    pub build_job: String,
    pub attest_job: String,
    pub verify_job: String,
    pub verify_steps: Vec<String>,
    pub verified_artifact_prefix: String,
    pub stage_artifact_prefix: Option<String>,
    pub unpinned_bootstrap_step: Option<String>,
    pub build_job_implies_signing_intent: bool,
    pub build_after_checks_verdict: bool,
    pub allowed_build_runner_labels: Vec<String>,
    pub max_outer_zip_bytes: u64,
    pub max_inner_payload_bytes: u64,
    /// The older generation of job, step and artifact names that historical runs carry.
    pub legacy: Option<Box<CiPipelineContract>>,
    pub builtin_product: Option<SigningProduct>,
}

impl CiPipelineContract {
    fn from_static_contract(
        product: SigningProduct,
        contract: &ProductContract,
        legacy: Option<Box<Self>>,
    ) -> Self {
        Self {
            id: contract.id.to_owned(),
            repository: APPROVED_REPOSITORY.to_owned(),
            branch: BRANCH.to_owned(),
            workflow_path: SIGNING_WORKFLOW_PATH.to_owned(),
            gate_jobs: vec![
                CHECKS_VERDICT_JOB_NAME.to_owned(),
                REQUIRED_CHECKS_JOB_NAME.to_owned(),
            ],
            build_job: contract.build_job.to_owned(),
            attest_job: contract.attest_job.to_owned(),
            verify_job: contract.verify_job.to_owned(),
            verify_steps: contract
                .verify_steps
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            verified_artifact_prefix: contract.verified_artifact_prefix.to_owned(),
            stage_artifact_prefix: contract.stage_artifact_prefix.map(str::to_owned),
            unpinned_bootstrap_step: contract.unpinned_bootstrap_step.map(str::to_owned),
            build_job_implies_signing_intent: contract.build_job_implies_signing_intent,
            build_after_checks_verdict: contract.build_after_checks_verdict,
            allowed_build_runner_labels: Vec::new(),
            max_outer_zip_bytes: contract.max_outer_zip_bytes,
            max_inner_payload_bytes: contract.max_inner_payload_bytes,
            legacy,
            builtin_product: Some(product),
        }
    }

    /// Builds an owned [`CiPipelineContract`] from a built-in Orbit [`SigningProduct`].
    #[must_use]
    pub fn from_product(product: SigningProduct) -> Self {
        let legacy = product
            .legacy_contract()
            .map(|contract| Box::new(Self::from_static_contract(product, contract, None)));
        Self::from_static_contract(product, product.contract(), legacy)
    }

    /// Builds an owned [`CiPipelineContract`] from a validated Hub [`ReleasePipeline`].
    #[must_use]
    pub fn from_release_pipeline(pipeline: &ReleasePipeline) -> Self {
        let default_max = match pipeline.kind {
            PipelineKind::IosDevice => MAX_UNSIGNED_ARCHIVE_BYTES,
            _ => MAX_ARCHIVE_BYTES,
        };
        let max_inner = pipeline
            .source
            .max_inner_payload_bytes
            .unwrap_or(default_max)
            .min(default_max);
        Self {
            id: pipeline.id.as_str().to_owned(),
            repository: pipeline.source.repository.clone(),
            branch: pipeline.source.branch.clone(),
            workflow_path: pipeline.source.workflow_path.clone(),
            gate_jobs: pipeline.source.gate_jobs.clone(),
            build_job: pipeline.source.build_job.clone(),
            attest_job: pipeline.source.attest_job.clone(),
            verify_job: pipeline.source.verify_job.clone(),
            verify_steps: pipeline.source.verify_steps.clone(),
            verified_artifact_prefix: pipeline.source.verified_artifact_prefix.clone(),
            stage_artifact_prefix: pipeline.source.stage_artifact_prefix.clone(),
            unpinned_bootstrap_step: pipeline.source.unpinned_bootstrap_step.clone(),
            build_job_implies_signing_intent: pipeline.source.build_job_implies_signing_intent,
            build_after_checks_verdict: pipeline.source.build_after_checks_verdict,
            allowed_build_runner_labels: pipeline.source.allowed_build_runner_labels.clone(),
            max_outer_zip_bytes: max_inner.saturating_add(OUTER_ZIP_OVERHEAD_BYTES),
            max_inner_payload_bytes: max_inner,
            legacy: None,
            builtin_product: None,
        }
    }

    /// Exact GitHub Actions verified artifact name bound to `(run_id, run_attempt)`.
    #[must_use]
    pub fn verified_artifact_name(&self, run_id: i64, run_attempt: u32) -> String {
        format!("{}-{run_id}-{run_attempt}", self.verified_artifact_prefix)
    }

    fn contracts(&self) -> impl Iterator<Item = &Self> {
        std::iter::once(self).chain(self.legacy.as_deref())
    }

    fn owns_artifact(&self, name: &str) -> bool {
        matches_prefix(name, &self.verified_artifact_prefix)
            || self
                .stage_artifact_prefix
                .as_deref()
                .is_some_and(|prefix| matches_prefix(name, prefix))
    }

    fn has_distinct_evidence(
        &self,
        other: &Self,
        jobs: &[WorkflowJob],
        artifacts: &[WorkflowArtifact],
    ) -> bool {
        if artifacts.iter().any(|a| self.owns_artifact(&a.name)) {
            return true;
        }
        jobs.iter().any(|job| {
            if job.name == self.build_job {
                return self.build_job != other.build_job;
            }
            if job.name == self.attest_job {
                return self.attest_job != other.attest_job;
            }
            if self.verify_job == other.verify_job {
                return false;
            }
            job.name == self.verify_job
                || (job.name == other.verify_job
                    && job.steps.iter().any(|step| {
                        self.verify_steps.iter().any(|s| s == &step.name)
                            || self.unpinned_bootstrap_step.as_deref() == Some(step.name.as_str())
                    }))
        })
    }
}

/// Verified immutable GitHub Actions signing-input candidate with full CI provenance evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCiSigningInput {
    pub pipeline_id: String,
    pub product: Option<SigningProduct>,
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

impl VerifiedCiSigningInput {
    /// Returns the built-in Orbit [`SigningProduct`] when this candidate came from a built-in
    /// contract.
    #[must_use]
    pub const fn builtin_product(&self) -> Option<SigningProduct> {
        self.product
    }

    /// Returns whether this candidate matches `contract` (or its complete legacy generation).
    #[must_use]
    pub fn matches_contract(&self, contract: &CiPipelineContract) -> bool {
        self.pipeline_id == contract.id
            && self.repository.eq_ignore_ascii_case(&contract.repository)
            && self.workflow_path == contract.workflow_path
            && contract.contracts().any(|c| {
                self.producer_job_name == c.build_job
                    && self.attest_job_name == c.attest_job
                    && self.verify_job_name == c.verify_job
                    && self.artifact_name == c.verified_artifact_name(self.run_id, self.run_attempt)
            })
    }

    #[cfg(test)]
    fn matches_signing_contract(&self) -> bool {
        self.product.is_some_and(|product| {
            self.matches_contract(&CiPipelineContract::from_product(product))
        })
    }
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
#[expect(
    clippy::large_enum_variant,
    reason = "ProductDiscovery lives inside SigningInspection's heap-allocated BTreeMap; keeping Candidate unboxed preserves direct pattern matching across callers"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProductDiscovery {
    /// No commit in the bounded `main` history window produced signing inputs for this product.
    None,
    /// Latest verified immutable CI signing input ready for bounded download and Hub signing.
    Candidate(VerifiedCiSigningInput),
    /// A signing candidate failed provenance, job, run/attempt, or artifact verification.
    Rejected(SigningVerificationError),
}

static NONE_DISCOVERY: ProductDiscovery = ProductDiscovery::None;

/// Combined per-pipeline signing discovery snapshot from one branch inspection pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigningInspection {
    pub branch_head: String,
    /// Ordered first-parent commits on the inspected branch, newest first (`[0] == branch_head`).
    /// Used to prove whether the signing node's running Technician revision equals or descends
    /// from a verified commit on protected `main`.
    pub main_commits: Vec<String>,
    pub discoveries: BTreeMap<String, ProductDiscovery>,
}

impl SigningInspection {
    /// Creates an empty inspection for `(branch_head, main_commits)`.
    #[must_use]
    pub fn new(branch_head: String, main_commits: Vec<String>) -> Self {
        Self {
            branch_head,
            main_commits,
            discoveries: BTreeMap::new(),
        }
    }

    /// Builder helper to insert one pipeline discovery.
    #[must_use]
    pub fn with_discovery(
        mut self,
        pipeline_id: impl Into<String>,
        discovery: ProductDiscovery,
    ) -> Self {
        self.discoveries.insert(pipeline_id.into(), discovery);
        self
    }

    /// Returns the discovery result for `pipeline_id` (or [`ProductDiscovery::None`] if absent).
    #[must_use]
    pub fn get(&self, pipeline_id: &str) -> &ProductDiscovery {
        self.discoveries.get(pipeline_id).unwrap_or(&NONE_DISCOVERY)
    }

    /// Returns the discovery result for built-in Orbit `product`.
    #[must_use]
    pub fn get_product(&self, product: SigningProduct) -> &ProductDiscovery {
        self.get(product.id())
    }

    /// Returns `true` when `commit` appears on the inspected first-parent branch history.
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

/// Result of revalidating one CI-artifact pipeline candidate before prepare or deliver dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineRevalidation {
    /// Exact `(source_commit, ci_run_id, ci_run_attempt, ci_artifact_id)` remains the latest
    /// verified candidate for `pipeline_id` on current first-parent branch history.
    Eligible {
        inspection: Box<SigningInspection>,
        candidate: Box<VerifiedCiSigningInput>,
    },
    /// A strictly newer verified commit superseded `source_commit` for `pipeline_id`.
    Superseded {
        newer_commit: String,
        inspection: Box<SigningInspection>,
    },
    /// The candidate is no longer eligible (off branch, run/attempt/artifact changed, or rejected).
    Ineligible { code: &'static str, message: String },
}

/// Evaluates a fresh [`SigningInspection`] against a configured pipeline candidate.
#[must_use]
pub fn evaluate_pipeline_revalidation(
    inspection: SigningInspection,
    pipeline_id: &str,
    source_commit: &str,
    ci_run_id: u64,
    ci_run_attempt: u32,
    ci_artifact_id: u64,
) -> PipelineRevalidation {
    use orbit_proto::ios_delivery::error_code::POLICY_VIOLATION;

    if !inspection.contains_on_main(source_commit) {
        return PipelineRevalidation::Ineligible {
            code: POLICY_VIOLATION,
            message: format!(
                "commit {source_commit} is no longer on current first-parent branch history for pipeline {pipeline_id}"
            ),
        };
    }

    match inspection.get(pipeline_id).clone() {
        ProductDiscovery::Candidate(latest) => {
            if latest.source_commit == source_commit {
                let latest_run_id = u64::try_from(latest.run_id).unwrap_or(0);
                let latest_artifact_id = u64::try_from(latest.artifact_id).unwrap_or(0);
                if latest_run_id == ci_run_id
                    && latest.run_attempt == ci_run_attempt
                    && latest_artifact_id == ci_artifact_id
                {
                    PipelineRevalidation::Eligible {
                        inspection: Box::new(inspection),
                        candidate: Box::new(latest),
                    }
                } else {
                    PipelineRevalidation::Ineligible {
                        code: POLICY_VIOLATION,
                        message: format!(
                            "commit {source_commit} latest verified run/attempt/artifact ({}/{}/{}) for pipeline {pipeline_id} no longer matches prepared ({ci_run_id}/{ci_run_attempt}/{ci_artifact_id})",
                            latest.run_id, latest.run_attempt, latest.artifact_id
                        ),
                    }
                }
            } else if inspection.is_strictly_newer_on_main(&latest.source_commit, source_commit) {
                PipelineRevalidation::Superseded {
                    newer_commit: latest.source_commit,
                    inspection: Box::new(inspection),
                }
            } else {
                PipelineRevalidation::Ineligible {
                    code: POLICY_VIOLATION,
                    message: format!(
                        "commit {source_commit} is no longer verified for pipeline {pipeline_id} (latest verified is {})",
                        latest.source_commit
                    ),
                }
            }
        }
        ProductDiscovery::Rejected(err) => PipelineRevalidation::Ineligible {
            code: err.code,
            message: err.message,
        },
        ProductDiscovery::None => PipelineRevalidation::Ineligible {
            code: POLICY_VIOLATION,
            message: format!(
                "commit {source_commit} no longer has a verified CI signing artifact for pipeline {pipeline_id}"
            ),
        },
    }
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
    workflow_path: String,
    head_sha: String,
    run_id: i64,
    run_attempt: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunIntentFlags {
    checked_pipelines: BTreeSet<String>,
    active_pipelines: BTreeSet<String>,
}

#[derive(Default)]
struct RunIntentAttemptCache {
    order: VecDeque<RunIntentAttemptKey>,
    entries: HashMap<RunIntentAttemptKey, RunIntentFlags>,
}

impl RunIntentAttemptCache {
    fn get(&self, key: &RunIntentAttemptKey) -> Option<RunIntentFlags> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: RunIntentAttemptKey, flags: RunIntentFlags) {
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.checked_pipelines.extend(flags.checked_pipelines);
            existing.active_pipelines.extend(flags.active_pipelines);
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

/// Optional per-pipeline settled watermarks supplied from Hub SQLite state so wakes do not re-scan
/// 20 commits x 5 GitHub calls on every tick.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SigningSettledWatermarks {
    pub watermarks: BTreeMap<String, SigningWatermark>,
}

impl SigningSettledWatermarks {
    /// Creates an empty watermark map.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces a settled watermark for `pipeline_id`.
    pub fn insert(&mut self, pipeline_id: impl Into<String>, watermark: SigningWatermark) {
        self.watermarks.insert(pipeline_id.into(), watermark);
    }

    /// Returns the settled watermark for `pipeline_id`, if present.
    #[must_use]
    pub fn get(&self, pipeline_id: &str) -> Option<&SigningWatermark> {
        self.watermarks.get(pipeline_id)
    }

    /// Returns the settled watermark for built-in Orbit `product`, if present.
    #[must_use]
    pub fn for_product(&self, product: SigningProduct) -> Option<&SigningWatermark> {
        self.get(product.id())
    }
}

impl From<BTreeMap<String, SigningWatermark>> for SigningSettledWatermarks {
    fn from(watermarks: BTreeMap<String, SigningWatermark>) -> Self {
        Self { watermarks }
    }
}

impl Settings {
    /// Inspects current protected `refs/heads/main` first-parent history on `hardimpactdev/orbit`
    /// for the latest verified immutable CI signing inputs for Orbit's built-in products.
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
        if !self.matches_repository(APPROVED_REPOSITORY) {
            return Err(GitHubError::Invalid("signing repository"));
        }
        let contracts: Vec<CiPipelineContract> = SigningProduct::ALL
            .into_iter()
            .map(CiPipelineContract::from_product)
            .collect();
        self.inspect_pipelines_since(api, BRANCH, SIGNING_WORKFLOW_PATH, &contracts, watermarks)
            .await
    }

    /// Inspects first-parent history on `refs/heads/{branch}` of `self`'s repository for the
    /// latest verified immutable CI signing inputs matching `contracts` produced by
    /// `workflow_path`.
    pub async fn inspect_pipelines_since(
        &self,
        api: &str,
        branch: &str,
        workflow_path: &str,
        contracts: &[CiPipelineContract],
        watermarks: &SigningSettledWatermarks,
    ) -> Result<SigningInspection> {
        if contracts.is_empty() {
            return Err(GitHubError::Invalid("signing pipeline contracts"));
        }
        let Some(workflow_file) = workflow_path
            .strip_prefix(".github/workflows/")
            .filter(|f| !f.is_empty() && !f.contains('/'))
        else {
            return Err(GitHubError::Invalid("signing workflow path"));
        };
        let mut seen_ids = HashSet::with_capacity(contracts.len());
        for contract in contracts {
            if !self.matches_repository(&contract.repository)
                || contract.branch != branch
                || contract.workflow_path != workflow_path
                || !seen_ids.insert(contract.id.as_str())
            {
                return Err(GitHubError::Invalid("signing pipeline contract"));
            }
        }
        let contents_checks_token =
            Zeroizing::new(token(self, api, &["contents", "checks"]).await?);
        let actions_token = Zeroizing::new(token(self, api, &["actions"]).await?);
        let source = SigningSource {
            settings: self,
            api,
            branch,
            workflow_path,
            workflow_file,
            contents_checks_token: &contents_checks_token,
            actions_token: &actions_token,
        };
        source.inspect(contracts, watermarks, Utc::now()).await
    }

    /// Revalidates that `(source_commit, ci_run_id, ci_run_attempt, ci_artifact_id)` is still the
    /// latest verified CI signing input for `contract` on current first-parent branch history,
    /// refusing stale or superseded runs.
    pub async fn revalidate_pipeline(
        &self,
        api: &str,
        contract: &CiPipelineContract,
        source_commit: &str,
        ci_run_id: u64,
        ci_run_attempt: u32,
        ci_artifact_id: u64,
    ) -> Result<PipelineRevalidation> {
        let inspection = self
            .inspect_pipelines_since(
                api,
                &contract.branch,
                &contract.workflow_path,
                std::slice::from_ref(contract),
                &SigningSettledWatermarks::default(),
            )
            .await?;
        Ok(evaluate_pipeline_revalidation(
            inspection,
            &contract.id,
            source_commit,
            ci_run_id,
            ci_run_attempt,
            ci_artifact_id,
        ))
    }

    /// Downloads one verified GitHub Actions artifact ZIP for a built-in Orbit product into a
    /// private temporary file in `directory`.
    pub async fn download_signing_artifact_zip(
        &self,
        api: &str,
        candidate: &VerifiedCiSigningInput,
        directory: &Path,
    ) -> std::result::Result<DownloadedArtifactZip, ArtifactDownloadError> {
        let Some(product) = candidate.product else {
            return Err(ArtifactDownloadError::Integrity {
                code: "macos_signing.policy_violation",
                message: "candidate requires an explicit CiPipelineContract for download".into(),
            });
        };
        if !self.matches_repository(APPROVED_REPOSITORY)
            || !candidate
                .repository
                .eq_ignore_ascii_case(APPROVED_REPOSITORY)
        {
            return Err(ArtifactDownloadError::Integrity {
                code: "macos_signing.policy_violation",
                message: "refusing signing artifact download for unapproved repository".into(),
            });
        }
        let contract = CiPipelineContract::from_product(product);
        self.download_signing_artifact_zip_for_contract(api, &contract, candidate, directory)
            .await
    }

    /// Downloads one verified GitHub Actions artifact ZIP validated strictly against `contract`
    /// into a private temporary file in `directory` using a narrowly scoped `actions: read` token,
    /// safe HTTPS-only unauthenticated redirect handling, strict byte-size caps, and constant-time
    /// SHA-256 verification against GitHub's immutable artifact digest.
    pub async fn download_signing_artifact_zip_for_contract(
        &self,
        api: &str,
        contract: &CiPipelineContract,
        candidate: &VerifiedCiSigningInput,
        directory: &Path,
    ) -> std::result::Result<DownloadedArtifactZip, ArtifactDownloadError> {
        if !self.matches_repository(&contract.repository)
            || !candidate
                .repository
                .eq_ignore_ascii_case(&contract.repository)
        {
            return Err(ArtifactDownloadError::Integrity {
                code: "macos_signing.policy_violation",
                message: "refusing signing artifact download for mismatched repository".into(),
            });
        }
        if !candidate.matches_contract(contract) {
            return Err(ArtifactDownloadError::Integrity {
                code: "macos_signing.ci_artifact_provenance_mismatch",
                message: "signing artifact and producer jobs do not match one approved CI contract"
                    .into(),
            });
        }
        if candidate.artifact_id <= 0
            || candidate.artifact_size_bytes == 0
            || candidate.artifact_size_bytes > contract.max_outer_zip_bytes
        {
            return Err(ArtifactDownloadError::Integrity {
                code: "macos_signing.archive_invalid",
                message: "signing artifact ID or declared byte size is out of bounds".into(),
            });
        }

        let actions_token =
            Zeroizing::new(token(self, api, &["actions"]).await.map_err(|err| {
                ArtifactDownloadError::Unavailable(format!(
                    "mint actions:read token for artifact download: {err}"
                ))
            })?);
        download_artifact_zip_with_token(
            api,
            &self.repository.path(),
            actions_token.as_str(),
            candidate,
            contract.max_outer_zip_bytes,
            directory,
        )
        .await
    }
}

struct SigningSource<'a> {
    settings: &'a Settings,
    api: &'a str,
    branch: &'a str,
    workflow_path: &'a str,
    workflow_file: &'a str,
    contents_checks_token: &'a str,
    actions_token: &'a str,
}

impl SigningSource<'_> {
    fn repository_full_name(&self) -> String {
        format!(
            "{}/{}",
            self.settings.repository.owner, self.settings.repository.name
        )
    }

    async fn inspect(
        &self,
        contracts: &[CiPipelineContract],
        watermarks: &SigningSettledWatermarks,
        now: DateTime<Utc>,
    ) -> Result<SigningInspection> {
        let commits = self.first_parent_branch_commits().await?;
        let branch_head = commits.first().ok_or(GitHubError::Unavailable)?.clone();
        let expected_repo = self.repository_full_name();

        // Single bulk read of recent workflow pushes so unbuilt commits and already-settled
        // watermarks cost zero per-commit API calls.
        let recent_runs = self.list_branch_push_runs().await?;
        let mut latest_listed_by_commit: HashMap<String, ListedRunSummary> = HashMap::new();
        for run in &recent_runs {
            let sha = run.head_sha.to_ascii_lowercase();
            if !valid_sha(&sha)
                || !is_canonical_workflow_push(
                    run,
                    &expected_repo,
                    self.branch,
                    self.workflow_path,
                    &sha,
                )
            {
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

        let mut discoveries: BTreeMap<String, ProductDiscovery> = BTreeMap::new();
        let mut done: BTreeSet<String> = BTreeSet::new();
        let repo_path = self.settings.repository.path();

        for sha in &commits {
            if contracts
                .iter()
                .all(|c| discoveries.contains_key(&c.id) || done.contains(&c.id))
            {
                break;
            }

            let listed_summary = latest_listed_by_commit.get(sha).copied();
            let mut needed_contracts: Vec<&CiPipelineContract> = Vec::new();
            for contract in contracts {
                if discoveries.contains_key(&contract.id) || done.contains(&contract.id) {
                    continue;
                }
                if let Some(wm) = watermarks.get(&contract.id)
                    && wm.source_commit == *sha
                {
                    // Stop walking older commits past this settled watermark in all cases.
                    done.insert(contract.id.clone());
                    // Only inspect this settled commit itself if bulk `recent_runs` reveals a
                    // strictly newer run or attempt (e.g. rerun / conflict check).
                    let has_newer = listed_summary.is_some_and(|listed| {
                        (listed.run_id, listed.run_attempt) > (wm.run_id, wm.run_attempt)
                    });
                    if !has_newer {
                        continue;
                    }
                }
                needed_contracts.push(contract);
            }

            if needed_contracts.is_empty() {
                continue;
            }
            let Some(listed) = listed_summary else {
                continue;
            };

            let cache_key = RunIntentAttemptKey {
                api: self.api.to_owned(),
                repository: repo_path.clone(),
                workflow_path: self.workflow_path.to_owned(),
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
                && needed_contracts
                    .iter()
                    .all(|c| cached.checked_pipelines.contains(&c.id))
                && !needed_contracts
                    .iter()
                    .any(|c| cached.active_pipelines.contains(&c.id))
            {
                continue;
            }

            let runs_for_commit = self.list_commit_branch_push_runs(sha).await?;
            let valid_runs: Vec<WorkflowRun> = runs_for_commit
                .into_iter()
                .filter(|run| {
                    is_canonical_workflow_push(
                        run,
                        &expected_repo,
                        self.branch,
                        self.workflow_path,
                        sha,
                    )
                })
                .collect();
            if valid_runs.is_empty() {
                continue;
            }

            let latest_run = match select_latest_run(&valid_runs, sha) {
                Ok(run) => run,
                Err(err) => {
                    let active = self.runs_signing_activity(&valid_runs, contracts).await?;
                    for contract in &needed_contracts {
                        if active.contains(&contract.id) {
                            discoveries.insert(
                                contract.id.clone(),
                                ProductDiscovery::Rejected(err.clone()),
                            );
                        }
                    }
                    continue;
                }
            };

            let latest_attempt = match self
                .fetch_authoritative_latest_attempt(latest_run, &expected_repo, sha)
                .await
            {
                Ok(run) => run,
                Err(AuthoritativeAttemptError::Transport(err)) => return Err(err),
                Err(AuthoritativeAttemptError::Rejected(err)) => {
                    let active = self
                        .run_signing_activity(latest_run.id, latest_run.run_attempt, contracts)
                        .await?;
                    for contract in &needed_contracts {
                        if active.contains(&contract.id) {
                            discoveries.insert(
                                contract.id.clone(),
                                ProductDiscovery::Rejected(err.clone()),
                            );
                        }
                    }
                    continue;
                }
            };

            let jobs = self
                .list_attempt_jobs(latest_attempt.id, latest_attempt.run_attempt)
                .await?;
            let artifacts = self.list_run_artifacts(latest_attempt.id).await?;

            let mut active_ids = BTreeSet::new();
            let mut checked_ids = BTreeSet::new();
            for contract in contracts {
                checked_ids.insert(contract.id.clone());
                if has_contract_signing_intent(contract, &jobs, &artifacts) {
                    active_ids.insert(contract.id.clone());
                }
            }

            if valid_runs.len() == 1
                && latest_attempt.status == "completed"
                && let Ok(mut cache) = RUN_INTENT_CACHE.lock()
            {
                cache.insert(
                    RunIntentAttemptKey {
                        api: self.api.to_owned(),
                        repository: repo_path.clone(),
                        workflow_path: self.workflow_path.to_owned(),
                        head_sha: sha.clone(),
                        run_id: latest_attempt.id,
                        run_attempt: latest_attempt.run_attempt,
                    },
                    RunIntentFlags {
                        checked_pipelines: checked_ids,
                        active_pipelines: active_ids.clone(),
                    },
                );
            }

            let active_needed: Vec<&CiPipelineContract> = needed_contracts
                .into_iter()
                .filter(|c| active_ids.contains(&c.id))
                .collect();
            if active_needed.is_empty() {
                continue;
            }

            // Query GitHub Check Runs only when at least one active contract gates on
            // `self.settings.check` (e.g. `Required checks`).
            let needs_required_check_run = active_needed
                .iter()
                .any(|c| c.gate_jobs.iter().any(|g| g == &self.settings.check));
            let required_check_passed = if needs_required_check_run {
                let check_runs_list = check_runs(
                    self.api,
                    self.contents_checks_token,
                    &self.settings.repository,
                    sha,
                    &self.settings.check,
                )
                .await?;
                RequiredCheckState::of(&check_runs_list, sha, &self.settings.check)
                    == RequiredCheckState::Passed
            } else {
                true
            };

            for contract in active_needed {
                let discovery = verify_contract_in_run(
                    contract,
                    &latest_attempt,
                    sha,
                    &self.settings.check,
                    required_check_passed,
                    &jobs,
                    &artifacts,
                    now,
                );
                discoveries.insert(contract.id.clone(), discovery);
            }
        }

        for contract in contracts {
            discoveries
                .entry(contract.id.clone())
                .or_insert(ProductDiscovery::None);
        }

        Ok(SigningInspection {
            branch_head,
            main_commits: commits,
            discoveries,
        })
    }

    async fn first_parent_branch_commits(&self) -> Result<Vec<String>> {
        let mut rows = self
            .commits_page(&format!("refs/heads/{}", self.branch))
            .await?;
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

    async fn list_branch_push_runs(&self) -> Result<Vec<WorkflowRun>> {
        let path = format!(
            "{}/actions/workflows/{}/runs",
            self.settings.repository.path(),
            self.workflow_file
        );
        let reply = send(
            request(Method::GET, self.api, &path)
                .token(self.actions_token)
                .query([("event", "push"), ("branch", self.branch)])
                .query([("per_page", PAGE_SIZE)]),
        )
        .await?;
        let page: WorkflowRunsPage =
            serde_json::from_value(ok_json(&reply)?).map_err(|_| GitHubError::Unavailable)?;
        if page.workflow_runs.len() > PAGE_SIZE {
            return Err(GitHubError::Unavailable);
        }
        Ok(page.workflow_runs)
    }

    async fn list_commit_branch_push_runs(&self, sha: &str) -> Result<Vec<WorkflowRun>> {
        let path = format!(
            "{}/actions/workflows/{}/runs",
            self.settings.repository.path(),
            self.workflow_file
        );
        let reply = send(
            request(Method::GET, self.api, &path)
                .token(self.actions_token)
                .query([
                    ("head_sha", sha),
                    ("event", "push"),
                    ("branch", self.branch),
                ])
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
        expected_repo: &str,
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

        if current.id != listed.id
            || current.run_number != listed.run_number
            || !is_canonical_workflow_push(
                &current,
                expected_repo,
                self.branch,
                self.workflow_path,
                sha,
            )
        {
            return Err(AuthoritativeAttemptError::Rejected(
                SigningVerificationError {
                    code: "macos_signing.ci_provenance_mismatch",
                    source_commit: Some(sha.to_owned()),
                    run_id: Some(listed.id),
                    run_attempt: Some(listed.run_attempt),
                    artifact_id: None,
                    message:
                        "authoritative workflow run metadata disagreed with listed workflow push"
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
            || !is_canonical_workflow_push(
                &attempt,
                expected_repo,
                self.branch,
                self.workflow_path,
                sha,
            )
        {
            return Err(AuthoritativeAttemptError::Rejected(
                SigningVerificationError {
                    code: "macos_signing.ci_provenance_mismatch",
                    source_commit: Some(sha.to_owned()),
                    run_id: Some(current.id),
                    run_attempt: Some(current.run_attempt),
                    artifact_id: None,
                    message:
                        "workflow run attempt metadata disagreed with authoritative workflow push"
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
                        "latest workflow run {} attempt {} is not completed/success (status={:?}, conclusion={:?})",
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

    async fn runs_signing_activity(
        &self,
        runs: &[WorkflowRun],
        contracts: &[CiPipelineContract],
    ) -> Result<HashSet<String>> {
        let mut active = HashSet::new();
        for run in runs {
            active.extend(
                self.run_signing_activity(run.id, run.run_attempt, contracts)
                    .await?,
            );
            if active.len() == contracts.len() {
                break;
            }
        }
        Ok(active)
    }

    async fn run_signing_activity(
        &self,
        run_id: i64,
        run_attempt: u32,
        contracts: &[CiPipelineContract],
    ) -> Result<HashSet<String>> {
        let artifacts = self.list_run_artifacts(run_id).await?;
        let jobs = if run_attempt > 0 {
            self.list_attempt_jobs(run_id, run_attempt).await?
        } else {
            Vec::new()
        };
        Ok(contracts
            .iter()
            .filter(|contract| has_contract_signing_intent(contract, &jobs, &artifacts))
            .map(|contract| contract.id.clone())
            .collect())
    }
}

enum AuthoritativeAttemptError {
    Transport(GitHubError),
    Rejected(SigningVerificationError),
}

fn is_canonical_workflow_push(
    run: &WorkflowRun,
    expected_repo: &str,
    expected_branch: &str,
    expected_workflow_path: &str,
    expected_sha: &str,
) -> bool {
    if run.id <= 0 || run.run_number <= 0 || run.run_attempt == 0 {
        return false;
    }
    if run.path != expected_workflow_path
        || run.event != "push"
        || run.head_branch.as_deref() != Some(expected_branch)
        || !run.head_sha.eq_ignore_ascii_case(expected_sha)
    {
        return false;
    }
    if run.repository.id <= 0 || !run.repository.full_name.eq_ignore_ascii_case(expected_repo) {
        return false;
    }
    let Some(head_repo) = &run.head_repository else {
        return false;
    };
    head_repo.id == run.repository.id && head_repo.full_name.eq_ignore_ascii_case(expected_repo)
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

fn matches_prefix(name: &str, prefix: &str) -> bool {
    name == prefix
        || name
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('-'))
}

fn has_contract_signing_intent(
    root: &CiPipelineContract,
    jobs: &[WorkflowJob],
    artifacts: &[WorkflowArtifact],
) -> bool {
    root.contracts().any(|contract| {
        artifacts
            .iter()
            .any(|artifact| contract.owns_artifact(&artifact.name))
            || jobs.iter().any(|job| {
                (job.name == contract.attest_job
                    || job.name == contract.verify_job
                    || (contract.build_job_implies_signing_intent
                        && job.name == contract.build_job))
                    && !(job.status == "completed" && job.conclusion.as_deref() == Some("skipped"))
            })
    })
}

#[cfg(test)]
fn verify_product_in_run(
    product: SigningProduct,
    run: &WorkflowRun,
    sha: &str,
    required_check_passed: bool,
    jobs: &[WorkflowJob],
    artifacts: &[WorkflowArtifact],
    now: DateTime<Utc>,
) -> ProductDiscovery {
    let contract = CiPipelineContract::from_product(product);
    verify_contract_in_run(
        &contract,
        run,
        sha,
        REQUIRED_CHECKS_JOB_NAME,
        required_check_passed,
        jobs,
        artifacts,
        now,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal CI contract verification helper"
)]
fn verify_contract_in_run(
    root_contract: &CiPipelineContract,
    run: &WorkflowRun,
    sha: &str,
    check_run_name: &str,
    required_check_passed: bool,
    jobs: &[WorkflowJob],
    artifacts: &[WorkflowArtifact],
    now: DateTime<Utc>,
) -> ProductDiscovery {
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

    if !is_canonical_workflow_push(
        run,
        &root_contract.repository,
        &root_contract.branch,
        &root_contract.workflow_path,
        sha,
    ) {
        return reject(
            "macos_signing.ci_provenance_mismatch",
            None,
            format!(
                "workflow run does not match the approved branch push for {}",
                root_contract.id
            ),
        );
    }

    let contract = match root_contract.legacy.as_deref() {
        Some(legacy) if legacy.has_distinct_evidence(root_contract, jobs, artifacts) => {
            if root_contract.has_distinct_evidence(legacy, jobs, artifacts) {
                return reject(
                    "macos_signing.ci_provenance_mismatch",
                    None,
                    format!("mixed CI naming generations for {}", root_contract.id),
                );
            }
            legacy
        }
        _ => root_contract,
    };

    if contract.gate_jobs.iter().any(|g| g == check_run_name) && !required_check_passed {
        return reject(
            "macos_signing.ci_checks_unverified",
            None,
            format!(
                "GitHub Actions check run {check_run_name:?} did not pass cleanly on commit {sha}"
            ),
        );
    }

    let mut checks_verdict: Option<VerifiedJobTiming> = None;
    let mut required_checks: Option<VerifiedJobTiming> = None;
    let mut fallback_gate_id: Option<i64> = None;
    for gate_name in &contract.gate_jobs {
        let timing = match verify_unique_job(
            jobs,
            run,
            sha,
            gate_name,
            RunnerPolicy::Hosted(HOSTED_LINUX_LABELS),
            &[],
        ) {
            Ok(job) => job,
            Err(err) => return ProductDiscovery::Rejected(err),
        };
        if gate_name == CHECKS_VERDICT_JOB_NAME {
            checks_verdict = Some(timing);
        } else if gate_name == REQUIRED_CHECKS_JOB_NAME {
            required_checks = Some(timing);
        } else if fallback_gate_id.is_none() {
            fallback_gate_id = Some(timing.id);
        }
    }

    let build_job = match verify_unique_job(
        jobs,
        run,
        sha,
        &contract.build_job,
        RunnerPolicy::MacOsBuild(&contract.allowed_build_runner_labels),
        &[],
    ) {
        Ok(job) => job,
        Err(err) => return ProductDiscovery::Rejected(err),
    };
    let attest_job = match verify_unique_job(
        jobs,
        run,
        sha,
        &contract.attest_job,
        RunnerPolicy::Hosted(HOSTED_LINUX_LABELS),
        &[],
    ) {
        Ok(job) => job,
        Err(err) => return ProductDiscovery::Rejected(err),
    };
    let bootstrap = contract
        .unpinned_bootstrap_step
        .as_deref()
        .is_some_and(|step| is_clean_unpinned_bootstrap(contract, step, jobs, artifacts));
    let verify_step_refs: Vec<&str> = contract.verify_steps.iter().map(String::as_str).collect();
    let verify_job = match verify_unique_job(
        jobs,
        run,
        sha,
        &contract.verify_job,
        RunnerPolicy::Hosted(HOSTED_LINUX_LABELS),
        if bootstrap {
            &[]
        } else {
            verify_step_refs.as_slice()
        },
    ) {
        Ok(job) => job,
        Err(err) => return ProductDiscovery::Rejected(err),
    };

    // For pinned Commander builds, refuse if the mutually exclusive unpinned-bootstrap step also
    // ran/succeeded in the same verify job.
    if !bootstrap
        && let Some(bootstrap_step) = contract.unpinned_bootstrap_step.as_deref()
        && jobs.iter().any(|job| {
            job.name == contract.verify_job
                && job.steps.iter().any(|step| {
                    step.name == bootstrap_step
                        && !(step.status == "completed"
                            && step.conclusion.as_deref() == Some("skipped"))
                })
        })
    {
        return reject(
            "macos_signing.ci_verify_step_ambiguous",
            None,
            format!(
                "mutually exclusive step {:?} was not skipped on authorized run {} attempt {}",
                bootstrap_step, run.id, run.run_attempt
            ),
        );
    }

    if let Some(ref checks_verdict) = checks_verdict {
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
    if let Some(ref required_checks) = required_checks
        && required_checks.completed_at < verify_job.completed_at
    {
        return reject(
            "macos_signing.ci_job_order_invalid",
            None,
            format!(
                "gate job {:?} completed before verification job {:?} finished",
                REQUIRED_CHECKS_JOB_NAME, contract.verify_job
            ),
        );
    }

    // A verified bootstrap ends discovery without signing or scanning older commits.
    if bootstrap {
        return ProductDiscovery::None;
    }

    // Consume ONLY the final verified artifact `<prefix>-<run_id>-<run_attempt>`.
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
                    "expected verified signing artifact {expected_artifact_name:?} missing from run {} attempt {}",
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
                    "{} artifacts named {expected_artifact_name:?} exist in run {}; refusing ambiguity",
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
        || wr.head_branch.as_deref() != Some(contract.branch.as_str())
        || !wr.head_sha.eq_ignore_ascii_case(sha)
    {
        return reject(
            "macos_signing.ci_artifact_provenance_mismatch",
            Some(artifact.id),
            "signing artifact workflow_run binding does not match verified branch push".into(),
        );
    }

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
        pipeline_id: root_contract.id.clone(),
        product: root_contract.builtin_product,
        repository: root_contract.repository.clone(),
        repository_id: run.repository.id,
        source_commit: sha.to_owned(),
        workflow_path: root_contract.workflow_path.clone(),
        run_id: run.id,
        run_number: run.run_number,
        run_attempt: run.run_attempt,
        producer_job_id: build_job.id,
        producer_job_name: contract.build_job.clone(),
        attest_job_id: attest_job.id,
        attest_job_name: contract.attest_job.clone(),
        verify_job_id: verify_job.id,
        verify_job_name: contract.verify_job.clone(),
        checks_verdict_job_id: checks_verdict
            .map(|j| j.id)
            .or(fallback_gate_id)
            .unwrap_or(0),
        required_checks_job_id: required_checks
            .map(|j| j.id)
            .or(fallback_gate_id)
            .unwrap_or(0),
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
    runner_policy: RunnerPolicy<'_>,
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

/// A bootstrap must verify the bundle, skip every signing step, and record readiness.
/// The caller checks the job identity, runner and causal order for both outcomes.
fn is_clean_unpinned_bootstrap(
    contract: &CiPipelineContract,
    bootstrap_step: &str,
    jobs: &[WorkflowJob],
    artifacts: &[WorkflowArtifact],
) -> bool {
    if artifacts
        .iter()
        .any(|artifact| matches_prefix(&artifact.name, &contract.verified_artifact_prefix))
    {
        return false;
    }
    let Some(job) = jobs.iter().find(|job| job.name == contract.verify_job) else {
        return false;
    };
    let mut relevant = job.steps.iter().filter(|step| {
        contract.verify_steps.iter().any(|s| s == &step.name) || step.name == bootstrap_step
    });
    let expected = contract
        .verify_steps
        .iter()
        .enumerate()
        .map(|(i, name)| (name.as_str(), if i == 0 { "success" } else { "skipped" }))
        .chain([(bootstrap_step, "success")]);
    for (name, conclusion) in expected {
        if !relevant.next().is_some_and(|step| {
            step.name == name
                && step.status == "completed"
                && step.conclusion.as_deref() == Some(conclusion)
        }) {
            return false;
        }
    }
    relevant.next().is_none()
}

fn is_trusted_runner(job: &WorkflowJob, policy: RunnerPolicy<'_>) -> bool {
    match policy {
        RunnerPolicy::Hosted(allowed_labels) => is_trusted_hosted_runner(job, allowed_labels),
        RunnerPolicy::MacOsBuild(extra_labels) => {
            is_trusted_hosted_runner(job, HOSTED_MACOS_LABELS)
                || is_trusted_self_hosted_macos_build_runner(job, extra_labels)
                || (!extra_labels.is_empty() && is_trusted_hosted_runner_owned(job, extra_labels))
        }
    }
}

fn is_trusted_self_hosted_macos_build_runner(job: &WorkflowJob, extra_labels: &[String]) -> bool {
    let [label] = job.labels.as_slice() else {
        return false;
    };
    let allowed = configured_self_hosted_macos_build_labels();
    (allowed.iter().any(|candidate| candidate == label)
        || extra_labels.iter().any(|candidate| candidate == label))
        && job.runner_group_name.as_deref() == Some("Default")
}

fn is_trusted_hosted_runner_owned(job: &WorkflowJob, allowed_labels: &[String]) -> bool {
    if job.labels.is_empty() {
        return false;
    }
    if job
        .labels
        .iter()
        .any(|label| !allowed_labels.iter().any(|allowed| allowed == label))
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
    max_outer_zip_bytes: u64,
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
    let max_bytes = candidate.artifact_size_bytes.min(max_outer_zip_bytes);
    let max_inline = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    let initial = orbit_github_api::GitHubApi::resolve_current()
        .await
        .send(
            orbit_github_api::RequestSpec::new("release.signing.artifact", Method::GET, url)
                .bearer_token(actions_token)
                .priority(orbit_github_api::Priority::Background)
                .cache(orbit_github_api::CachePolicy::Bypass)
                .body_limit(max_inline)
                .timeout(Duration::from_secs(180)),
        )
        .await
        .map_err(|_| {
            ArtifactDownloadError::Unavailable("request GitHub artifact download".into())
        })?;

    let download = follow_artifact_redirect(&client, initial).await?;
    let declared_len = match &download {
        ArtifactDownload::Stream(response) => response.content_length(),
        ArtifactDownload::Inline(bytes) => Some(bytes.len() as u64),
    };
    if let Some(declared_len) = declared_len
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
    match download {
        ArtifactDownload::Inline(bytes) => {
            written = bytes.len() as u64;
            if written > max_bytes {
                return Err(ArtifactDownloadError::Integrity {
                    code: "macos_signing.archive_invalid",
                    message: format!("downloaded artifact ZIP exceeded bound of {max_bytes} bytes"),
                });
            }
            hasher.update(&bytes);
            out.write_all(&bytes).await.map_err(|err| {
                ArtifactDownloadError::Unavailable(format!("write downloaded artifact ZIP: {err}"))
            })?;
        }
        ArtifactDownload::Stream(mut response) => {
            while let Some(chunk) = response.chunk().await.map_err(|_| {
                ArtifactDownloadError::Unavailable("stream GitHub artifact ZIP".into())
            })? {
                written = written.saturating_add(chunk.len() as u64);
                if written > max_bytes {
                    return Err(ArtifactDownloadError::Integrity {
                        code: "macos_signing.archive_invalid",
                        message: format!(
                            "downloaded artifact ZIP exceeded bound of {max_bytes} bytes"
                        ),
                    });
                }
                hasher.update(&chunk);
                out.write_all(&chunk).await.map_err(|err| {
                    ArtifactDownloadError::Unavailable(format!(
                        "write downloaded artifact ZIP: {err}"
                    ))
                })?;
            }
        }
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

enum ArtifactDownload {
    Inline(Vec<u8>),
    Stream(Response),
}

async fn follow_artifact_redirect(
    client: &Client,
    response: orbit_github_api::Response,
) -> std::result::Result<ArtifactDownload, ArtifactDownloadError> {
    if matches!(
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
        let storage = request.send().await.map_err(|_| {
            ArtifactDownloadError::Unavailable("download artifact from signed storage URL".into())
        })?;
        return if storage.status() == StatusCode::OK {
            Ok(ArtifactDownload::Stream(storage))
        } else if storage.status().is_redirection() {
            Err(ArtifactDownloadError::Integrity {
                code: "macos_signing.ci_redirect_refused",
                message: "refusing chained redirect on GitHub artifact storage download".into(),
            })
        } else {
            Err(ArtifactDownloadError::Unavailable(format!(
                "GitHub artifact download returned HTTP {}",
                storage.status().as_u16()
            )))
        };
    }
    if response.status().is_redirection() {
        return Err(ArtifactDownloadError::Integrity {
            code: "macos_signing.ci_redirect_refused",
            message: format!(
                "unexpected redirect status {} from GitHub artifact download",
                response.status().as_u16()
            ),
        });
    }
    if response.status() == StatusCode::OK {
        Ok(ArtifactDownload::Inline(response.into_body()))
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

    fn builtin_contracts() -> Vec<CiPipelineContract> {
        SigningProduct::ALL
            .iter()
            .copied()
            .map(CiPipelineContract::from_product)
            .collect()
    }

    fn builtin_test_source<'a>(settings: &'a Settings, api: &'a str) -> SigningSource<'a> {
        SigningSource {
            settings,
            api,
            branch: BRANCH,
            workflow_path: SIGNING_WORKFLOW_PATH,
            workflow_file: SIGNING_WORKFLOW_FILE,
            contents_checks_token: "cc-token",
            actions_token: "actions-token",
        }
    }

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

    #[test]
    fn signing_names_must_form_one_complete_generation_per_product() {
        let run = serde_json::from_value(make_run(42, 4, 2, COMMIT_A)).unwrap();
        let now = Utc::now();
        for (product, old, new, target) in [
            (
                SigningProduct::AgentStation,
                "Station",
                "Conn Server",
                "conn-server-darwin-arm64",
            ),
            (
                SigningProduct::DarwinTechnician,
                "Darwin Technician",
                "Orbit Agent",
                "agent-darwin-arm64",
            ),
            (
                SigningProduct::Commander,
                "Commander",
                "Conn",
                "conn-darwin-arm64",
            ),
        ] {
            let legacy = product.legacy_contract().expect("renamed product");
            let job = |id, name: &str, steps: &[&str]| {
                let label = if id == 2 { "xcode-27" } else { "ubuntu-24.04" };
                let end = id * 10;
                serde_json::from_value(make_job(
                    id,
                    42,
                    2,
                    COMMIT_A,
                    name,
                    label,
                    end - 9,
                    end,
                    steps,
                ))
                .unwrap()
            };
            let jobs: Vec<WorkflowJob> = vec![
                job(1, CHECKS_VERDICT_JOB_NAME, &[]),
                job(2, legacy.build_job, &[]),
                job(3, legacy.attest_job, &[]),
                job(4, legacy.verify_job, legacy.verify_steps),
                job(5, REQUIRED_CHECKS_JOB_NAME, &[]),
            ];
            let artifact = |name: &str| -> WorkflowArtifact {
                serde_json::from_value(make_artifact(
                    99,
                    42,
                    COMMIT_A,
                    name,
                    2048,
                    &sample_digest(1),
                    35,
                    36,
                ))
                .unwrap()
            };
            let verify = |jobs: &[WorkflowJob], artifacts: &[WorkflowArtifact]| {
                verify_product_in_run(product, &run, COMMIT_A, true, jobs, artifacts, now)
            };
            let old_artifact = artifact(&legacy.verified_artifact_name(42, 2));
            let ProductDiscovery::Candidate(old_input) =
                verify(&jobs, std::slice::from_ref(&old_artifact))
            else {
                panic!("rejected legacy {product:?}");
            };
            assert!(old_input.matches_signing_contract());
            assert_eq!(old_input.verify_job_name, legacy.verify_job);
            if let Some(step) = legacy.unpinned_bootstrap_step {
                let mut bootstrap = jobs.clone();
                for step in &mut bootstrap[3].steps[1..] {
                    step.conclusion = Some("skipped".into());
                }
                bootstrap[3].steps.push(WorkflowStep {
                    name: step.into(),
                    status: "completed".into(),
                    conclusion: Some("success".into()),
                });
                assert!(matches!(verify(&bootstrap, &[]), ProductDiscovery::None));
            }

            let mut renamed = jobs.clone();
            for job in &mut renamed {
                job.name = job.name.replace(old, new);
                for step in &mut job.steps {
                    step.name = step.name.replace(old, new);
                }
            }
            let mut artifacts = vec![artifact(&format!("apple-signing-verified-{target}-42-2"))];
            if legacy.stage_artifact_prefix.is_some() {
                artifacts.push(artifact(&format!("apple-signing-stage-{target}-42-2")));
            }
            assert!(has_contract_signing_intent(
                &CiPipelineContract::from_product(product),
                &[],
                &artifacts
            ));
            let ProductDiscovery::Candidate(mut input) = verify(&renamed, &artifacts) else {
                panic!("rejected live {product:?}");
            };
            assert!(input.matches_signing_contract());
            // The live names are the product's own contract, never the fallback's.
            assert_eq!(input.verify_job_name, product.contract().verify_job);
            assert_eq!(input.verify_job_name, renamed[3].name);
            input.workflow_path = ".github/workflows/forged.yml".into();
            assert!(!input.matches_signing_contract());

            let rejects = |jobs: &[WorkflowJob], artifacts: &[WorkflowArtifact]| {
                assert!(
                    matches!(verify(jobs, artifacts), ProductDiscovery::Rejected(_)),
                    "{product:?}"
                );
            };
            if old != new {
                rejects(&jobs, &artifacts);
                rejects(&renamed, &[old_artifact]);
                for idx in [1, 2, 3] {
                    if jobs[idx].name != renamed[idx].name {
                        let mut mixed = renamed.clone();
                        mixed[idx].name.clone_from(&jobs[idx].name);
                        rejects(&mixed, &artifacts);
                    }
                }
                let mut mixed = renamed.clone();
                mixed[3].steps.clone_from(&jobs[3].steps);
                rejects(&mixed, &artifacts);
                let mut duplicate = renamed.clone();
                duplicate.push(jobs[2].clone());
                rejects(&duplicate, &artifacts);
            } else {
                let mut mixed = renamed.clone();
                mixed[3].name = "Apple signing inputs / Verify Conn unsigned provenance".into();
                rejects(&mixed, &artifacts);
            }
            if let Some(prefix) = legacy.stage_artifact_prefix {
                let mixed = [artifacts[0].clone(), artifact(&format!("{prefix}-42-2"))];
                rejects(&renamed, &mixed);
            }
            if product == SigningProduct::Commander {
                let mut mixed = renamed.clone();
                mixed[3].steps[1].name = legacy.verify_steps[1].into();
                rejects(&mixed, &artifacts);
                let steps = &mut renamed[3].steps;
                steps.push(WorkflowStep {
                    name: COMMANDER_UNPINNED_BOOTSTRAP_STEP_NAME.into(),
                    status: "completed".into(),
                    conclusion: Some("success".into()),
                });
                rejects(&renamed, &artifacts);
                for step in &mut renamed[3].steps[1..4] {
                    step.conclusion = Some("skipped".into());
                }
                assert!(matches!(
                    verify(&renamed, &artifacts[1..]),
                    ProductDiscovery::None
                ));
                renamed[3].steps[4].name = legacy.unpinned_bootstrap_step.unwrap().into();
                rejects(&renamed, &[]);
            }
        }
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
                "apple-signing-stage-conn-server-darwin-arm64-5001-1",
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
        let source = builtin_test_source(&settings, &api);
        let inspection = source
            .inspect(
                &builtin_contracts(),
                &SigningSettledWatermarks::default(),
                Utc::now(),
            )
            .await
            .unwrap();
        assert_eq!(inspection.branch_head, COMMIT_A);
        let ProductDiscovery::Candidate(station) =
            inspection.get_product(SigningProduct::AgentStation).clone()
        else {
            panic!(
                "expected station candidate: {:?}",
                inspection.get_product(SigningProduct::AgentStation)
            );
        };
        assert_eq!(station.artifact_id, 901);
        assert_eq!(
            station.artifact_name,
            "apple-signing-verified-conn-server-darwin-arm64-5001-1"
        );
        let ProductDiscovery::Candidate(tech) = inspection
            .get_product(SigningProduct::DarwinTechnician)
            .clone()
        else {
            panic!(
                "expected technician candidate: {:?}",
                inspection.get_product(SigningProduct::DarwinTechnician)
            );
        };
        assert_eq!(tech.artifact_id, 902);
        assert_eq!(
            tech.artifact_name,
            "apple-signing-verified-agent-darwin-arm64-5001-1"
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
            assert!(!is_canonical_workflow_push(
                &bad_run,
                APPROVED_REPOSITORY,
                BRANCH,
                SIGNING_WORKFLOW_PATH,
                COMMIT_A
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
        use orbit_hub_test_support::github::{TEST_KEY, store_app};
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
        let ProductDiscovery::Candidate(cand) =
            inspection.get_product(SigningProduct::AgentStation).clone()
        else {
            panic!("expected verified station candidate");
        };
        assert_eq!(
            inspection.get_product(SigningProduct::DarwinTechnician),
            &ProductDiscovery::None
        );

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
        let source = builtin_test_source(&settings, &api);
        let inspection = source
            .inspect(
                &builtin_contracts(),
                &SigningSettledWatermarks::default(),
                Utc::now(),
            )
            .await
            .unwrap();
        // Attempt 1 succeeded in the list, but authoritative attempt 2 failed -> Station rejected!
        assert!(matches!(
            inspection.get_product(SigningProduct::AgentStation),
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_run_unsuccessful"
        ));
        // Historical COMMIT_B only had `Build orbit-agent for macOS` + `release-orbit-agent-darwin-arm64`
        // without any signing jobs/verified artifacts -> ignored cleanly as None!
        assert_eq!(
            inspection.get_product(SigningProduct::DarwinTechnician),
            &ProductDiscovery::None
        );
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
        let source = builtin_test_source(&settings, &api);
        let inspection = source
            .inspect(
                &builtin_contracts(),
                &SigningSettledWatermarks::default(),
                Utc::now(),
            )
            .await
            .unwrap();

        // Skipped Station jobs on newer COMMIT_A MUST NOT hide active Station on older COMMIT_B!
        match inspection.get_product(SigningProduct::DarwinTechnician) {
            ProductDiscovery::Candidate(tech) => {
                assert_eq!(tech.source_commit, COMMIT_A);
                assert_eq!(tech.run_id, 8001);
                assert_eq!(tech.artifact_id, 9101);
            }
            other => panic!("expected Technician candidate from COMMIT_A, got {other:?}"),
        }
        match inspection.get_product(SigningProduct::AgentStation) {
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
        let source = builtin_test_source(&settings, &api);
        let contracts = builtin_contracts();

        // 1. Initial scan with no watermarks inspects C, A, B and discovers both candidates.
        let first = source
            .inspect(&contracts, &SigningSettledWatermarks::default(), Utc::now())
            .await
            .unwrap();
        assert!(
            matches!(first.get_product(SigningProduct::DarwinTechnician), ProductDiscovery::Candidate(c) if c.source_commit == COMMIT_A)
        );
        assert!(
            matches!(first.get_product(SigningProduct::AgentStation), ProductDiscovery::Candidate(c) if c.source_commit == COMMIT_B)
        );
        assert!(per_commit_calls.load(Ordering::SeqCst) >= 6);

        // 2. Steady-state wake with settled watermarks on A (Technician) and B (Station):
        //    C is memoized as no-intent, A & B stop at settled watermarks -> ZERO per-commit calls!
        per_commit_calls.store(0, Ordering::SeqCst);
        let mut watermarks = SigningSettledWatermarks::default();
        watermarks.insert(
            SigningProduct::AgentStation.id(),
            SigningWatermark {
                source_commit: COMMIT_B.into(),
                run_id: 9001,
                run_attempt: 1,
            },
        );
        watermarks.insert(
            SigningProduct::DarwinTechnician.id(),
            SigningWatermark {
                source_commit: COMMIT_A.into(),
                run_id: 9002,
                run_attempt: 1,
            },
        );
        let steady = source
            .inspect(&contracts, &watermarks, Utc::now())
            .await
            .unwrap();
        assert_eq!(
            steady.get_product(SigningProduct::AgentStation),
            &ProductDiscovery::None
        );
        assert_eq!(
            steady.get_product(SigningProduct::DarwinTechnician),
            &ProductDiscovery::None
        );
        assert_eq!(
            steady.get_product(SigningProduct::Commander),
            &ProductDiscovery::None
        );
        assert_eq!(
            steady.get_product(SigningProduct::OrbitApp),
            &ProductDiscovery::None
        );
        assert_eq!(
            steady.get_product(SigningProduct::RemoteControl),
            &ProductDiscovery::None
        );
        assert_eq!(
            per_commit_calls.load(Ordering::SeqCst),
            0,
            "steady-state wake with settled watermarks + memoized no-intent head must make zero per-commit calls"
        );

        // 3. Unsettled Station (watermark None) + settled Technician on A:
        //    C (no intent) and A (Technician-only, Station=false) are both skipped from cache,
        //    while Station candidate on B is STILL freshly re-read from GitHub before dispatch!
        per_commit_calls.store(0, Ordering::SeqCst);
        let mut partial_wm = SigningSettledWatermarks::default();
        if let Some(wm) = watermarks.get(SigningProduct::DarwinTechnician.id()) {
            partial_wm.insert(SigningProduct::DarwinTechnician.id(), wm.clone());
        }
        let partial = source
            .inspect(&contracts, &partial_wm, Utc::now())
            .await
            .unwrap();
        assert_eq!(
            partial.get_product(SigningProduct::DarwinTechnician),
            &ProductDiscovery::None
        );
        assert!(
            matches!(partial.get_product(SigningProduct::AgentStation), ProductDiscovery::Candidate(c) if c.source_commit == COMMIT_B)
        );
        assert_eq!(
            per_commit_calls.load(Ordering::SeqCst),
            2,
            "only the unsettled candidate B should be re-read fresh (head_sha list + authoritative run)"
        );

        // 4. Strictly newer run_attempt=2 on settled watermark commit A STILL triggers fresh read!
        per_commit_calls.store(0, Ordering::SeqCst);
        tech_attempt.store(2, Ordering::SeqCst);
        let rerun = source
            .inspect(&contracts, &watermarks, Utc::now())
            .await
            .unwrap();
        assert_eq!(
            rerun.get_product(SigningProduct::AgentStation),
            &ProductDiscovery::None
        );
        match rerun.get_product(SigningProduct::DarwinTechnician) {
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

        // Older COMMIT_B built and verified Commander Desktop (`apple-signing-verified-conn-darwin-arm64-9500-1`).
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
        let source = builtin_test_source(&settings, &api);
        let contracts = builtin_contracts();

        // 1. Skipped Commander jobs on COMMIT_A MUST NOT hide active Commander on COMMIT_B.
        let inspection = source
            .inspect(&contracts, &SigningSettledWatermarks::default(), Utc::now())
            .await
            .unwrap();
        assert!(
            matches!(inspection.get_product(SigningProduct::AgentStation), ProductDiscovery::Candidate(c) if c.source_commit == COMMIT_A && c.artifact_id == 9951)
        );
        assert_eq!(
            inspection.get_product(SigningProduct::DarwinTechnician),
            &ProductDiscovery::None
        );
        match inspection.get_product(SigningProduct::Commander) {
            ProductDiscovery::Candidate(cmd) => {
                assert_eq!(cmd.product, Some(SigningProduct::Commander));
                assert_eq!(cmd.source_commit, COMMIT_B);
                assert_eq!(cmd.run_id, 9500);
                assert_eq!(cmd.run_attempt, 1);
                assert_eq!(cmd.artifact_id, 9950);
                assert_eq!(
                    cmd.artifact_name,
                    "apple-signing-verified-conn-darwin-arm64-9500-1"
                );
            }
            other => panic!("expected verified Commander candidate from COMMIT_B, got {other:?}"),
        }

        // 2. Separate Commander watermark stops Commander scanning while Station watermark stops
        //    Station scanning -> ZERO per-commit calls on steady state!
        per_commit_calls.store(0, Ordering::SeqCst);
        let mut watermarks = SigningSettledWatermarks::default();
        watermarks.insert(
            SigningProduct::AgentStation.id(),
            SigningWatermark {
                source_commit: COMMIT_A.into(),
                run_id: 9501,
                run_attempt: 1,
            },
        );
        watermarks.insert(
            SigningProduct::Commander.id(),
            SigningWatermark {
                source_commit: COMMIT_B.into(),
                run_id: 9500,
                run_attempt: 1,
            },
        );
        let steady = source
            .inspect(&contracts, &watermarks, Utc::now())
            .await
            .unwrap();
        assert_eq!(
            steady.get_product(SigningProduct::AgentStation),
            &ProductDiscovery::None
        );
        assert_eq!(
            steady.get_product(SigningProduct::DarwinTechnician),
            &ProductDiscovery::None
        );
        assert_eq!(
            steady.get_product(SigningProduct::Commander),
            &ProductDiscovery::None
        );
        assert_eq!(
            steady.get_product(SigningProduct::OrbitApp),
            &ProductDiscovery::None
        );
        assert_eq!(
            steady.get_product(SigningProduct::RemoteControl),
            &ProductDiscovery::None
        );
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

        // 4. Historical pre-activation Commander run missing `"Authorize pinned Conn signing input"`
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

        // 5. Out-of-order `"Authorize pinned Conn signing input"` appearing AFTER Upload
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
        //    `Record unpinned Conn bootstrap readiness` succeeded, Authorize/Upload/Confirm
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
            "started_at": (base_time() + TimeDelta::seconds(41)).to_rfc3339(),
            "completed_at": (base_time() + TimeDelta::seconds(49)).to_rfc3339(),
            "runner_group_name": "GitHub Actions",
            "labels": ["ubuntu-24.04"],
            "steps": [
                {"name": COMMANDER_CONTRACT.verify_steps[0], "status": "completed", "conclusion": "success"},
                {"name": COMMANDER_AUTHORIZE_STEP_NAME, "status": "completed", "conclusion": "skipped"},
                {"name": COMMANDER_CONTRACT.verify_steps[2], "status": "completed", "conclusion": "skipped"},
                {"name": COMMANDER_CONTRACT.verify_steps[3], "status": "completed", "conclusion": "skipped"},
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

        let source2 = builtin_test_source(&settings, &api2);
        let unpinned_inspection = source2
            .inspect(
                &builtin_contracts(),
                &SigningSettledWatermarks::default(),
                Utc::now(),
            )
            .await
            .unwrap();
        assert_eq!(
            unpinned_inspection.get_product(SigningProduct::Commander),
            &ProductDiscovery::None,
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

        // With no self-hosted labels configured (default), only hosted xcode-27 is accepted.
        with_test_self_hosted_macos_build_labels(&[], || {
            assert!(is_trusted_runner(
                &make_job(&["xcode-27"], Some("GitHub Actions")),
                RunnerPolicy::MacOsBuild(&[])
            ));
            assert!(!is_trusted_runner(
                &make_job(&["macos-runner-a"], Some("Default")),
                RunnerPolicy::MacOsBuild(&[])
            ));
        });

        // With operator-configured self-hosted macOS build labels, macOS build producer accepts
        // hosted xcode-27 or configured repo-level labels in the Default group.
        with_test_self_hosted_macos_build_labels(&["macos-runner-a", "macos-runner-b"], || {
            assert!(is_trusted_runner(
                &make_job(&["xcode-27"], Some("GitHub Actions")),
                RunnerPolicy::MacOsBuild(&[])
            ));
            assert!(is_trusted_runner(
                &make_job(&["macos-runner-a"], Some("Default")),
                RunnerPolicy::MacOsBuild(&[])
            ));
            assert!(is_trusted_runner(
                &make_job(&["macos-runner-b"], Some("Default")),
                RunnerPolicy::MacOsBuild(&[])
            ));

            // Rejects missing/wrong runner group, extra labels, unconfigured labels, or self-hosted tags.
            for (labels, group) in [
                (&["macos-runner-a"][..], None),
                (&["macos-runner-a"][..], Some("GitHub Actions")),
                (&["macos-runner-a"][..], Some("Custom Group")),
                (&["macos-runner-a"][..], Some("default")),
                (&["macos-runner-b"][..], None),
                (&["macos-runner-b"][..], Some("GitHub Actions")),
                (&["macos-runner-b"][..], Some("Custom Group")),
                (&["macos-runner-b"][..], Some("default")),
                (&["xcode-27"][..], Some("Default")),
                (&["self-hosted", "macos-runner-a"][..], Some("Default")),
                (&["self-hosted", "macos-runner-b"][..], Some("Default")),
                (&["macos-runner-a", "macos-runner-b"][..], Some("Default")),
                (&["self-hosted", "xcode-27"][..], Some("GitHub Actions")),
                (&["unconfigured-mac-vm"][..], Some("Default")),
                (&["ubuntu-24.04"][..], Some("GitHub Actions")),
                (&[][..], Some("Default")),
            ] {
                assert!(
                    !is_trusted_runner(&make_job(labels, group), RunnerPolicy::MacOsBuild(&[])),
                    "expected rejection for labels={labels:?}, group={group:?}"
                );
            }

            // Linux gate/attest/verify jobs never accept self-hosted macOS labels or Default group.
            assert!(is_trusted_runner(
                &make_job(&["ubuntu-24.04"], Some("GitHub Actions")),
                RunnerPolicy::Hosted(HOSTED_LINUX_LABELS)
            ));
            assert!(!is_trusted_runner(
                &make_job(&["macos-runner-a"], Some("Default")),
                RunnerPolicy::Hosted(HOSTED_LINUX_LABELS)
            ));
            assert!(!is_trusted_runner(
                &make_job(&["macos-runner-b"], Some("Default")),
                RunnerPolicy::Hosted(HOSTED_LINUX_LABELS)
            ));
            assert!(!is_trusted_runner(
                &make_job(&["ubuntu-24.04"], Some("Default")),
                RunnerPolicy::Hosted(HOSTED_LINUX_LABELS)
            ));
        });
    }

    #[test]
    fn commander_discovery_accepts_configured_self_hosted_build_runner() {
        with_test_self_hosted_macos_build_labels(&["macos-runner-b"], || {
            commander_discovery_accepts_configured_self_hosted_build_runner_inner();
        });
    }

    fn commander_discovery_accepts_configured_self_hosted_build_runner_inner() {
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
                &["macos-runner-b"],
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

        // End-to-end Commander discovery accepts build-conn on configured `macos-runner-b` in `Default`.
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
                if cand.product == Some(SigningProduct::Commander)
                    && cand.producer_job_id == 21
                    && cand.artifact_id == 98002
        ));

        // Still fails closed if `macos-runner-b` runs outside `Default` or carries extra labels.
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
        multi_label_jobs[1].labels = vec!["self-hosted".into(), "macos-runner-b".into()];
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

        // Linux attestation job still rejects `macos-runner-b` even in `Default` group.
        let mut attest_on_studio_jobs = base_jobs;
        attest_on_studio_jobs[2].labels = vec!["macos-runner-b".into()];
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
        with_test_self_hosted_macos_build_labels(&["macos-runner-a", "macos-runner-b"], || {
            enforces_per_product_causal_dag_ordering_for_parallel_darwin_technician_build_inner();
        });
    }

    fn enforces_per_product_causal_dag_ordering_for_parallel_darwin_technician_build_inner() {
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
                    "macos-runner-a",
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
            ProductDiscovery::Candidate(cand) if cand.product == Some(SigningProduct::DarwinTechnician)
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
            ProductDiscovery::Candidate(cand) if cand.product == Some(SigningProduct::DarwinTechnician)
        ));

        // 2. DarwinTechnician REJECTS when `Attest Orbit Agent provenance` starts before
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

        // 3. DarwinTechnician REJECTS when `Attest Orbit Agent provenance` starts before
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
                ProductDiscovery::Candidate(cand) if cand.product == Some(product)
            ));
        }

        // 5. Generic iOS device CiPipelineContract accepts valid ordered DAG on both `xcode-27`
        //    (GitHub-hosted) and configured `macos-runner-b` (self-hosted in `Default` runner
        //    group), and evaluates generic pipeline revalidation.
        let ios_contract = CiPipelineContract {
            id: "acme-ios".into(),
            repository: APPROVED_REPOSITORY.into(),
            branch: BRANCH.into(),
            workflow_path: SIGNING_WORKFLOW_PATH.into(),
            gate_jobs: vec![
                CHECKS_VERDICT_JOB_NAME.into(),
                REQUIRED_CHECKS_JOB_NAME.into(),
            ],
            build_job: "Build Acme iOS unsigned".into(),
            attest_job: "Attest Acme iOS provenance".into(),
            verify_job: "Verify Acme iOS provenance".into(),
            verify_steps: vec![
                "Verify Acme iOS provenance and bundle".into(),
                "Upload verified Acme iOS signing input".into(),
                "Confirm verified Acme iOS artifact record".into(),
            ],
            verified_artifact_prefix: "acme-ios-verified-arm64".into(),
            stage_artifact_prefix: Some("acme-ios-stage-arm64".into()),
            unpinned_bootstrap_step: None,
            build_job_implies_signing_intent: true,
            build_after_checks_verdict: true,
            allowed_build_runner_labels: vec!["macos-runner-b".into()],
            max_outer_zip_bytes: MAX_UNSIGNED_ARCHIVE_BYTES + OUTER_ZIP_OVERHEAD_BYTES,
            max_inner_payload_bytes: MAX_UNSIGNED_ARCHIVE_BYTES,
            legacy: None,
            builtin_product: None,
        };
        let base = run.created_at;
        for (labels, runner_group) in [
            (vec!["xcode-27".to_owned()], "GitHub Actions"),
            (vec!["macos-runner-b".to_owned()], "Default"),
        ] {
            let make_ios_job = |id: i64,
                                name: &str,
                                lbls: Vec<String>,
                                group: &str,
                                start: i64,
                                end: i64,
                                steps: &[&str]|
             -> WorkflowJob {
                WorkflowJob {
                    id,
                    run_id: run.id,
                    run_attempt: run.run_attempt,
                    head_sha: COMMIT_A.into(),
                    name: name.into(),
                    status: "completed".into(),
                    conclusion: Some("success".into()),
                    started_at: Some(base + chrono::TimeDelta::seconds(start)),
                    completed_at: Some(base + chrono::TimeDelta::seconds(end)),
                    labels: lbls,
                    runner_group_name: Some(group.into()),
                    steps: steps
                        .iter()
                        .map(|s| WorkflowStep {
                            name: (*s).into(),
                            status: "completed".into(),
                            conclusion: Some("success".into()),
                        })
                        .collect(),
                }
            };
            let verify_step_refs: Vec<&str> = ios_contract
                .verify_steps
                .iter()
                .map(String::as_str)
                .collect();
            let ios_jobs = vec![
                make_ios_job(
                    1,
                    CHECKS_VERDICT_JOB_NAME,
                    vec!["ubuntu-24.04".into()],
                    "GitHub Actions",
                    0,
                    10,
                    &[],
                ),
                make_ios_job(
                    2,
                    &ios_contract.build_job,
                    labels.clone(),
                    runner_group,
                    10,
                    25,
                    &[],
                ),
                make_ios_job(
                    3,
                    &ios_contract.attest_job,
                    vec!["ubuntu-24.04".into()],
                    "GitHub Actions",
                    25,
                    35,
                    &[],
                ),
                make_ios_job(
                    4,
                    &ios_contract.verify_job,
                    vec!["ubuntu-24.04".into()],
                    "GitHub Actions",
                    35,
                    45,
                    &verify_step_refs,
                ),
                make_ios_job(
                    5,
                    REQUIRED_CHECKS_JOB_NAME,
                    vec!["ubuntu-24.04".into()],
                    "GitHub Actions",
                    45,
                    55,
                    &[],
                ),
            ];
            let ios_artifacts = vec![WorkflowArtifact {
                id: 901,
                name: ios_contract.verified_artifact_name(run.id, run.run_attempt),
                size_in_bytes: 2048,
                expired: false,
                digest: Some(format!("sha256:{}", "a".repeat(64))),
                created_at: base + chrono::TimeDelta::seconds(40),
                updated_at: base + chrono::TimeDelta::seconds(41),
                expires_at: Some(now + chrono::TimeDelta::hours(24)),
                workflow_run: Some(ArtifactWorkflowRun {
                    id: run.id,
                    repository_id: run.repository.id,
                    head_repository_id: run.repository.id,
                    head_branch: Some(BRANCH.into()),
                    head_sha: COMMIT_A.into(),
                }),
            }];
            let verified = verify_contract_in_run(
                &ios_contract,
                &run,
                COMMIT_A,
                REQUIRED_CHECKS_JOB_NAME,
                true,
                &ios_jobs,
                &ios_artifacts,
                now,
            );
            let ProductDiscovery::Candidate(cand) = verified else {
                panic!(
                    "expected generic iOS candidate on {labels:?}/{runner_group}, got {verified:?}"
                );
            };
            assert_eq!(cand.pipeline_id, "acme-ios");
            assert_eq!(cand.product, None);
            assert_eq!(
                cand.artifact_name,
                format!("acme-ios-verified-arm64-{}-{}", run.id, run.run_attempt)
            );
            let insp =
                SigningInspection::new(COMMIT_A.into(), vec![COMMIT_A.into(), COMMIT_B.into()])
                    .with_discovery("acme-ios", ProductDiscovery::Candidate(cand.clone()));
            assert!(matches!(
                evaluate_pipeline_revalidation(
                    insp.clone(),
                    "acme-ios",
                    COMMIT_A,
                    cand.run_id as u64,
                    cand.run_attempt,
                    cand.artifact_id as u64,
                ),
                PipelineRevalidation::Eligible { .. }
            ));
            assert!(matches!(
                evaluate_pipeline_revalidation(
                    insp.clone(),
                    "acme-ios",
                    COMMIT_B,
                    cand.run_id as u64,
                    cand.run_attempt,
                    cand.artifact_id as u64,
                ),
                PipelineRevalidation::Superseded { newer_commit, .. } if newer_commit == COMMIT_A
            ));
            assert!(matches!(
                evaluate_pipeline_revalidation(
                    insp,
                    "acme-ios",
                    COMMIT_A,
                    cand.run_id as u64,
                    cand.run_attempt,
                    (cand.artifact_id as u64) + 1,
                ),
                PipelineRevalidation::Ineligible {
                    code: orbit_proto::ios_delivery::error_code::POLICY_VIOLATION,
                    ..
                }
            ));
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn inspect_pipelines_since_discovers_external_repo_and_downloads_for_contract(
        _app: laravel::Application,
    ) {
        use axum::routing::post;
        use orbit_hub_core::release_pipelines::{
            NodeSelector, PipelineKind, PipelineSigning, PipelineSource, PipelineStorage,
            ReleasePipeline,
        };
        use orbit_proto::macos_signing::TargetId;

        const ACME_REPO: &str = "acme/desktop-app";
        const ACME_REPO_ID: i64 = 77_001;
        const ACME_WORKFLOW_PATH: &str = ".github/workflows/desktop.yml";
        const ACME_BRANCH: &str = "release";

        let pipeline = ReleasePipeline {
            id: TargetId::parse("acme-app").expect("id"),
            kind: PipelineKind::MacosApp,
            enabled: true,
            package: None,
            display_name: None,
            source: PipelineSource {
                repository: ACME_REPO.into(),
                branch: ACME_BRANCH.into(),
                workflow_path: ACME_WORKFLOW_PATH.into(),
                gate_jobs: vec!["Checks verdict".into(), "Required checks".into()],
                build_job: "Build Acme unsigned app".into(),
                attest_job: "Attest Acme provenance".into(),
                verify_job: "Verify Acme provenance".into(),
                verify_steps: vec!["Verify build provenance attestation".into()],
                verified_artifact_prefix: "acme-verified-app-arm64".into(),
                stage_artifact_prefix: None,
                unpinned_bootstrap_step: None,
                build_job_implies_signing_intent: true,
                build_after_checks_verdict: true,
                allowed_build_runner_labels: vec!["acme-mac-builder".into()],
                max_inner_payload_bytes: Some(50 * 1024 * 1024),
            },
            signing: Some(PipelineSigning {
                target_id: TargetId::parse("acme-app").expect("target"),
                node_selector: NodeSelector::default(),
                commit_plist_key: Some("AcmeSourceCommit".into()),
                helpers: vec![],
                identifier: None,
            }),
            storage: Some(PipelineStorage {
                artifact_key: "macos/acme-app".into(),
                archive_filename: "acme-app-{commit}-macos-arm64.zip".into(),
                max_releases: Some(3),
            }),
            delivery: None,
            ios_delivery: None,
        };
        let contract = CiPipelineContract::from_release_pipeline(&pipeline);

        let zip_payload = b"PK\x03\x04acme-outer-zip-bytes".to_vec();
        let zip_sha = HEXLOWER.encode(&Sha256::digest(&zip_payload));
        let zip_digest = format!("sha256:{zip_sha}");
        let zip_for_dl = zip_payload.clone();

        let t0 = base_time();
        let run = json!({
            "id": 61001,
            "run_number": 12,
            "run_attempt": 1,
            "path": ACME_WORKFLOW_PATH,
            "event": "push",
            "head_branch": ACME_BRANCH,
            "head_sha": COMMIT_A,
            "status": "completed",
            "conclusion": "success",
            "created_at": t0.to_rfc3339(),
            "repository": {"id": ACME_REPO_ID, "full_name": ACME_REPO},
            "head_repository": {"id": ACME_REPO_ID, "full_name": ACME_REPO}
        });
        let mut build_job = make_job(
            2002,
            61001,
            1,
            COMMIT_A,
            "Build Acme unsigned app",
            "acme-mac-builder",
            15,
            30,
            &[],
        );
        build_job["runner_group_name"] = json!("Default");
        let jobs = vec![
            make_job(
                2001,
                61001,
                1,
                COMMIT_A,
                "Checks verdict",
                "ubuntu-24.04",
                0,
                10,
                &[],
            ),
            build_job,
            make_job(
                2003,
                61001,
                1,
                COMMIT_A,
                "Attest Acme provenance",
                "ubuntu-24.04",
                31,
                40,
                &[],
            ),
            make_job(
                2004,
                61001,
                1,
                COMMIT_A,
                "Verify Acme provenance",
                "ubuntu-24.04",
                41,
                50,
                &["Verify build provenance attestation"],
            ),
            make_job(
                2005,
                61001,
                1,
                COMMIT_A,
                "Required checks",
                "ubuntu-24.04",
                51,
                60,
                &[],
            ),
        ];
        let mut acme_artifact = make_artifact(
            8801,
            61001,
            COMMIT_A,
            "acme-verified-app-arm64-61001-1",
            zip_payload.len() as u64,
            &zip_digest,
            45,
            46,
        );
        acme_artifact["workflow_run"]["repository_id"] = json!(ACME_REPO_ID);
        acme_artifact["workflow_run"]["head_repository_id"] = json!(ACME_REPO_ID);
        acme_artifact["workflow_run"]["head_branch"] = json!(ACME_BRANCH);
        let artifacts = vec![acme_artifact];

        // Seed GitHub App credentials for the test API.
        orbit_hub_test_support::github::store_app(orbit_hub_test_support::github::TEST_KEY).await;

        let run_for_list = run.clone();
        let run_for_get = run.clone();
        let run_for_attempt = run.clone();
        let jobs_for_get = jobs.clone();
        let artifacts_for_get = artifacts.clone();
        let routes = Router::new()
            .route(
                "/repos/acme/desktop-app/installation",
                get(|| async { Json(json!({ "id": 500 })) }),
            )
            .route(
                "/app/installations/500/access_tokens",
                post(|Json(body): Json<Value>| async move {
                    Json(json!({
                        "token": "acme-token",
                        "permissions": body["permissions"],
                        "expires_at": (Utc::now() + TimeDelta::minutes(55)).to_rfc3339()
                    }))
                }),
            )
            .route(
                "/repos/acme/desktop-app/commits",
                get(|| async {
                    Json(json!([
                        { "sha": COMMIT_A, "parents": [{ "sha": COMMIT_B }] },
                        { "sha": COMMIT_B, "parents": [] }
                    ]))
                }),
            )
            .route(
                "/repos/acme/desktop-app/actions/workflows/desktop.yml/runs",
                get(move || {
                    let r = run_for_list.clone();
                    async move { Json(json!({ "total_count": 1, "workflow_runs": [r] })) }
                }),
            )
            .route(
                "/repos/acme/desktop-app/actions/runs/61001",
                get(move || {
                    let r = run_for_get.clone();
                    async move { Json(r) }
                }),
            )
            .route(
                "/repos/acme/desktop-app/actions/runs/61001/attempts/1",
                get(move || {
                    let r = run_for_attempt.clone();
                    async move { Json(r) }
                }),
            )
            .route(
                "/repos/acme/desktop-app/actions/runs/61001/attempts/1/jobs",
                get(move || {
                    let j = jobs_for_get.clone();
                    async move { Json(json!({ "total_count": j.len(), "jobs": j })) }
                }),
            )
            .route(
                "/repos/acme/desktop-app/actions/runs/61001/artifacts",
                get(move || {
                    let a = artifacts_for_get.clone();
                    async move { Json(json!({ "total_count": a.len(), "artifacts": a })) }
                }),
            )
            .route(
                "/repos/acme/desktop-app/commits/{sha}/check-runs",
                get(|| async {
                    Json(json!({
                        "total_count": 1,
                        "check_runs": [{
                            "name": "Required checks",
                            "app": { "slug": "github-actions" },
                            "head_sha": COMMIT_A,
                            "status": "completed",
                            "conclusion": "success"
                        }]
                    }))
                }),
            )
            .route(
                "/repos/acme/desktop-app/actions/artifacts/8801/zip",
                get(move || {
                    let bytes = zip_for_dl.clone();
                    async move { bytes }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });

        let settings = Settings::new(ACME_REPO, "Required checks".into()).expect("settings");
        let inspection = settings
            .inspect_pipelines_since(
                &api,
                ACME_BRANCH,
                ACME_WORKFLOW_PATH,
                std::slice::from_ref(&contract),
                &SigningSettledWatermarks::default(),
            )
            .await
            .expect("inspect external pipeline");
        assert_eq!(inspection.branch_head, COMMIT_A);
        let ProductDiscovery::Candidate(cand) = inspection.get("acme-app").clone() else {
            panic!(
                "expected verified acme-app candidate, got {:?}",
                inspection.get("acme-app")
            );
        };
        assert_eq!(cand.pipeline_id, "acme-app");
        assert_eq!(cand.product, None);
        assert_eq!(cand.repository, ACME_REPO);
        assert_eq!(cand.artifact_id, 8801);
        assert!(cand.matches_contract(&contract));

        // Download verified artifact for the contract.
        let dir = tempfile::tempdir().expect("tempdir");
        let dl = settings
            .download_signing_artifact_zip_for_contract(&api, &contract, &cand, dir.path())
            .await
            .expect("download external artifact");
        assert_eq!(dl.bytes, zip_payload.len() as u64);
        assert_eq!(dl.sha256.as_str(), zip_sha);

        // Downloading with a mismatched repository setting fails closed.
        let wrong_settings = Settings::new("acme/other-repo", "Required checks".into()).unwrap();
        let err = wrong_settings
            .download_signing_artifact_zip_for_contract(&api, &contract, &cand, dir.path())
            .await
            .unwrap_err();
        assert!(matches!(err, ArtifactDownloadError::Integrity { .. }));

        // Untrusted self-hosted runner not listed in `allowed_build_runner_labels` fails closed.
        let run_parsed: WorkflowRun = serde_json::from_value(run).unwrap();
        let mut bad_jobs: Vec<WorkflowJob> = serde_json::from_value(json!(jobs)).unwrap();
        let parsed_artifacts: Vec<WorkflowArtifact> =
            serde_json::from_value(json!(artifacts)).unwrap();
        bad_jobs[1].labels = vec!["untrusted-mac-runner".into()];
        let rejected = verify_contract_in_run(
            &contract,
            &run_parsed,
            COMMIT_A,
            "Required checks",
            true,
            &bad_jobs,
            &parsed_artifacts,
            Utc::now(),
        );
        assert!(matches!(
            rejected,
            ProductDiscovery::Rejected(err) if err.code == "macos_signing.ci_runner_untrusted"
        ));
    }
}

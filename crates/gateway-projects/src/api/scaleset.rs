//! `POST /api/v1/ci/scaleset/proof` (`ci:scaleset:proof`): bounded opt-in single-job GitHub
//! Actions Organization Scale Set proof.
//!
//! Enforces:
//! - WireGuard peer identity with Gateway authority (via Gateway admission middleware)
//! - Approved target scope (`hardimpactdev`, installation `164772419`, `hardimpactdev/orbit`,
//!   repository ID `1486801149`)
//! - Strict synthetic job correlation tuple validation (no secrets accepted in API inputs)
//! - Exclusive Max-1 concurrency lock (`ResourceKind::CiScaleSet`)
//! - `Idempotency-Key` replay via the Gateway idempotency table
//! - No raw JWT, admin token, org token, or JIT config ever returned or persisted.

use std::time::Duration;

use axum::{body::Bytes, response::Response};
use chrono::Utc;
use laravel::container::Inject;
use orbit_gateway_core::api::{ApiError, ApiResult, accepted};
use orbit_gateway_core::db::{self, scaleset as sdb};
use orbit_gateway_core::locks::{Key, ResourceKind};
use orbit_gateway_core::operations;
use orbit_proto::scaleset::{
    APPROVED_INSTALLATION_ID, APPROVED_ORGANIZATION, APPROVED_REPOSITORY, APPROVED_REPOSITORY_ID,
    DEFAULT_CLEANUP_TIMEOUT_SECONDS, DEFAULT_JOB_TIMEOUT_SECONDS, MAX_CLEANUP_TIMEOUT_SECONDS,
    MAX_JOB_TIMEOUT_SECONDS, MIN_CLEANUP_TIMEOUT_SECONDS, MIN_JOB_TIMEOUT_SECONDS, ResourceLimits,
    valid_runner_or_alias_name, valid_sha256_hex,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::AppState;
use crate::github::scaleset::client::DEFAULT_RUNNER_GROUP_ID;
use crate::github::scaleset::{ApprovedJob, ProofConfig, run_proof};

/// Operation kind recorded in SQLite for `ci:scaleset:proof`.
pub const KIND: &str = orbit_gateway_core::operations::kinds::CI_SCALESET_PROOF;

const MIN_WAIT_TIMEOUT_SECONDS: u64 = 1;
const MAX_WAIT_TIMEOUT_SECONDS: u64 = 300;
const DEFAULT_WAIT_TIMEOUT_SECONDS: u64 = 120;

/// Registers the bounded Scale Set proof route behind WireGuard Gateway admission.
pub fn routes(route: &mut super::Api<'_>) {
    route.post("ci:scaleset:proof", "/ci/scaleset/proof", start_proof);
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProofRequest {
    node: String,
    scale_set_name: String,
    #[serde(default = "default_organization")]
    organization: String,
    #[serde(default = "default_installation_id")]
    installation_id: i64,
    #[serde(default = "default_repository")]
    repository: String,
    #[serde(default = "default_repository_id")]
    repository_id: i64,
    workflow_path: String,
    git_ref: String,
    head_sha: String,
    run_id: i64,
    run_attempt: u32,
    job_name: String,
    #[serde(default)]
    job_id: Option<i64>,
    image_alias: String,
    image_fingerprint: String,
    #[serde(default)]
    limits: ResourceLimits,
    #[serde(default)]
    wait_timeout_seconds: Option<u64>,
    #[serde(default)]
    job_timeout_seconds: Option<u64>,
    #[serde(default)]
    teardown_timeout_seconds: Option<u64>,
}

fn default_organization() -> String {
    APPROVED_ORGANIZATION.to_owned()
}

fn default_installation_id() -> i64 {
    APPROVED_INSTALLATION_ID
}

fn default_repository() -> String {
    APPROVED_REPOSITORY.to_owned()
}

fn default_repository_id() -> i64 {
    APPROVED_REPOSITORY_ID
}

async fn start_proof(state: Inject<AppState>, body: Bytes) -> ApiResult<Response> {
    let req: ProofRequest = serde_json::from_slice(&body)
        .map_err(|err| ApiError::validation("body", format!("invalid proof request: {err}")))?;
    let validated = validate_request(req)?;

    let Some(node) = db::get_node(&validated.node).await? else {
        return Err(ApiError::not_found(format!(
            "Node {} not found.",
            validated.node
        )));
    };
    let has_incus_role = node
        .roles
        .iter()
        .any(|role| role.status == "active" && role.role == "app-dev");
    let has_seal_key = db::node_seal_key(&node.name).await?.flatten().is_some();
    if node.platform != "linux"
        || !has_incus_role
        || !state.presence.is_online(&node.name)
        || !has_seal_key
    {
        return Err(ApiError::conflict(
            "ci.node_unavailable",
            "Select an online Linux app-dev node with an active seal key.",
        ));
    }

    if db::github::app().await?.is_none() {
        return Err(ApiError::conflict(
            "github.app_missing",
            "Configure the Gateway's GitHub App before running a Scale Set proof.",
        ));
    }

    // Atomic Max-1 claim across the Hub and the target Technician, held until Operation + teardown
    // settle and SQLite stores the outcome.
    let claim = state
        .locks
        .try_claim([
            Key::new(ResourceKind::CiScaleSet, "global"),
            Key::new(ResourceKind::CiScaleSet, format!("node:{}", node.name)),
        ])
        .map_err(|_| {
            ApiError::conflict(
                "ci.scaleset_busy",
                "Another CI Scale Set proof is already running (Max 1).",
            )
        })?;

    // Store strictly secret-free input metadata in SQLite.
    let input = json!({
        "run_id": validated.run_id,
        "node": validated.node,
        "scale_set_name": validated.scale_set_name,
        "organization": validated.approved_job.organization,
        "installation_id": validated.approved_job.installation_id,
        "repository": validated.approved_job.repository_full_name(),
        "repository_id": validated.approved_job.repository_id,
        "workflow_path": validated.approved_job.workflow_path,
        "git_ref": validated.approved_job.git_ref,
        "head_sha": validated.approved_job.head_sha,
        "workflow_run_id": validated.approved_job.run_id,
        "run_attempt": validated.approved_job.run_attempt,
        "job_name": validated.approved_job.job_name,
        "job_id": validated.approved_job.job_id,
        "image_alias": validated.image_alias,
        "image_fingerprint": validated.image_fingerprint,
        "limits": validated.limits,
        "wait_timeout_seconds": validated.wait_timeout.as_secs(),
        "job_timeout_seconds": validated.job_timeout.as_secs(),
        "teardown_timeout_seconds": validated.teardown_timeout.as_secs(),
    });

    // Atomically verify durable single-proof / quarantine gate and record both the Operation and
    // its durable non-secret ownership row in one SQLite transaction.
    let owner_name = format!("orbit-gateway-{}", validated.run_id);
    let repository_full = validated.approved_job.repository_full_name();
    let op = db::transaction(async |_| {
        if let Some(existing) = sdb::active_or_quarantined().await? {
            return match existing.phase {
                sdb::Phase::Quarantined => Ok(Err(ApiError::conflict(
                    "ci.scaleset_quarantined",
                    format!(
                        "Previous CI Scale Set proof {} is quarantined pending verified cleanup: {}",
                        existing.run_id,
                        existing
                            .quarantine_reason
                            .as_deref()
                            .unwrap_or("ambiguous outcome")
                    ),
                ))),
                _ => Ok(Err(ApiError::conflict(
                    "ci.scaleset_busy",
                    "Another CI Scale Set proof is already running or awaiting cleanup verification (Max 1).",
                ))),
            };
        }
        let op = operations::record(&node.name, KIND, input.clone()).await?;
        sdb::insert(
            &sdb::NewProofRecord {
                operation_id: op.id,
                run_id: &validated.run_id,
                node: &validated.node,
                organization: &validated.approved_job.organization,
                installation_id: validated.approved_job.installation_id,
                repository: &repository_full,
                repository_id: validated.approved_job.repository_id,
                scale_set_name: &validated.scale_set_name,
                runner_group_id: DEFAULT_RUNNER_GROUP_ID,
                owner_name: &owner_name,
                image_alias: &validated.image_alias,
                image_fingerprint: &validated.image_fingerprint,
            },
            Utc::now(),
        )
        .await?;
        Ok(Ok(op))
    })
    .await??;
    let cfg = validated;
    let op_id = op.id;
    operations::run_held(&state, op.clone(), claim, move |state| async move {
        let outcome = run_proof(&state, op_id, cfg).await?;
        serde_json::to_value(outcome)
            .map_err(|err| operations::JobError::from(format!("encode proof outcome: {err}")))
    });

    Ok(accepted(op))
}

fn validate_request(req: ProofRequest) -> ApiResult<ProofConfig> {
    if !orbit_gateway_core::api::valid_node_name(&req.node) {
        return Err(ApiError::validation(
            "node",
            "node must be a valid Orbit node name",
        ));
    }
    if !valid_scale_set_name(&req.scale_set_name) {
        return Err(ApiError::validation(
            "scale_set_name",
            "scale_set_name must start with 'orbit-ci-' and use 1..=63 lowercase letters, digits or '-'",
        ));
    }
    if !req.organization.eq_ignore_ascii_case(APPROVED_ORGANIZATION) {
        return Err(ApiError::validation(
            "organization",
            format!("organization must be approved organization {APPROVED_ORGANIZATION}"),
        ));
    }
    if req.installation_id != APPROVED_INSTALLATION_ID {
        return Err(ApiError::validation(
            "installation_id",
            format!("installation_id must be approved installation {APPROVED_INSTALLATION_ID}"),
        ));
    }
    if !req.repository.eq_ignore_ascii_case(APPROVED_REPOSITORY) {
        return Err(ApiError::validation(
            "repository",
            format!("repository must be approved repository {APPROVED_REPOSITORY}"),
        ));
    }
    if req.repository_id != APPROVED_REPOSITORY_ID {
        return Err(ApiError::validation(
            "repository_id",
            format!("repository_id must be approved repository ID {APPROVED_REPOSITORY_ID}"),
        ));
    }
    if !valid_workflow_path(&req.workflow_path) {
        return Err(ApiError::validation(
            "workflow_path",
            "workflow_path must be a clean .github/workflows/*.yml or .yaml path",
        ));
    }
    if !valid_git_ref(&req.git_ref) {
        return Err(ApiError::validation(
            "git_ref",
            "git_ref must be a valid refs/heads/<branch> or refs/tags/<tag> reference",
        ));
    }
    if !valid_commit_sha(&req.head_sha) {
        return Err(ApiError::validation(
            "head_sha",
            "head_sha must be a 40-character lowercase hex commit SHA",
        ));
    }
    if req.run_id <= 0 {
        return Err(ApiError::validation(
            "run_id",
            "run_id must be a positive GitHub Actions workflow run ID",
        ));
    }
    if req.run_attempt == 0 {
        return Err(ApiError::validation(
            "run_attempt",
            "run_attempt must be at least 1",
        ));
    }
    if !valid_job_name(&req.job_name) {
        return Err(ApiError::validation(
            "job_name",
            "job_name must be 1..=128 printable ASCII characters without control characters",
        ));
    }
    if let Some(job_id) = req.job_id
        && job_id <= 0
    {
        return Err(ApiError::validation(
            "job_id",
            "job_id must be a positive integer when provided",
        ));
    }
    if !valid_runner_or_alias_name(&req.image_alias) {
        return Err(ApiError::validation(
            "image_alias",
            "image_alias must be a valid local Incus image alias",
        ));
    }
    if !valid_sha256_hex(&req.image_fingerprint) {
        return Err(ApiError::validation(
            "image_fingerprint",
            "image_fingerprint must be a 64-character lowercase hex SHA-256 digest",
        ));
    }
    req.limits
        .validate()
        .map_err(|msg| ApiError::validation("limits", msg))?;

    let wait_secs = req
        .wait_timeout_seconds
        .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECONDS);
    if !(MIN_WAIT_TIMEOUT_SECONDS..=MAX_WAIT_TIMEOUT_SECONDS).contains(&wait_secs) {
        return Err(ApiError::validation(
            "wait_timeout_seconds",
            "wait_timeout_seconds must be within 1..=300",
        ));
    }
    let job_secs = req
        .job_timeout_seconds
        .unwrap_or(DEFAULT_JOB_TIMEOUT_SECONDS);
    if !(MIN_JOB_TIMEOUT_SECONDS..=MAX_JOB_TIMEOUT_SECONDS).contains(&job_secs) {
        return Err(ApiError::validation(
            "job_timeout_seconds",
            "job_timeout_seconds must be within 5..=900",
        ));
    }
    let teardown_secs = req
        .teardown_timeout_seconds
        .unwrap_or(DEFAULT_CLEANUP_TIMEOUT_SECONDS);
    if !(MIN_CLEANUP_TIMEOUT_SECONDS..=MAX_CLEANUP_TIMEOUT_SECONDS).contains(&teardown_secs) {
        return Err(ApiError::validation(
            "teardown_timeout_seconds",
            "teardown_timeout_seconds must be within 10..=120",
        ));
    }

    let (repo_owner, repo_name) = APPROVED_REPOSITORY
        .split_once('/')
        .expect("approved repository contains owner/name");
    let run_id = format!("proof-{}", &Uuid::new_v4().simple().to_string()[..12]);

    Ok(ProofConfig {
        run_id,
        node: req.node,
        scale_set_name: req.scale_set_name.clone(),
        approved_job: ApprovedJob {
            organization: APPROVED_ORGANIZATION.to_owned(),
            installation_id: APPROVED_INSTALLATION_ID,
            repository_owner: repo_owner.to_owned(),
            repository_name: repo_name.to_owned(),
            repository_id: APPROVED_REPOSITORY_ID,
            workflow_path: req.workflow_path,
            git_ref: req.git_ref,
            head_sha: req.head_sha,
            run_id: req.run_id,
            run_attempt: req.run_attempt,
            job_name: req.job_name,
            job_id: req.job_id,
            scale_set_label: req.scale_set_name,
        },
        image_alias: req.image_alias,
        image_fingerprint: req.image_fingerprint,
        limits: req.limits,
        wait_timeout: Duration::from_secs(wait_secs),
        job_timeout: Duration::from_secs(job_secs),
        teardown_timeout: Duration::from_secs(teardown_secs),
    })
}

fn valid_scale_set_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name.starts_with("orbit-ci-")
        && name.len() > "orbit-ci-".len()
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_workflow_path(path: &str) -> bool {
    let Some(file) = path.strip_prefix(".github/workflows/") else {
        return false;
    };
    !file.is_empty()
        && path.len() <= 255
        && !file.contains('/')
        && !file.contains("..")
        && (file.ends_with(".yml") || file.ends_with(".yaml"))
        && file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_git_ref(git_ref: &str) -> bool {
    let Some(rest) = git_ref
        .strip_prefix("refs/heads/")
        .or_else(|| git_ref.strip_prefix("refs/tags/"))
    else {
        return false;
    };
    orbit_proto::is_valid_branch(rest)
}

fn valid_commit_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_job_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.trim() == name
        && name.bytes().all(|b| (0x20..0x7f).contains(&b))
}

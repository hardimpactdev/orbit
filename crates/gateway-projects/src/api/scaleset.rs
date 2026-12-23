//! `POST /api/v1/ci/scaleset/proof` (`ci:scaleset:proof`): bounded opt-in single-job GitHub
//! Actions Scale Set proof.
//!
//! Enforces:
//! - WireGuard peer identity with Gateway authority (via Gateway admission middleware)
//! - Explicit approved target scope:
//!   - Existing #189 public organization proof (`hardimpactdev`, installation `164772419`,
//!     `hardimpactdev/orbit`, repository ID `1486801149`), OR
//!   - Temporary private repository-scoped proof on the configured proof node (`ORBIT_PRIVATE_PROOF_NODE`)
//!     installation `164772419`, `hardimpactdev/orbit-ci-sabre-proof-20261215`, pinned positive
//!     repository ID, `.github/workflows/orbit-sabre-proof.yml`, `refs/heads/main`, attempt `1`,
//!     explicit numeric `job_id`, no silent defaults)
//! - Strict synthetic job correlation tuple validation (no secrets accepted in API inputs)
//! - Exclusive Max-1 concurrency lock (`ResourceKind::CiScaleSet`)
//! - `Idempotency-Key` replay via the Gateway idempotency table
//! - No raw JWT, admin token, org/repo token, or JIT config ever returned or persisted.

use std::time::Duration;

use axum::{body::Bytes, response::Response};
use chrono::Utc;
use laravel::container::Inject;
use orbit_gateway_core::api::{ApiError, ApiResult, accepted};
use orbit_gateway_core::db::{self, scaleset as sdb, scaleset_macos as mdb};
use orbit_gateway_core::locks::{Key, ResourceKind};
use orbit_gateway_core::operations;
use orbit_gateway_core::scaleset_macos::{
    MACOS_NATIVE_APPROVED_APP_ID, MACOS_NATIVE_APPROVED_INSTALLATION_ID,
    MACOS_NATIVE_APPROVED_ORGANIZATION, MACOS_NATIVE_HOST_SLOT_COUNT, MacosNativeMatch,
    configured_macos_native_label_prefix, configured_macos_native_node, valid_macos_scale_set_name,
    validate_private_repository_identity,
};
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
use crate::github::scaleset::{
    ApprovedJob, MacosApprovedJob, MacosAssignmentConfig, MacosScaleSetHub, PRIVATE_PROOF_APP_ID,
    PRIVATE_PROOF_GIT_REF, PRIVATE_PROOF_HEAD_SHA, PRIVATE_PROOF_INSTALLATION_ID,
    PRIVATE_PROOF_JOB_NAME, PRIVATE_PROOF_ORGANIZATION, PRIVATE_PROOF_REPOSITORY,
    PRIVATE_PROOF_REPOSITORY_NAME, PRIVATE_PROOF_RUN_ATTEMPT, PRIVATE_PROOF_SCALE_SET_NAME,
    PRIVATE_PROOF_WORKFLOW_PATH, PrivateRepoTarget, ProofConfig, ScaleSetScope,
    configured_private_proof_node, pinned_private_proof_repository_id,
    reconcile_quarantined_macos_state, run_macos_assignment, run_proof, run_proof_cleanup,
    validate_cleanup_target,
};

/// Operation kind recorded in SQLite for `ci:scaleset:proof`.
pub const KIND: &str = orbit_gateway_core::operations::kinds::CI_SCALESET_PROOF;

/// Operation kind recorded in SQLite for `ci:scaleset:proof:cleanup`.
pub const CLEANUP_KIND: &str = orbit_gateway_core::operations::kinds::CI_SCALESET_PROOF_CLEANUP;

/// Operation kind recorded in SQLite for `ci:scaleset:macos-native`.
pub const MACOS_NATIVE_KIND: &str = orbit_gateway_core::operations::kinds::CI_SCALESET_MACOS_NATIVE;

const MIN_WAIT_TIMEOUT_SECONDS: u64 = 1;
const MAX_WAIT_TIMEOUT_SECONDS: u64 = 300;
const DEFAULT_WAIT_TIMEOUT_SECONDS: u64 = 120;

/// Registers the bounded Scale Set proof and opt-in native macOS routes behind WireGuard Gateway
/// admission.
pub fn routes(route: &mut super::Api<'_>) {
    route.post("ci:scaleset:proof", "/ci/scaleset/proof", start_proof);
    route.post(
        "ci:scaleset:proof:cleanup",
        "/ci/scaleset/proof/cleanup",
        start_proof_cleanup,
    );
    route.post(
        "ci:scaleset:macos-native",
        "/ci/scaleset/macos-native",
        start_macos_native,
    );
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProofCleanupRequest {
    operation_id: Uuid,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProofRequest {
    node: String,
    scale_set_name: String,
    #[serde(default)]
    organization: Option<String>,
    #[serde(default)]
    installation_id: Option<i64>,
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    repository_id: Option<i64>,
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

    let Some(app) = db::github::app().await? else {
        return Err(ApiError::conflict(
            "github.app_missing",
            "Configure the Gateway's GitHub App before running a Scale Set proof.",
        ));
    };
    if validated.approved_job.scope == ScaleSetScope::PrivateRepository
        && app.identity.app_id != PRIVATE_PROOF_APP_ID
    {
        return Err(ApiError::conflict(
            "scaleset.not_authorized",
            format!(
                "Configured GitHub App {} does not match approved App {PRIVATE_PROOF_APP_ID} for private repository proofs.",
                app.identity.app_id
            ),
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

async fn start_proof_cleanup(state: Inject<AppState>, body: Bytes) -> ApiResult<Response> {
    let req: ProofCleanupRequest = serde_json::from_slice(&body).map_err(|err| {
        ApiError::validation("body", format!("invalid proof cleanup request: {err}"))
    })?;
    if req.operation_id.is_nil() {
        return Err(ApiError::validation(
            "operation_id",
            "operation_id must be a non-nil UUID",
        ));
    }
    if pinned_private_proof_repository_id().is_none() {
        return Err(ApiError::conflict(
            "scaleset.not_authorized",
            "private repository proof cleanup is disabled until PRIVATE_PROOF_REPOSITORY_ID is pinned",
        ));
    }

    let Some(app) = db::github::app().await? else {
        return Err(ApiError::conflict(
            "github.app_missing",
            "Configure the Gateway's GitHub App before running Scale Set proof cleanup.",
        ));
    };
    if app.identity.app_id != PRIVATE_PROOF_APP_ID {
        return Err(ApiError::conflict(
            "scaleset.not_authorized",
            format!(
                "Configured GitHub App {} does not match approved App {PRIVATE_PROOF_APP_ID} for private repository proof cleanup.",
                app.identity.app_id
            ),
        ));
    }

    let Some(proof_node) = configured_private_proof_node() else {
        return Err(ApiError::conflict(
            "scaleset.not_authorized",
            "private repository proof cleanup is disabled until ORBIT_PRIVATE_PROOF_NODE is configured",
        ));
    };

    // Lock out concurrent proof admission and concurrent cleanup across the Hub and proof node.
    let claim = state
        .locks
        .try_claim([
            Key::new(ResourceKind::CiScaleSet, "global"),
            Key::new(ResourceKind::CiScaleSet, format!("node:{proof_node}")),
        ])
        .map_err(|_| {
            ApiError::conflict(
                "ci.scaleset_busy",
                "Another CI Scale Set proof or cleanup is already running (Max 1).",
            )
        })?;

    let target_op_id = req.operation_id;
    let op = db::transaction(async |_| {
        let Some(orig_op) = db::get_operation(target_op_id).await? else {
            return Ok(Err(ApiError::not_found(format!(
                "Operation {target_op_id} not found."
            ))));
        };
        if orig_op.kind != KIND {
            return Ok(Err(ApiError::conflict(
                "scaleset.cleanup_ineligible",
                format!(
                    "Operation {target_op_id} has kind {:?}, expected {KIND}.",
                    orig_op.kind
                ),
            )));
        }
        let Some(record) = sdb::get(target_op_id).await? else {
            return Ok(Err(ApiError::conflict(
                "scaleset.cleanup_ineligible",
                format!("Operation {target_op_id} has no durable CI Scale Set proof record."),
            )));
        };
        let validated = match validate_cleanup_target(&orig_op, &record) {
            Ok(validated) => validated,
            Err(err) => return Ok(Err(ApiError::conflict(err.code(), err.to_string()))),
        };
        if let Some(active) = sdb::active_or_quarantined().await?
            && active.operation_id != target_op_id
        {
            return Ok(Err(ApiError::conflict(
                "scaleset.cleanup_ineligible",
                format!(
                    "Another non-cleaned CI Scale Set proof ({}) occupies the single-proof slot.",
                    active.operation_id
                ),
            )));
        }

        // Store strictly secret-free auditable metadata; never alter the original failed Operation
        // or release quarantine before verified teardown positively proves absence.
        let input = json!({
            "operation_id": target_op_id.to_string(),
            "target_operation_id": target_op_id.to_string(),
            "run_id": record.run_id,
            "node": record.node,
            "organization": record.organization,
            "installation_id": record.installation_id,
            "repository": record.repository,
            "repository_id": record.repository_id,
            "scale_set_name": record.scale_set_name,
            "runner_group_id": record.runner_group_id,
            "scale_set_id": validated.scale_set_id,
            "session_id": validated.session_id,
        });
        let op = operations::record(&proof_node, CLEANUP_KIND, input).await?;
        Ok(Ok(op))
    })
    .await??;

    operations::run_held(&state, op.clone(), claim, move |state| async move {
        let outcome = run_proof_cleanup(&state, target_op_id).await?;
        serde_json::to_value(outcome).map_err(|err| {
            operations::JobError::from(format!("encode proof cleanup outcome: {err}"))
        })
    });

    Ok(accepted(op))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MacosNativeRequest {
    node: String,
    opt_in: bool,
    scale_set_name: String,
    organization: String,
    installation_id: i64,
    repository: String,
    repository_id: i64,
    workflow_path: String,
    git_ref: String,
    head_sha: String,
    run_id: i64,
    run_attempt: u32,
    job_name: String,
    job_id: i64,
    #[serde(default)]
    wait_timeout_seconds: Option<u64>,
    #[serde(default)]
    job_timeout_seconds: Option<u64>,
    #[serde(default)]
    teardown_timeout_seconds: Option<u64>,
}

async fn start_macos_native(
    state: Inject<AppState>,
    hub: Inject<MacosScaleSetHub>,
    body: Bytes,
) -> ApiResult<Response> {
    let req: MacosNativeRequest = serde_json::from_slice(&body).map_err(|err| {
        ApiError::validation("body", format!("invalid macos_native request: {err}"))
    })?;
    let validated = validate_macos_native_request(&state, req)?;

    let Some(node) = db::get_node(&validated.node).await? else {
        return Err(ApiError::not_found(format!(
            "Node {} not found.",
            validated.node
        )));
    };
    let has_seal_key = db::node_seal_key(&node.name).await?.flatten().is_some();
    if node.platform != "macos"
        || !node.agent
        || !state.presence.is_online(&node.name)
        || !has_seal_key
    {
        return Err(ApiError::conflict(
            "ci.node_unavailable",
            format!(
                "Target native macOS node {} must be an online enrolled macOS agent with an active seal key.",
                node.name
            ),
        ));
    }

    let Some(app) = db::github::app().await? else {
        return Err(ApiError::conflict(
            "github.app_missing",
            "Configure the Gateway's GitHub App before running a native macOS Scale Set assignment.",
        ));
    };
    if app.identity.app_id != MACOS_NATIVE_APPROVED_APP_ID {
        return Err(ApiError::conflict(
            "scaleset.not_authorized",
            format!(
                "Configured GitHub App {} does not match approved App {MACOS_NATIVE_APPROVED_APP_ID} for private native macOS workloads.",
                app.identity.app_id
            ),
        ));
    }

    let repository_full = validated.approved_job.repository_full_name();
    let input = json!({
        "run_id": validated.run_id,
        "node": validated.node,
        "target": "macos_native",
        "scale_set_name": validated.approved_job.scale_set_name,
        "organization": validated.approved_job.target.organization,
        "installation_id": validated.approved_job.target.installation_id,
        "repository": repository_full,
        "repository_id": validated.approved_job.target.repository_id,
        "workflow_path": validated.approved_job.workflow_path,
        "git_ref": validated.approved_job.git_ref,
        "head_sha": validated.approved_job.head_sha,
        "workflow_run_id": validated.approved_job.run_id,
        "run_attempt": validated.approved_job.run_attempt,
        "job_name": validated.approved_job.job_name,
        "job_id": validated.approved_job.job_id,
        "wait_timeout_seconds": validated.wait_timeout.as_secs(),
        "job_timeout_seconds": validated.job_timeout.as_secs(),
        "teardown_timeout_seconds": validated.teardown_timeout.as_secs(),
    });

    // Verified quarantine recovery pre-admission: short-circuits with zero NATS/GitHub calls when
    // no quarantined records exist; clears quarantine ONLY when both Technician and Hub cleanup
    // positively verify.
    reconcile_quarantined_macos_state(
        &state,
        &hub,
        &node.name,
        Some(&validated.approved_job.scale_set_name),
    )
    .await
    .map_err(|err| ApiError::conflict("scaleset.state_error", err.to_string()))?;

    let op_claim = db::transaction(async |_| {
        let occupancy = mdb::host_slot_occupancy(&node.name).await?;
        if occupancy.quarantined_slots >= MACOS_NATIVE_HOST_SLOT_COUNT {
            return Ok(Err(ApiError::conflict(
                "ci.scaleset_quarantined",
                format!(
                    "All {MACOS_NATIVE_HOST_SLOT_COUNT} host-wide native macOS slots on {} are quarantined pending verified cleanup.",
                    node.name
                ),
            )));
        }
        let existing_set =
            mdb::active_or_quarantined_set_by_label(&validated.approved_job.scale_set_name).await?;
        if let Some(ref set_rec) = existing_set
            && set_rec.phase == mdb::SetPhase::Quarantined
        {
            return Ok(Err(ApiError::conflict(
                "ci.scaleset_quarantined",
                format!(
                    "Previous Scale Set {} for {} is quarantined pending verified cleanup: {}",
                    set_rec.scale_set_name,
                    set_rec.repository,
                    set_rec
                        .quarantine_reason
                        .as_deref()
                        .unwrap_or("ambiguous teardown")
                ),
            )));
        }
        let existing_label =
            mdb::find_active_or_quarantined_by_label(&validated.approved_job.scale_set_name)
                .await?;
        if let Some(ref assign_rec) = existing_label
            && assign_rec.phase == mdb::AssignmentPhase::Quarantined
        {
            return Ok(Err(ApiError::conflict(
                "ci.scaleset_quarantined",
                format!(
                    "Previous assignment {} for label {} is quarantined pending verified cleanup: {}",
                    assign_rec.run_id,
                    assign_rec.scale_set_name,
                    assign_rec
                        .quarantine_reason
                        .as_deref()
                        .unwrap_or("ambiguous cleanup")
                ),
            )));
        }
        if let Some(dup) = mdb::find_duplicate_active_job(
            validated.approved_job.target.repository_id,
            validated.approved_job.run_id,
            validated.approved_job.run_attempt,
            validated.approved_job.job_id,
            &validated.approved_job.job_name,
        )
        .await?
        {
            return Ok(Err(ApiError::conflict(
                "ci.scaleset_duplicate_job",
                format!(
                    "Workflow job {} (id {}) in run {} attempt {} is already tracked by assignment {}.",
                    dup.job_name, dup.job_id, dup.workflow_run_id, dup.run_attempt, dup.run_id
                ),
            )));
        }
        if let Some(ref assign_rec) = existing_label {
            return Ok(Err(ApiError::conflict(
                "ci.scaleset_busy",
                format!(
                    "Scale Set label {} is already in use by active assignment {} (single-job per label).",
                    assign_rec.scale_set_name, assign_rec.run_id
                ),
            )));
        }
        if let Some(ref set_rec) = existing_set {
            return Ok(Err(ApiError::conflict(
                "ci.scaleset_busy",
                format!(
                    "Scale Set {} is still active or tearing down ({:?}); retry after cleanup settles.",
                    set_rec.scale_set_name, set_rec.phase
                ),
            )));
        }

        let has_waiters = mdb::has_waiting_assignments(&node.name).await?;
        let assigned_slot = if has_waiters {
            None
        } else {
            occupancy.free_slot
        };
        let wake_existing = has_waiters && occupancy.free_slot.is_some();

        let op = operations::record(&node.name, MACOS_NATIVE_KIND, input.clone()).await?;
        mdb::insert_assignment(
            &mdb::NewAssignmentRecord {
                operation_id: op.id,
                run_id: &validated.run_id,
                node: &validated.node,
                host_slot: assigned_slot,
                organization: &validated.approved_job.target.organization,
                organization_id: validated.approved_job.target.organization_id,
                installation_id: validated.approved_job.target.installation_id,
                repository: &repository_full,
                repository_id: validated.approved_job.target.repository_id,
                scale_set_name: &validated.approved_job.scale_set_name,
                runner_group_id: DEFAULT_RUNNER_GROUP_ID,
                workflow_path: &validated.approved_job.workflow_path,
                git_ref: &validated.approved_job.git_ref,
                head_sha: &validated.approved_job.head_sha,
                workflow_run_id: validated.approved_job.run_id,
                run_attempt: validated.approved_job.run_attempt,
                job_name: &validated.approved_job.job_name,
                job_id: validated.approved_job.job_id,
            },
            Utc::now(),
        )
        .await?;
        Ok(Ok((op, assigned_slot, wake_existing)))
    })
    .await??;

    let (op, claimed_slot, wake_existing) = op_claim;
    if wake_existing {
        state.macos_scaleset_slot_wake.send_modify(|v| {
            *v = v.wrapping_add(1);
        });
    }

    let mut cfg = validated;
    cfg.host_slot = claimed_slot;
    let op_id = op.id;
    let hub = (*hub).clone();
    operations::run(&state, op.clone(), move |state| async move {
        let outcome = run_macos_assignment(&state, &hub, op_id, cfg).await?;
        serde_json::to_value(outcome)
            .map_err(|err| operations::JobError::from(format!("encode macos outcome: {err}")))
    });

    Ok(accepted(op))
}

fn validate_macos_native_request(
    state: &AppState,
    req: MacosNativeRequest,
) -> ApiResult<MacosAssignmentConfig> {
    if !req.opt_in {
        return Err(ApiError::validation(
            "opt_in",
            "explicit opt_in: true is required for native macOS bare-host execution",
        ));
    }
    let Some(approved_node) = configured_macos_native_node() else {
        return Err(ApiError::conflict(
            "ci.macos_native_disabled",
            "Native macOS CI Scale Set node is not configured (set ORBIT_MACOS_NATIVE_NODE).",
        ));
    };
    if req.node != approved_node {
        return Err(ApiError::validation(
            "node",
            format!("native macOS Scale Set workloads are restricted to node {approved_node}"),
        ));
    }
    if !valid_macos_scale_set_name(&req.scale_set_name) {
        let prefix = configured_macos_native_label_prefix();
        return Err(ApiError::validation(
            "scale_set_name",
            format!(
                "scale_set_name must start with '{prefix}' and use 1..=63 lowercase letters, digits or '-'"
            ),
        ));
    }
    if !req
        .organization
        .eq_ignore_ascii_case(MACOS_NATIVE_APPROVED_ORGANIZATION)
    {
        return Err(ApiError::validation(
            "organization",
            format!(
                "organization must be approved organization {MACOS_NATIVE_APPROVED_ORGANIZATION}"
            ),
        ));
    }
    if req.installation_id != MACOS_NATIVE_APPROVED_INSTALLATION_ID {
        return Err(ApiError::validation(
            "installation_id",
            format!(
                "installation_id must be approved installation {MACOS_NATIVE_APPROVED_INSTALLATION_ID}"
            ),
        ));
    }
    validate_private_repository_identity(&req.organization, &req.repository, req.repository_id)
        .map_err(|msg| ApiError::validation("repository", msg))?;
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
    if req.job_id <= 0 {
        return Err(ApiError::validation(
            "job_id",
            "job_id must be a positive GitHub Actions workflow job ID",
        ));
    }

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

    if !state.macos_scaleset_policy.is_enabled() {
        return Err(ApiError::conflict(
            "ci.macos_native_disabled",
            "Native macOS CI Scale Set execution is disabled on the Gateway.",
        ));
    }
    let Some(entry) = state
        .macos_scaleset_policy
        .match_request(&MacosNativeMatch {
            organization: &req.organization,
            installation_id: req.installation_id,
            repository: &req.repository,
            repository_id: req.repository_id,
            scale_set_name: &req.scale_set_name,
            workflow_path: &req.workflow_path,
            git_ref: &req.git_ref,
            head_sha: &req.head_sha,
            job_name: &req.job_name,
        })
    else {
        return Err(ApiError::validation(
            "repository",
            "request does not match any allowlisted private native macOS workload",
        ));
    };
    let target = PrivateRepoTarget::from_macos_allowlist(entry)
        .map_err(|err| ApiError::validation("repository", err.to_string()))?;

    let run_id = format!("macos-{}", &Uuid::new_v4().simple().to_string()[..12]);
    Ok(MacosAssignmentConfig {
        run_id,
        node: req.node,
        host_slot: None,
        approved_job: MacosApprovedJob {
            target,
            scale_set_name: entry.scale_set_name.clone(),
            workflow_path: entry.workflow_path.clone(),
            git_ref: entry.git_ref.clone(),
            head_sha: entry.head_sha.clone(),
            run_id: req.run_id,
            run_attempt: req.run_attempt,
            job_name: req.job_name,
            job_id: req.job_id,
            allowed_actors: entry.allowed_actors.clone(),
        },
        wait_timeout: Duration::from_secs(wait_secs),
        job_timeout: Duration::from_secs(job_secs),
        teardown_timeout: Duration::from_secs(teardown_secs),
    })
}

struct ResolvedTarget {
    scope: ScaleSetScope,
    organization: String,
    installation_id: i64,
    repository_owner: String,
    repository_name: String,
    repository_id: i64,
}

fn resolve_target(req: &ProofRequest) -> ApiResult<ResolvedTarget> {
    if req
        .repository
        .as_deref()
        .is_some_and(|repo| repo.eq_ignore_ascii_case(PRIVATE_PROOF_REPOSITORY))
    {
        // Temporary private repository-scoped proof on the configured proof node only; never silently default.
        let Some(pinned_id) = pinned_private_proof_repository_id() else {
            return Err(ApiError::validation(
                "repository_id",
                "private repository proof is disabled until PRIVATE_PROOF_REPOSITORY_ID is pinned",
            ));
        };
        let Some(pinned_node) = configured_private_proof_node() else {
            return Err(ApiError::validation(
                "node",
                "private repository proof is disabled until ORBIT_PRIVATE_PROOF_NODE is configured",
            ));
        };
        if req.node != pinned_node {
            return Err(ApiError::validation(
                "node",
                format!("private repository proof is restricted to node {pinned_node}"),
            ));
        }
        let Some(organization) = req.organization.as_deref() else {
            return Err(ApiError::validation(
                "organization",
                format!(
                    "organization is required and must be {PRIVATE_PROOF_ORGANIZATION} for private repository proofs"
                ),
            ));
        };
        if !organization.eq_ignore_ascii_case(PRIVATE_PROOF_ORGANIZATION) {
            return Err(ApiError::validation(
                "organization",
                format!("organization must be approved organization {PRIVATE_PROOF_ORGANIZATION}"),
            ));
        }
        if req.installation_id != Some(PRIVATE_PROOF_INSTALLATION_ID) {
            return Err(ApiError::validation(
                "installation_id",
                format!(
                    "installation_id is required and must be approved installation {PRIVATE_PROOF_INSTALLATION_ID}"
                ),
            ));
        }
        if req.repository_id != Some(pinned_id) {
            return Err(ApiError::validation(
                "repository_id",
                format!(
                    "repository_id is required and must be pinned private repository ID {pinned_id}"
                ),
            ));
        }
        return Ok(ResolvedTarget {
            scope: ScaleSetScope::PrivateRepository,
            organization: PRIVATE_PROOF_ORGANIZATION.to_owned(),
            installation_id: PRIVATE_PROOF_INSTALLATION_ID,
            repository_owner: PRIVATE_PROOF_ORGANIZATION.to_owned(),
            repository_name: PRIVATE_PROOF_REPOSITORY_NAME.to_owned(),
            repository_id: pinned_id,
        });
    }

    if let Some(repo) = req.repository.as_deref()
        && !repo.eq_ignore_ascii_case(APPROVED_REPOSITORY)
    {
        return Err(ApiError::validation(
            "repository",
            format!(
                "repository must be approved repository {APPROVED_REPOSITORY} or {PRIVATE_PROOF_REPOSITORY}"
            ),
        ));
    }

    // Existing #189 public organization-scoped proof (preserves optional defaults for #189).
    let organization = req.organization.as_deref().unwrap_or(APPROVED_ORGANIZATION);
    if !organization.eq_ignore_ascii_case(APPROVED_ORGANIZATION) {
        return Err(ApiError::validation(
            "organization",
            format!("organization must be approved organization {APPROVED_ORGANIZATION}"),
        ));
    }
    let installation_id = req.installation_id.unwrap_or(APPROVED_INSTALLATION_ID);
    if installation_id != APPROVED_INSTALLATION_ID {
        return Err(ApiError::validation(
            "installation_id",
            format!("installation_id must be approved installation {APPROVED_INSTALLATION_ID}"),
        ));
    }
    let repository_id = req.repository_id.unwrap_or(APPROVED_REPOSITORY_ID);
    if repository_id != APPROVED_REPOSITORY_ID {
        return Err(ApiError::validation(
            "repository_id",
            format!("repository_id must be approved repository ID {APPROVED_REPOSITORY_ID}"),
        ));
    }
    let (repo_owner, repo_name) = APPROVED_REPOSITORY
        .split_once('/')
        .expect("approved repository contains owner/name");
    Ok(ResolvedTarget {
        scope: ScaleSetScope::PublicOrganization,
        organization: APPROVED_ORGANIZATION.to_owned(),
        installation_id: APPROVED_INSTALLATION_ID,
        repository_owner: repo_owner.to_owned(),
        repository_name: repo_name.to_owned(),
        repository_id: APPROVED_REPOSITORY_ID,
    })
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
    let target = resolve_target(&req)?;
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
    if target.scope == ScaleSetScope::PrivateRepository {
        if req.scale_set_name != PRIVATE_PROOF_SCALE_SET_NAME {
            return Err(ApiError::validation(
                "scale_set_name",
                format!(
                    "private repository proof requires pinned scale_set_name {PRIVATE_PROOF_SCALE_SET_NAME}"
                ),
            ));
        }
        if req.workflow_path != PRIVATE_PROOF_WORKFLOW_PATH {
            return Err(ApiError::validation(
                "workflow_path",
                format!(
                    "private repository proof requires pinned workflow_path {PRIVATE_PROOF_WORKFLOW_PATH}"
                ),
            ));
        }
        if req.git_ref != PRIVATE_PROOF_GIT_REF {
            return Err(ApiError::validation(
                "git_ref",
                format!("private repository proof requires pinned git_ref {PRIVATE_PROOF_GIT_REF}"),
            ));
        }
        if req.head_sha != PRIVATE_PROOF_HEAD_SHA {
            return Err(ApiError::validation(
                "head_sha",
                format!(
                    "private repository proof requires pinned head_sha {PRIVATE_PROOF_HEAD_SHA}"
                ),
            ));
        }
        if req.job_name != PRIVATE_PROOF_JOB_NAME {
            return Err(ApiError::validation(
                "job_name",
                format!(
                    "private repository proof requires pinned job_name {PRIVATE_PROOF_JOB_NAME}"
                ),
            ));
        }
        if req.run_attempt != PRIVATE_PROOF_RUN_ATTEMPT {
            return Err(ApiError::validation(
                "run_attempt",
                format!(
                    "private repository proof requires run_attempt {PRIVATE_PROOF_RUN_ATTEMPT}"
                ),
            ));
        }
        if req.job_id.is_none() {
            return Err(ApiError::validation(
                "job_id",
                "private repository proof requires a positive numeric job_id",
            ));
        }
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

    let run_id = format!("proof-{}", &Uuid::new_v4().simple().to_string()[..12]);

    Ok(ProofConfig {
        run_id,
        node: req.node,
        scale_set_name: req.scale_set_name.clone(),
        approved_job: ApprovedJob {
            scope: target.scope,
            organization: target.organization,
            installation_id: target.installation_id,
            repository_owner: target.repository_owner,
            repository_name: target.repository_name,
            repository_id: target.repository_id,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::scaleset::PRIVATE_PROOF_REPOSITORY_ID;

    const TEST_PRIVATE_PROOF_NODE: &str = "linux-ci-node";

    fn private_req() -> ProofRequest {
        ProofRequest {
            node: TEST_PRIVATE_PROOF_NODE.to_owned(),
            scale_set_name: PRIVATE_PROOF_SCALE_SET_NAME.to_owned(),
            organization: Some(PRIVATE_PROOF_ORGANIZATION.to_owned()),
            installation_id: Some(PRIVATE_PROOF_INSTALLATION_ID),
            repository: Some(PRIVATE_PROOF_REPOSITORY.to_owned()),
            repository_id: Some(PRIVATE_PROOF_REPOSITORY_ID),
            workflow_path: PRIVATE_PROOF_WORKFLOW_PATH.to_owned(),
            git_ref: PRIVATE_PROOF_GIT_REF.to_owned(),
            head_sha: PRIVATE_PROOF_HEAD_SHA.to_owned(),
            run_id: 900_001,
            run_attempt: PRIVATE_PROOF_RUN_ATTEMPT,
            job_name: PRIVATE_PROOF_JOB_NAME.to_owned(),
            job_id: Some(800_001),
            image_alias: "orbit-ci-runner-2.339.0".to_owned(),
            image_fingerprint: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .to_owned(),
            limits: ResourceLimits::default(),
            wait_timeout_seconds: None,
            job_timeout_seconds: None,
            teardown_timeout_seconds: None,
        }
    }

    #[test]
    fn validate_request_accepts_exact_private_pin_and_rejects_omissions_or_drift() {
        crate::github::scaleset::with_test_private_proof_node(None, || {
            assert!(
                validate_request(private_req()).is_err(),
                "unset ORBIT_PRIVATE_PROOF_NODE must fail closed"
            );
        });

        crate::github::scaleset::with_test_private_proof_node(
            Some(TEST_PRIVATE_PROOF_NODE),
            || {
                let cfg = validate_request(private_req()).expect("exact pinned private request");
                assert_eq!(cfg.approved_job.scope, ScaleSetScope::PrivateRepository);
                assert_eq!(cfg.approved_job.repository_id, PRIVATE_PROOF_REPOSITORY_ID);
                assert_eq!(cfg.node, TEST_PRIVATE_PROOF_NODE);

                type ReqMutator = fn(&mut ProofRequest);
                let mutations: [(&str, ReqMutator); 14] = [
                    ("missing_org", |r| r.organization = None),
                    ("missing_installation", |r| r.installation_id = None),
                    ("missing_repo_id", |r| r.repository_id = None),
                    ("wrong_node", |r| r.node = "worker-ci-1".to_owned()),
                    ("arbitrary_repo", |r| {
                        r.repository = Some("hardimpactdev/arbitrary".to_owned());
                    }),
                    ("wrong_repo_id", |r| r.repository_id = Some(42)),
                    ("private_id_without_repo", |r| r.repository = None),
                    ("wrong_scale_set_name", |r| {
                        r.scale_set_name = "orbit-ci-other".to_owned();
                    }),
                    ("wrong_workflow", |r| {
                        r.workflow_path = ".github/workflows/other.yml".to_owned();
                    }),
                    ("wrong_git_ref", |r| {
                        r.git_ref = "refs/heads/other".to_owned();
                    }),
                    ("wrong_head_sha", |r| r.head_sha = "a".repeat(40)),
                    ("wrong_job_name", |r| r.job_name = "other-job".to_owned()),
                    ("attempt_2", |r| r.run_attempt = 2),
                    ("missing_job_id", |r| r.job_id = None),
                ];

                for (label, mutate) in mutations {
                    let mut req = private_req();
                    mutate(&mut req);
                    assert!(
                        validate_request(req).is_err(),
                        "{label} must be rejected by private pin validation"
                    );
                }
            },
        );
    }
}

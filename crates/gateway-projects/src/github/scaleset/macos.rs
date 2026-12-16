//! Hub-side opt-in private native macOS GitHub Actions Scale Set orchestrator, host-wide 2-slot
//! coordinator, durable restart reconciliation, and verified quarantine recovery
//! (`ci:scaleset:macos-native`).
//!
//! Enforces:
//! - Explicit opt-in + separate private repository allowlist (`MacosNativePolicy`), never public
//!   `hardimpactdev/orbit`, forks, or the Linux Sabre fixture
//! - Host-wide hard cap of 2 concurrent assignments on `nick` across all projects (no VM
//!   dependency), enforced durably via SQLite partial unique index + reactive watch wakeup (zero
//!   polling loops) so a third assignment waits in strict host-wide FIFO order for a verified clean
//!   slot
//! - Isolated single-job (`X-ScaleSetMaxCapacity: 1`) repository Scale Set per distinct approved
//!   `orbit-ci-nick-*` label: real GitHub JIT configs bind to a Scale Set rather than a specific
//!   `runnerRequestId`, so concurrent jobs on distinct labels (same private repository or distinct
//!   private repositories) run independent single-job Scale Sets sharing the 2 host-wide slots,
//!   while live same-label collisions fail closed (`409 ci.scaleset_busy`)
//! - Repository-scoped GitHub App auth only (`repository_ids: [id]`, live `GET /repos/{owner}/{repo}`
//!   private non-fork check, `POST /repos/{owner}/{repo}/actions/runners/registration-token`, no org
//!   token or org runner group widening)
//! - Direct `JobAssigned` with `runnerRequestId == 0` ONLY with a valid non-nil hyphenated `jobId`
//!   UUID and all private checks; never acquires non-positive IDs; bounded transient poll retries
//!   without advancing `lastMessageId` on failure
//! - Sealed `RunAssignment::MacosNative` dispatch with distinct internal `run_id` and `order_id`
//!   even when sibling assignments share one GitHub `workflow_run_id` (zero Incus metadata,
//!   zeroized transient JSON)
//! - Independent cancellation per Operation, distinguishing proven `CancelOrderReply::Fenced`
//!   pre-start from timeouts, evidence-based `MacosCleanupEvidence` verification, never deleting a
//!   busy/online runner, fail-closed DB persistence, and one unified reconciliation engine for both
//!   Gateway restart recovery and verified quarantine recovery.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use laravel::http::client::reqwest::Method;
use orbit_gateway_core::AppState;
use orbit_gateway_core::db::{
    self,
    scaleset_macos::{self as mdb, AssignmentPhase, NewSetRecord, SetPhase, SlotClaimOutcome},
};
use orbit_gateway_core::operations::{self, JobError, OrderReceiptOutcome, cancel};
use orbit_gateway_core::scaleset_macos::{
    MACOS_NATIVE_APPROVED_APP_ID, MACOS_NATIVE_APPROVED_INSTALLATION_ID,
    MACOS_NATIVE_APPROVED_ORGANIZATION, MACOS_NATIVE_APPROVED_ORGANIZATION_ID, MACOS_NATIVE_EVENT,
    MACOS_NATIVE_HOST_SLOT_COUNT, MACOS_NATIVE_NODE, MacosNativeAllowlistEntry,
    valid_macos_scale_set_name, validate_private_repository_identity,
};
use orbit_proto::action;
use orbit_proto::rpc::{self, CancelOrder, CancelOrderReply};
use orbit_proto::scaleset::{
    CleanupAttestation, MacosRunRequest, MacosRunResult, RunAssignment, RunOutcome,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::time::Instant;
use uuid::Uuid;

use super::auth::{
    RepoInstallationPurpose, exchange_repo_actions_admin_token,
    mint_private_repo_actions_read_token, mint_private_repo_admin_token,
    verify_live_private_repository, verify_repo_installation,
};
use super::client::{
    DEFAULT_RUNNER_GROUP_ID, JobMessage, JobMessageBase, PollMessageError, ScaleSetClient,
    ScaleSetMessage, ScaleSetSession, message_type_category, parse_non_nil_queue_uuid,
    queue_job_id_category, runner_request_id_category,
};
use super::{PrivateRepoTarget, RedactedSecret, ScaleSetError};
use crate::github::{Credentials, request, send};

const RECOVERY_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(60);
const RECOVERY_CANCEL_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const RECOVERY_RECEIPT_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const RECOVERY_JOURNAL_RECALL_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_SLICE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_TRANSIENT_POLL_RETRIES: u32 = 5;
const TRANSIENT_POLL_BASE_BACKOFF: Duration = Duration::from_millis(50);
const MAX_TRANSIENT_POLL_BACKOFF: Duration = Duration::from_secs(1);
const COMPLETION_REST_POLL_INTERVAL: Duration = Duration::from_millis(250);
const MAX_TRANSIENT_REST_RETRIES: u32 = 4;

/// Validated, secret-free inputs for one private native macOS Scale Set assignment.
#[derive(Debug, Clone)]
pub struct MacosAssignmentConfig {
    pub run_id: String,
    pub node: String,
    pub host_slot: Option<u8>,
    pub approved_job: MacosApprovedJob,
    pub wait_timeout: Duration,
    pub job_timeout: Duration,
    pub teardown_timeout: Duration,
}

/// Exact approved private job tuple for a native macOS Scale Set assignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacosApprovedJob {
    pub target: PrivateRepoTarget,
    pub scale_set_name: String,
    pub workflow_path: String,
    pub git_ref: String,
    pub head_sha: String,
    pub run_id: i64,
    pub run_attempt: u32,
    pub job_name: String,
    pub job_id: i64,
    pub allowed_actors: Vec<String>,
}

impl MacosApprovedJob {
    /// Expected `jobWorkflowRef` from GitHub Actions Scale Set queue messages:
    /// `{owner}/{repo}/{workflow_path}@{git_ref}`.
    #[must_use]
    pub fn expected_workflow_ref(&self) -> String {
        format!(
            "{}/{}/{}@{}",
            self.target.organization, self.target.repository_name, self.workflow_path, self.git_ref
        )
    }

    /// Canonical `owner/name` repository slug.
    #[must_use]
    pub fn repository_full_name(&self) -> String {
        self.target.full_name()
    }
}

/// Authoritative queue correlation identity for a single private native macOS Scale Set job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacosQueueJobIdentity {
    /// Standard positive `runnerRequestId > 0` identity (`JobAvailable` or positive `JobAssigned`).
    RequestId {
        runner_request_id: i64,
        queue_job_id: String,
    },
    /// Private-only direct `JobAssigned` with explicit numeric `runnerRequestId == 0`, identified
    /// solely by a valid non-nil hyphenated `jobId` UUID. Never acquirable via `acquirejobs`.
    DirectAssignedUuid(Uuid),
}

impl MacosQueueJobIdentity {
    /// Returns the positive `runnerRequestId` when present, or `None` for direct zero-ID
    /// `JobAssigned` deliveries (matching nullable `ci_scaleset_macos_assignments.runner_request_id`).
    #[must_use]
    pub const fn positive_request_id(&self) -> Option<i64> {
        match self {
            Self::RequestId {
                runner_request_id, ..
            } => Some(*runner_request_id),
            Self::DirectAssignedUuid(_) => None,
        }
    }

    /// Returns the correlated queue `jobId` string.
    #[must_use]
    pub fn queue_job_id_string(&self) -> String {
        match self {
            Self::RequestId { queue_job_id, .. } => queue_job_id.clone(),
            Self::DirectAssignedUuid(uuid) => uuid.to_string(),
        }
    }

    /// Safe static diagnostic category for this identity.
    #[must_use]
    pub const fn id_category(&self) -> &'static str {
        match self {
            Self::RequestId { .. } => "positive",
            Self::DirectAssignedUuid(_) => "zero_uuid",
        }
    }
}

/// Secret-free summary returned by the Hub Operation on completion.
#[derive(Debug, Clone, Serialize)]
pub struct MacosAssignmentOutcome {
    pub run_id: String,
    pub node: String,
    pub host_slot: u8,
    pub scale_set_id: i64,
    pub scale_set_name: String,
    pub session_id: String,
    pub runner_request_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_job_id: Option<String>,
    pub job_id: i64,
    pub job_name: String,
    pub runner_id: i64,
    pub runner_name: String,
    pub job_result: String,
    pub runner: MacosRunResult,
    pub teardown_verified: bool,
}

/// Process-wide Hub coordinator serializing Scale Set teardown and reconciliation locks across
/// live operations, startup recovery, and pre-admission quarantine recovery.
///
/// Lock order invariant: `assignment_lock` -> `set_lock`.
#[derive(Clone, Default)]
pub struct MacosScaleSetHub {
    inner: Arc<MacosScaleSetHubInner>,
}

#[derive(Default)]
struct MacosScaleSetHubInner {
    assignment_locks: Mutex<HashMap<Uuid, Arc<Mutex<()>>>>,
    set_locks: Mutex<HashMap<Uuid, Arc<Mutex<()>>>>,
}

impl MacosScaleSetHub {
    async fn assignment_lock(&self, operation_id: Uuid) -> Arc<Mutex<()>> {
        let mut locks = self.inner.assignment_locks.lock().await;
        Arc::clone(
            locks
                .entry(operation_id)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    async fn set_lock(&self, set_record_id: Uuid) -> Arc<Mutex<()>> {
        let mut locks = self.inner.set_locks.lock().await;
        Arc::clone(
            locks
                .entry(set_record_id)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }
}

fn db_job_err(err: impl std::fmt::Display) -> JobError {
    JobError::coded(
        "scaleset.state_error",
        format!("persist native macOS Scale Set state: {err}"),
    )
}

fn wake_slot_waiters(state: &AppState) {
    state.macos_scaleset_slot_wake.send_modify(|v| {
        *v = v.wrapping_add(1);
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IncomingJobKind {
    Available,
    Assigned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcquisitionMode {
    /// Positive `runnerRequestId > 0` from `JobAvailable` that must be acquired via `acquirejobs`.
    Acquire(i64),
    /// Direct `JobAssigned` (either positive `runnerRequestId` or private `0 + UUID`); never
    /// calls `acquirejobs`.
    DirectAssigned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MatchedQueueJob {
    identity: MacosQueueJobIdentity,
    acquisition: AcquisitionMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CompletionIdentityMatch {
    SameJob,
    ConflictingIdentity(String),
    ForeignJob(String),
}

struct OwnedSingleJob {
    set_record_id: Uuid,
    scale_set_id: Option<i64>,
    session_id: Option<String>,
    create_rejected_409: bool,
    generate_jit_attempted: bool,
    runner_name: Option<String>,
    runner_id: Option<i64>,
    order_dispatched: bool,
    technician_cleanup_verified: bool,
}

/// Executes one opt-in private native macOS Scale Set assignment inside a Hub Operation.
pub async fn run_macos_assignment(
    state: &AppState,
    hub: &MacosScaleSetHub,
    operation_id: Uuid,
    cfg: MacosAssignmentConfig,
) -> Result<MacosAssignmentOutcome, JobError> {
    let wait_deadline = Instant::now() + cfg.wait_timeout;

    // 1. If admitted in `waiting_slot` (both host-wide slots were busy), wait reactively in
    //    strict host-wide FIFO order for a verified clean slot on `nick` without polling.
    let host_slot = match cfg.host_slot {
        Some(slot) => slot,
        None => match wait_for_verified_slot(state, operation_id, &cfg.node, wait_deadline).await {
            Ok(slot) => slot,
            Err(err) => {
                // Never claimed a host slot, never created GitHub resources, never sent an order.
                mdb::mark_assignment_cleaned(operation_id, Utc::now())
                    .await
                    .map_err(db_job_err)?;
                wake_slot_waiters(state);
                return Err(err);
            }
        },
    };

    let api = state.github_api.as_ref();
    let (repo_admin_token, actions_read_token) =
        match prepare_private_repo_tokens(api, &cfg.approved_job.target).await {
            Ok(pair) => pair,
            Err(err) => {
                mdb::mark_assignment_cleaned(operation_id, Utc::now())
                    .await
                    .map_err(db_job_err)?;
                wake_slot_waiters(state);
                return Err(err.into_job_error());
            }
        };

    let admin_auth =
        match exchange_repo_actions_admin_token(api, &cfg.approved_job.target, &repo_admin_token)
            .await
        {
            Ok(auth) => auth,
            Err(err) => {
                mdb::mark_assignment_cleaned(operation_id, Utc::now())
                    .await
                    .map_err(db_job_err)?;
                wake_slot_waiters(state);
                return Err(err.into_job_error());
            }
        };
    let client = ScaleSetClient::new(api.to_owned(), admin_auth);

    // 2. Verify no non-cleaned Hub-owned Scale Set or foreign GitHub Scale Set owns this label.
    match mdb::active_or_quarantined_set_by_label(&cfg.approved_job.scale_set_name).await {
        Ok(None) => {}
        Ok(Some(existing)) => {
            mdb::mark_assignment_cleaned(operation_id, Utc::now())
                .await
                .map_err(db_job_err)?;
            wake_slot_waiters(state);
            let err = if existing.phase == SetPhase::Quarantined {
                ScaleSetError::Quarantined(format!(
                    "Scale Set {} for {} is quarantined pending verified cleanup: {}",
                    existing.scale_set_name,
                    existing.repository,
                    existing
                        .quarantine_reason
                        .as_deref()
                        .unwrap_or("awaiting verified cleanup")
                ))
            } else {
                ScaleSetError::ScaleSetExists(format!(
                    "Scale Set {} already has an active Hub-owned incarnation ({:?})",
                    existing.scale_set_name, existing.phase
                ))
            };
            return Err(err.into_job_error());
        }
        Err(err) => {
            // Fail closed on DB error without touching GitHub; keep slot quarantined if cleanup
            // persistence also fails.
            let _ = mdb::mark_assignment_quarantined(
                operation_id,
                false,
                true,
                &format!("failed to read durable macOS Scale Set state: {err}"),
                Utc::now(),
            )
            .await;
            wake_slot_waiters(state);
            return Err(db_job_err(err));
        }
    }

    match client
        .find_scale_set_by_name(DEFAULT_RUNNER_GROUP_ID, &cfg.approved_job.scale_set_name)
        .await
    {
        Ok(None) => {}
        Ok(Some(_)) => {
            mdb::mark_assignment_cleaned(operation_id, Utc::now())
                .await
                .map_err(db_job_err)?;
            wake_slot_waiters(state);
            return Err(ScaleSetError::ScaleSetExists(format!(
                "Scale Set {} already exists; refusing to hijack or modify it",
                cfg.approved_job.scale_set_name
            ))
            .into_job_error());
        }
        Err(err) => {
            mdb::mark_assignment_cleaned(operation_id, Utc::now())
                .await
                .map_err(db_job_err)?;
            wake_slot_waiters(state);
            return Err(err.into_job_error());
        }
    }

    // 3. Persist durable Scale Set intent and bind assignment BEFORE calling `create_scale_set`.
    let set_record_id = Uuid::new_v4();
    let owner_name = format!("orbit-gateway-{}", cfg.run_id);
    let repository_full = cfg.approved_job.repository_full_name();
    if let Err(err) = mdb::insert_set(
        &NewSetRecord {
            id: set_record_id,
            node: &cfg.node,
            organization: &cfg.approved_job.target.organization,
            organization_id: cfg.approved_job.target.organization_id,
            installation_id: cfg.approved_job.target.installation_id,
            repository: &repository_full,
            repository_id: cfg.approved_job.target.repository_id,
            scale_set_name: &cfg.approved_job.scale_set_name,
            runner_group_id: DEFAULT_RUNNER_GROUP_ID,
            owner_name: &owner_name,
        },
        Utc::now(),
    )
    .await
    {
        mdb::mark_assignment_cleaned(operation_id, Utc::now())
            .await
            .map_err(db_job_err)?;
        wake_slot_waiters(state);
        return Err(db_job_err(err));
    }

    if let Err(err) = mdb::bind_assignment_set_intent(operation_id, set_record_id, Utc::now()).await
    {
        let _ = mdb::mark_set_cleaned(set_record_id, Utc::now()).await;
        let _ = mdb::mark_assignment_quarantined(
            operation_id,
            false,
            true,
            &format!("failed to bind macOS Scale Set intent: {err}"),
            Utc::now(),
        )
        .await;
        wake_slot_waiters(state);
        return Err(db_job_err(err));
    }

    let mut owned = OwnedSingleJob {
        set_record_id,
        scale_set_id: None,
        session_id: None,
        create_rejected_409: false,
        generate_jit_attempted: false,
        runner_name: None,
        runner_id: None,
        order_dispatched: false,
        technician_cleanup_verified: true,
    };

    // 4. Create the single-job Scale Set (`max 1`) and run the assignment, followed by
    //    unconditional bounded settling teardown on all paths.
    let outcome = execute_single_job_assignment(
        state,
        operation_id,
        api,
        host_slot,
        &client,
        &actions_read_token,
        &owner_name,
        &cfg,
        wait_deadline,
        &mut owned,
    )
    .await;

    let set_phase_res = if !owned.order_dispatched && owned.technician_cleanup_verified {
        mdb::mark_technician_cleanup_verified(
            operation_id,
            None,
            Some(AssignmentPhase::TearingDown),
            Utc::now(),
        )
        .await
    } else {
        mdb::set_assignment_phase(operation_id, AssignmentPhase::TearingDown, Utc::now()).await
    };

    let hub_teardown = cancel::settling(async {
        let mut first_err: Option<ScaleSetError> = None;

        if let Err(err) = set_phase_res {
            first_err.get_or_insert_with(|| {
                ScaleSetError::Quarantined(format!(
                    "failed to persist TearingDown phase before cleanup: {err}"
                ))
            });
        }

        // 4a. Always verify owned ephemeral runner absence (never deleting a busy/online runner).
        if let Some(scale_set_id) = owned.scale_set_id {
            if let Some(runner_id) = owned.runner_id {
                match tokio::time::timeout(
                    cfg.teardown_timeout,
                    verify_and_remove_macos_runner_by_id(
                        &client,
                        scale_set_id,
                        runner_id,
                        owned.runner_name.as_deref(),
                    ),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        first_err.get_or_insert(err);
                    }
                    Err(_) => {
                        first_err.get_or_insert_with(|| {
                            ScaleSetError::Quarantined(
                                "ephemeral macOS runner absence check timed out".into(),
                            )
                        });
                    }
                }
            } else if owned.generate_jit_attempted {
                if let Some(runner_name) = owned.runner_name.as_deref() {
                    match tokio::time::timeout(
                        cfg.teardown_timeout,
                        verify_and_remove_macos_runner_by_name(&client, scale_set_id, runner_name),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            first_err.get_or_insert(err);
                        }
                        Err(_) => {
                            first_err.get_or_insert_with(|| {
                                ScaleSetError::Quarantined(
                                    "interrupted macOS runner absence check timed out".into(),
                                )
                            });
                        }
                    }
                } else {
                    first_err.get_or_insert_with(|| {
                        ScaleSetError::Quarantined(
                            "interrupted JIT generation missing persisted runner_name".into(),
                        )
                    });
                }
            }
        }

        // 4b. Serialize Scale Set teardown under `set_lock`, verify no sibling non-cleaned
        //     assignment references this Scale Set (failing closed on DB error), and never tear
        //     down a Scale Set whose owned runner is still busy/unverified.
        let set_lock = hub.set_lock(owned.set_record_id).await;
        let _set_guard = set_lock.lock().await;
        if let Some(err) = &first_err {
            let reason = format!(
                "refusing Scale Set teardown while owned runner or DB state is unverified: {err}"
            );
            let _ = mdb::mark_set_quarantined(owned.set_record_id, &reason, Utc::now()).await;
        } else if owned.create_rejected_409 {
            // Definitively rejected with HTTP 409: foreign Scale Set owns this name; created nothing.
            if let Err(err) = mdb::mark_set_cleaned(owned.set_record_id, Utc::now()).await {
                first_err.get_or_insert_with(|| {
                    ScaleSetError::Quarantined(format!(
                        "failed to mark 409-rejected Scale Set record cleaned (failing closed): {err}"
                    ))
                });
            }
        } else {
            match mdb::count_other_non_cleaned_assignments_for_set(
                owned.set_record_id,
                operation_id,
            )
            .await
            {
                Ok(0) => {
                    match tokio::time::timeout(
                        cfg.teardown_timeout,
                        verified_set_teardown(
                            &client,
                            owned.set_record_id,
                            owned.scale_set_id,
                            owned.session_id.as_deref(),
                            &cfg.approved_job.scale_set_name,
                            DEFAULT_RUNNER_GROUP_ID,
                        ),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            first_err.get_or_insert(err);
                        }
                        Err(_) => {
                            let reason = "native macOS Scale Set session/set teardown timed out";
                            let _ =
                                mdb::mark_set_quarantined(owned.set_record_id, reason, Utc::now())
                                    .await;
                            first_err.get_or_insert_with(|| {
                                ScaleSetError::Quarantined(reason.into())
                            });
                        }
                    }
                }
                Ok(other_count) => {
                    tracing::warn!(
                        set_record_id = %owned.set_record_id,
                        other_count,
                        "skipping macOS Scale Set teardown because sibling non-cleaned assignment(s) reference it"
                    );
                }
                Err(err) => {
                    let reason = format!(
                        "could not verify sibling Scale Set references before teardown (failing closed): {err}"
                    );
                    let _ =
                        mdb::mark_set_quarantined(owned.set_record_id, &reason, Utc::now()).await;
                    first_err.get_or_insert(ScaleSetError::Quarantined(reason));
                }
            }
        }

        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    })
    .await;

    let hub_clean = hub_teardown.is_ok();
    let tech_clean = owned.technician_cleanup_verified;
    let now = Utc::now();

    if hub_clean && tech_clean {
        if let Err(err) = mdb::mark_assignment_cleaned(operation_id, now).await {
            tracing::error!(run_id = %cfg.run_id, %err, "failed to mark macOS assignment cleaned");
            return Err(db_job_err(err));
        }
        wake_slot_waiters(state);
    } else {
        let mut reasons = Vec::new();
        if let Err(err) = &hub_teardown {
            reasons.push(format!("hub cleanup unverified: {err}"));
        }
        if !tech_clean {
            reasons.push("technician macos_native slot cleanup unverified or ambiguous".into());
        }
        let reason = reasons.join("; ");
        if let Err(err) =
            mdb::mark_assignment_quarantined(operation_id, hub_clean, tech_clean, &reason, now)
                .await
        {
            tracing::error!(run_id = %cfg.run_id, %err, "failed to persist macOS quarantine state");
            wake_slot_waiters(state);
            return Err(db_job_err(err));
        }
        wake_slot_waiters(state);
        return match outcome {
            Ok(_) => Err(ScaleSetError::Quarantined(reason).into_job_error()),
            Err(run_err) => {
                tracing::error!(
                    run_id = %cfg.run_id,
                    host_slot,
                    quarantine_reason = %reason,
                    primary_code = %run_err.code(),
                    "native macOS Scale Set assignment quarantined after execution error"
                );
                Err(run_err)
            }
        };
    }

    match outcome {
        Ok(mut res) => {
            res.teardown_verified = true;
            Ok(res)
        }
        Err(err) => Err(err),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-job execution binds Gateway state, operation ID, GitHub client/tokens, config, deadline, and teardown ownership"
)]
async fn execute_single_job_assignment(
    state: &AppState,
    operation_id: Uuid,
    api: &str,
    host_slot: u8,
    client: &ScaleSetClient,
    actions_read_token: &RedactedSecret,
    owner_name: &str,
    cfg: &MacosAssignmentConfig,
    wait_deadline: Instant,
    owned: &mut OwnedSingleJob,
) -> Result<MacosAssignmentOutcome, JobError> {
    // 1. Create single-job Scale Set (`RunnerSetting.disableUpdate = true`, sole label).
    let scale_set = match client
        .create_scale_set(&cfg.approved_job.scale_set_name, DEFAULT_RUNNER_GROUP_ID)
        .await
    {
        Ok(ss) => ss,
        Err(ScaleSetError::ScaleSetExists(msg)) => {
            owned.create_rejected_409 = true;
            return Err(ScaleSetError::ScaleSetExists(msg).into_job_error());
        }
        Err(err) => return Err(err.into_job_error()),
    };
    owned.scale_set_id = Some(scale_set.id);

    mdb::record_set_scale_set_id(owned.set_record_id, scale_set.id, Utc::now())
        .await
        .map_err(db_job_err)?;
    mdb::bind_assignment_scale_set_id(operation_id, scale_set.id, Utc::now())
        .await
        .map_err(db_job_err)?;

    mdb::set_set_phase(owned.set_record_id, SetPhase::CreatingSession, Utc::now())
        .await
        .map_err(db_job_err)?;

    let mut session = client
        .create_session(scale_set.id, owner_name)
        .await
        .map_err(ScaleSetError::into_job_error)?;
    owned.session_id = Some(session.session_id.clone());

    mdb::record_set_session_id(owned.set_record_id, &session.session_id, Utc::now())
        .await
        .map_err(db_job_err)?;

    let mut last_message_id: i64 = 0;
    let mut seen_message_ids: HashSet<i64> = HashSet::new();

    // 2. Wait bounded for the exact approved private job (`X-ScaleSetMaxCapacity: 1`), retrying
    //    only genuinely transient upstream poll failures without advancing `last_message_id`.
    let (queue_identity, acquisition, pending_ack_message_id) = wait_for_approved_macos_job(
        client,
        scale_set.id,
        &mut session,
        &cfg.approved_job,
        &mut last_message_id,
        &mut seen_message_ids,
        wait_deadline,
    )
    .await?;

    // 3. Double-check GitHub REST attempt, runnable job (including sole job targeting label),
    //    non-fork private repo/head_repo, allowlisted actor, and fresh live private visibility.
    verify_macos_github_run_and_job(api, actions_read_token, &cfg.approved_job)
        .await
        .map_err(ScaleSetError::into_job_error)?;
    verify_live_private_repository(api, actions_read_token, &cfg.approved_job.target)
        .await
        .map_err(ScaleSetError::into_job_error)?;

    // 4. For positive-ID `JobAvailable`, persist `AcquiringJob` and call `acquirejobs`; for direct
    //    `JobAssigned` (including `0 + UUID`), persist nullable `runner_request_id` without
    //    calling `acquirejobs`. Only acknowledge and advance `last_message_id` after success.
    let queue_job_id_str = queue_identity.queue_job_id_string();
    match acquisition {
        AcquisitionMode::Acquire(runner_request_id) => {
            mdb::record_acquiring_job(
                operation_id,
                runner_request_id,
                Some(&queue_job_id_str),
                Utc::now(),
            )
            .await
            .map_err(db_job_err)?;
            client
                .acquire_job(scale_set.id, &mut session, runner_request_id)
                .await
                .map_err(ScaleSetError::into_job_error)?;
        }
        AcquisitionMode::DirectAssigned => {
            mdb::record_direct_assigned_job(
                operation_id,
                queue_identity.positive_request_id(),
                Some(&queue_job_id_str),
                Utc::now(),
            )
            .await
            .map_err(db_job_err)?;
        }
    }

    client
        .delete_message(scale_set.id, &mut session, pending_ack_message_id)
        .await
        .map_err(ScaleSetError::into_job_error)?;
    last_message_id = last_message_id.max(pending_ack_message_id);
    seen_message_ids.insert(pending_ack_message_id);

    // 5. Persist deterministic `runner_name` BEFORE calling `generatejitconfig`.
    let short_id = &Uuid::new_v4().simple().to_string()[..12];
    let runner_name = format!("orbit-ci-nick-{short_id}");
    mdb::record_generating_jit(operation_id, &runner_name, Utc::now())
        .await
        .map_err(db_job_err)?;
    owned.generate_jit_attempted = true;
    owned.runner_name = Some(runner_name.clone());

    let generated = client
        .generate_jit_config(scale_set.id, &runner_name)
        .await
        .map_err(ScaleSetError::into_job_error)?;
    owned.runner_id = Some(generated.runner.id);

    struct ZeroizingValue(serde_json::Value);
    impl Drop for ZeroizingValue {
        fn drop(&mut self) {
            orbit_proto::seal::zeroize_value(&mut self.0);
        }
    }

    let assignment = RunAssignment::MacosNative(MacosRunRequest {
        run_id: cfg.run_id.clone(),
        runner_name: generated.runner.name.clone(),
        jit_config: generated.jit_config,
        timeout_seconds: cfg.job_timeout.as_secs(),
        cleanup_timeout_seconds: cfg.teardown_timeout.as_secs(),
    });
    assignment
        .validate()
        .map_err(|msg| JobError::coded("ci.scaleset_input_invalid", msg))?;

    let mut order_params = ZeroizingValue(
        serde_json::to_value(&assignment)
            .map_err(|err| JobError::from(format!("encode macos ci.scaleset_run: {err}")))?,
    );
    drop(assignment);

    // 6. Persist returned `runner_id` and deterministic `order_id` BEFORE dispatching sealed order.
    let order_id = operations::step_order_id(action::CI_SCALESET_RUN, "run");
    mdb::record_dispatching_order(operation_id, generated.runner.id, &order_id, Utc::now())
        .await
        .map_err(db_job_err)?;
    owned.order_dispatched = true;
    owned.technician_cleanup_verified = false;

    let raw_params = std::mem::take(&mut order_params.0);
    drop(order_params);

    // Transport errors, timeouts (`operation.timed_out`), or dropped waiters return `Err` and
    // leave `owned.technician_cleanup_verified == false` (never misreported as FencedPreStart).
    let receipt = match operations::send_order_receipt_outcome(
        state,
        &cfg.node,
        action::CI_SCALESET_RUN,
        raw_params,
        order_id,
    )
    .await?
    {
        OrderReceiptOutcome::FencedPreStart => {
            // Technician positively proved pre-start fence: no worker was created and the agent
            // journal permanently fenced future delivery.
            mdb::mark_technician_cleanup_verified(operation_id, None, None, Utc::now())
                .await
                .map_err(db_job_err)?;
            owned.technician_cleanup_verified = true;
            return Err(ScaleSetError::Cancelled.into_job_error());
        }
        OrderReceiptOutcome::Receipt(receipt) => receipt,
    };

    if !receipt.ok {
        if verify_failure_receipt_cleanup(&receipt, &cfg.run_id, &generated.runner.name)
            && mdb::mark_technician_cleanup_verified(operation_id, None, None, Utc::now())
                .await
                .is_ok()
        {
            owned.technician_cleanup_verified = true;
        }
        return Err(match receipt.into_result() {
            Err(err) => err,
            Ok(_) => JobError::coded(
                "ci.scaleset_receipt_invalid",
                "Technician returned a malformed macos_native failure receipt",
            ),
        });
    }

    let runner_result = match serde_json::from_value::<RunOutcome>(receipt.output) {
        Ok(RunOutcome::MacosNative(res)) => res,
        Ok(RunOutcome::LinuxIncus(_)) | Err(_) => {
            return Err(JobError::coded(
                "ci.scaleset_receipt_invalid",
                "Technician returned an invalid or non-macos_native ci.scaleset_run receipt",
            ));
        }
    };

    let valid_slot_label = matches!(runner_result.slot.as_str(), "slot-0" | "slot-1");
    if runner_result.run_id != cfg.run_id
        || runner_result.runner_name != generated.runner.name
        || !valid_slot_label
    {
        return Err(JobError::coded(
            "ci.scaleset_receipt_invalid",
            "Technician macos_native receipt did not match the dispatched assignment",
        ));
    }

    if runner_result.cleanup_verified {
        mdb::mark_technician_cleanup_verified(
            operation_id,
            Some(&runner_result.slot),
            Some(AssignmentPhase::WaitingCompletion),
            Utc::now(),
        )
        .await
        .map_err(db_job_err)?;
        owned.technician_cleanup_verified = true;
    } else {
        return Err(JobError::coded(
            "ci.runner_cleanup_failed",
            "Technician did not verify native macOS slot cleanup",
        ));
    }

    if runner_result.exit_code != 0 {
        return Err(JobError::coded(
            "ci.runner_nonzero_exit",
            format!(
                "native macOS CI runner exited with code {} (cleanup_verified={})",
                runner_result.exit_code, runner_result.cleanup_verified
            ),
        ));
    }

    // 7. Require authoritative `JobCompleted("succeeded")` + GitHub REST job completion.
    let completion_deadline = Instant::now() + cfg.teardown_timeout.min(Duration::from_secs(30));
    let job_result = observe_macos_job_completion(
        client,
        scale_set.id,
        &mut session,
        &cfg.approved_job,
        &queue_identity,
        generated.runner.id,
        &generated.runner.name,
        &mut last_message_id,
        &mut seen_message_ids,
        completion_deadline,
    )
    .await?;

    verify_macos_github_job_completed(
        api,
        actions_read_token,
        &cfg.approved_job,
        generated.runner.id,
        &generated.runner.name,
        completion_deadline,
    )
    .await
    .map_err(ScaleSetError::into_job_error)?;

    Ok(MacosAssignmentOutcome {
        run_id: cfg.run_id.clone(),
        node: cfg.node.clone(),
        host_slot,
        scale_set_id: scale_set.id,
        scale_set_name: scale_set.name,
        session_id: session.session_id,
        runner_request_id: queue_identity.positive_request_id(),
        queue_job_id: Some(queue_job_id_str),
        job_id: cfg.approved_job.job_id,
        job_name: cfg.approved_job.job_name.clone(),
        runner_id: generated.runner.id,
        runner_name: generated.runner.name,
        job_result,
        runner: runner_result,
        teardown_verified: false,
    })
}

async fn wait_for_verified_slot(
    state: &AppState,
    operation_id: Uuid,
    node: &str,
    deadline: Instant,
) -> Result<u8, JobError> {
    let mut rx = state.macos_scaleset_slot_wake.subscribe();
    loop {
        rx.borrow_and_update();
        let outcome = db::transaction(async |_| {
            mdb::try_claim_host_slot(operation_id, node, Utc::now()).await
        })
        .await
        .map_err(db_job_err)?;

        match outcome {
            SlotClaimOutcome::Claimed(slot) => return Ok(slot),
            SlotClaimOutcome::AllQuarantined => {
                return Err(ScaleSetError::Quarantined(format!(
                    "all {MACOS_NATIVE_HOST_SLOT_COUNT} host-wide slots on {node} are quarantined pending verified cleanup"
                ))
                .into_job_error());
            }
            SlotClaimOutcome::Wait => {}
        }

        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(ScaleSetError::WaitTimeout.into_job_error());
        };
        if remaining.is_zero() {
            return Err(ScaleSetError::WaitTimeout.into_job_error());
        }

        cancel::wait(async {
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(_)) | Err(_) => Err(ScaleSetError::WaitTimeout.into_job_error()),
            }
        })
        .await?;
    }
}

/// Polls the single-job Scale Set message queue with `X-ScaleSetMaxCapacity: 1`, retrying ONLY
/// genuinely transient upstream failures (HTTP 429, 5xx, or transport errors) with bounded capped
/// backoff and NEVER advancing `last_message_id` on failure.
async fn poll_next_message_with_retry(
    client: &ScaleSetClient,
    scale_set_id: i64,
    session: &mut ScaleSetSession,
    last_message_id: i64,
    deadline: Instant,
    timeout_error: impl Fn() -> ScaleSetError,
) -> Result<ScaleSetMessage, JobError> {
    let mut transient_attempts: u32 = 0;

    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(timeout_error().into_job_error());
        };
        if remaining.is_zero() {
            return Err(timeout_error().into_job_error());
        }
        let slice = remaining.min(POLL_SLICE_TIMEOUT);

        let poll_res = cancel::wait(async {
            Ok(client
                .get_message_classified(scale_set_id, session, last_message_id, 1, slice)
                .await)
        })
        .await?;

        match poll_res {
            Ok(Some(msg)) => return Ok(msg),
            Ok(None) => {
                transient_attempts = 0;
            }
            Err(PollMessageError::Fatal(err)) => {
                return Err(err.into_job_error());
            }
            Err(PollMessageError::Transient(err)) => {
                transient_attempts += 1;
                if transient_attempts > MAX_TRANSIENT_POLL_RETRIES {
                    return Err(ScaleSetError::UpstreamUnavailable(format!(
                        "exhausted {MAX_TRANSIENT_POLL_RETRIES} transient Scale Set poll retries without advancing cursor: {err}"
                    ))
                    .into_job_error());
                }
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(timeout_error().into_job_error());
                };
                if left.is_zero() {
                    return Err(timeout_error().into_job_error());
                }
                let shift = transient_attempts.saturating_sub(1).min(5);
                let backoff = TRANSIENT_POLL_BASE_BACKOFF
                    .saturating_mul(1u32 << shift)
                    .min(MAX_TRANSIENT_POLL_BACKOFF)
                    .min(left);
                tracing::warn!(
                    scale_set_id,
                    attempt = transient_attempts,
                    backoff_ms = backoff.as_millis(),
                    error = %err,
                    "transient Scale Set poll failure; retrying without advancing lastMessageId"
                );
                cancel::wait(async {
                    tokio::time::sleep(backoff).await;
                    Ok(())
                })
                .await?;
            }
        }
    }
}

/// Long-polls the single-job session queue (`X-ScaleSetMaxCapacity: 1`) until the exact approved
/// private job arrives, inspecting EVERY entry in each batch and failing closed on stale, foreign,
/// conflicting, or unapproved jobs. Never advances `last_message_id` before acknowledgement.
async fn wait_for_approved_macos_job(
    client: &ScaleSetClient,
    scale_set_id: i64,
    session: &mut ScaleSetSession,
    approved: &MacosApprovedJob,
    last_message_id: &mut i64,
    seen_message_ids: &mut HashSet<i64>,
    deadline: Instant,
) -> Result<(MacosQueueJobIdentity, AcquisitionMode, i64), JobError> {
    loop {
        let message = poll_next_message_with_retry(
            client,
            scale_set_id,
            session,
            *last_message_id,
            deadline,
            || ScaleSetError::WaitTimeout,
        )
        .await?;

        if seen_message_ids.contains(&message.message_id) {
            client
                .delete_message(scale_set_id, session, message.message_id)
                .await
                .map_err(ScaleSetError::into_job_error)?;
            *last_message_id = (*last_message_id).max(message.message_id);
            continue;
        }

        let mut matched: Option<MatchedQueueJob> = None;
        for job_msg in &message.jobs {
            match job_msg {
                JobMessage::Available(base) => {
                    select_or_reject_macos(
                        approved,
                        base,
                        IncomingJobKind::Available,
                        &mut matched,
                    )?;
                }
                JobMessage::Assigned(base) => {
                    select_or_reject_macos(
                        approved,
                        base,
                        IncomingJobKind::Assigned,
                        &mut matched,
                    )?;
                }
                JobMessage::Started(base) => {
                    return Err(ScaleSetError::UnexpectedJob(format!(
                        "unexpected JobStarted arrived before runner dispatch (messageType=JobStarted, runnerRequestId={}, jobId={})",
                        runner_request_id_category(base.runner_request_id),
                        queue_job_id_category(&base.job_id),
                    ))
                    .into_job_error());
                }
                JobMessage::Completed(base) => {
                    return Err(ScaleSetError::UnexpectedJob(format!(
                        "unexpected JobCompleted arrived before runner dispatch (messageType=JobCompleted, runnerRequestId={}, jobId={})",
                        runner_request_id_category(base.runner_request_id),
                        queue_job_id_category(&base.job_id),
                    ))
                    .into_job_error());
                }
                JobMessage::Unknown(_) => {
                    return Err(ScaleSetError::UpstreamUnavailable(
                        "unexpected Scale Set job message type before dispatch (messageType=unknown)"
                            .into(),
                    )
                    .into_job_error());
                }
            }
        }

        if let Some(found) = matched {
            return Ok((found.identity, found.acquisition, message.message_id));
        }

        // Empty non-actionable envelope: acknowledge first, then advance cursor.
        client
            .delete_message(scale_set_id, session, message.message_id)
            .await
            .map_err(ScaleSetError::into_job_error)?;
        *last_message_id = (*last_message_id).max(message.message_id);
        seen_message_ids.insert(message.message_id);
    }
}

fn select_or_reject_macos(
    approved: &MacosApprovedJob,
    base: &JobMessageBase,
    kind: IncomingJobKind,
    matched: &mut Option<MatchedQueueJob>,
) -> Result<(), JobError> {
    let incoming_identity =
        verify_macos_job_message(approved, base).map_err(ScaleSetError::into_job_error)?;
    let incoming_acquisition = match (kind, &incoming_identity) {
        (
            IncomingJobKind::Available,
            MacosQueueJobIdentity::RequestId {
                runner_request_id, ..
            },
        ) => AcquisitionMode::Acquire(*runner_request_id),
        (IncomingJobKind::Available, MacosQueueJobIdentity::DirectAssignedUuid(_)) => {
            return Err(ScaleSetError::CorrelationMismatch(
                "refusing JobAvailable without positive runnerRequestId (messageType=JobAvailable, runnerRequestId=zero)"
                    .into(),
            )
            .into_job_error());
        }
        (IncomingJobKind::Assigned, _) => AcquisitionMode::DirectAssigned,
    };

    match matched {
        None => {
            *matched = Some(MatchedQueueJob {
                identity: incoming_identity,
                acquisition: incoming_acquisition,
            });
            Ok(())
        }
        Some(existing) => match (&mut existing.identity, incoming_identity) {
            (
                MacosQueueJobIdentity::RequestId {
                    runner_request_id: existing_id,
                    queue_job_id: existing_qid,
                },
                MacosQueueJobIdentity::RequestId {
                    runner_request_id: incoming_id,
                    queue_job_id: incoming_qid,
                },
            ) if *existing_id == incoming_id => {
                if *existing_qid != incoming_qid {
                    return Err(ScaleSetError::CorrelationMismatch(
                        "duplicate job delivery for positive runnerRequestId had conflicting jobId (runnerRequestId=positive)"
                            .into(),
                    )
                    .into_job_error());
                }
                if incoming_acquisition == AcquisitionMode::DirectAssigned {
                    existing.acquisition = AcquisitionMode::DirectAssigned;
                }
                Ok(())
            }
            (
                MacosQueueJobIdentity::RequestId { .. },
                MacosQueueJobIdentity::RequestId { .. },
            ) => Err(ScaleSetError::UnexpectedJob(
                "single-job Scale Set received multiple distinct jobs (runnerRequestId=positive)"
                    .into(),
            )
            .into_job_error()),
            (
                MacosQueueJobIdentity::DirectAssignedUuid(existing_uuid),
                MacosQueueJobIdentity::DirectAssignedUuid(incoming_uuid),
            ) if *existing_uuid == incoming_uuid => {
                existing.acquisition = AcquisitionMode::DirectAssigned;
                Ok(())
            }
            (
                MacosQueueJobIdentity::DirectAssignedUuid(_),
                MacosQueueJobIdentity::DirectAssignedUuid(_),
            ) => Err(ScaleSetError::UnexpectedJob(
                "single-job Scale Set received multiple distinct direct JobAssigned jobs (messageType=JobAssigned, runnerRequestId=zero, jobId=valid_uuid)"
                    .into(),
            )
            .into_job_error()),
            (
                MacosQueueJobIdentity::RequestId { queue_job_id, .. },
                MacosQueueJobIdentity::DirectAssignedUuid(uuid),
            ) => mixed_identity_error(queue_job_id, uuid),
            (
                MacosQueueJobIdentity::DirectAssignedUuid(uuid),
                MacosQueueJobIdentity::RequestId { queue_job_id, .. },
            ) => mixed_identity_error(&queue_job_id, *uuid),
        },
    }
}

fn mixed_identity_error(queue_job_id: &str, uuid: Uuid) -> Result<(), JobError> {
    let same_uuid = parse_non_nil_queue_uuid(queue_job_id).is_some_and(|existing| existing == uuid);
    if same_uuid {
        Err(ScaleSetError::CorrelationMismatch(
            "conflicting Scale Set job identity modes in same batch (positive vs zero_uuid)".into(),
        )
        .into_job_error())
    } else {
        Err(ScaleSetError::UnexpectedJob(
            "single-job Scale Set received multiple distinct jobs with mixed identity modes (positive vs zero_uuid)"
                .into(),
        )
        .into_job_error())
    }
}

/// Observes an authoritative `JobCompleted("succeeded")` for our single dispatched
/// [`MacosQueueJobIdentity`], inspecting EVERY entry in each batch before claiming success,
/// retrying only bounded transient poll failures without advancing `last_message_id`, and
/// advancing the cursor only after acknowledging each verified batch.
#[expect(
    clippy::too_many_arguments,
    reason = "completion verification binds session cursor, approved job tuple, queue job identity, and dispatched runner identity"
)]
async fn observe_macos_job_completion(
    client: &ScaleSetClient,
    scale_set_id: i64,
    session: &mut ScaleSetSession,
    approved: &MacosApprovedJob,
    dispatched: &MacosQueueJobIdentity,
    expected_runner_id: i64,
    expected_runner_name: &str,
    last_message_id: &mut i64,
    seen_message_ids: &mut HashSet<i64>,
    deadline: Instant,
) -> Result<String, JobError> {
    loop {
        let message = poll_next_message_with_retry(
            client,
            scale_set_id,
            session,
            *last_message_id,
            deadline,
            || {
                ScaleSetError::CompletionUnverified(
                    "timed out waiting for authoritative GitHub JobCompleted after runner exit 0"
                        .into(),
                )
            },
        )
        .await?;

        if seen_message_ids.contains(&message.message_id) {
            client
                .delete_message(scale_set_id, session, message.message_id)
                .await
                .map_err(ScaleSetError::into_job_error)?;
            *last_message_id = (*last_message_id).max(message.message_id);
            continue;
        }

        let mut completed_result: Option<String> = None;
        for job_msg in &message.jobs {
            match job_msg {
                JobMessage::Completed(base) => {
                    match classify_macos_completion_identity(dispatched, base) {
                        CompletionIdentityMatch::SameJob => {
                            let result = verify_macos_job_completed(
                                approved,
                                dispatched,
                                expected_runner_id,
                                expected_runner_name,
                                base,
                            )
                            .map_err(ScaleSetError::into_job_error)?;
                            if let Some(prev) = &completed_result {
                                if !prev.eq_ignore_ascii_case(&result) {
                                    return Err(ScaleSetError::CorrelationMismatch(format!(
                                        "conflicting JobCompleted results ({prev:?} vs {result:?}) in same batch"
                                    ))
                                    .into_job_error());
                                }
                            } else {
                                completed_result = Some(result);
                            }
                        }
                        CompletionIdentityMatch::ConflictingIdentity(msg) => {
                            return Err(ScaleSetError::CorrelationMismatch(msg).into_job_error());
                        }
                        CompletionIdentityMatch::ForeignJob(msg) => {
                            return Err(ScaleSetError::UnexpectedJob(msg).into_job_error());
                        }
                    }
                }
                JobMessage::Available(base) | JobMessage::Assigned(base) => {
                    match classify_macos_completion_identity(dispatched, base) {
                        CompletionIdentityMatch::SameJob => {
                            let redelivered = verify_macos_job_message(approved, base)
                                .map_err(ScaleSetError::into_job_error)?;
                            match (dispatched, &redelivered) {
                                (
                                    MacosQueueJobIdentity::DirectAssignedUuid(expected_u),
                                    MacosQueueJobIdentity::DirectAssignedUuid(incoming_u),
                                ) if expected_u == incoming_u => {}
                                (
                                    MacosQueueJobIdentity::RequestId {
                                        runner_request_id: expected_id,
                                        queue_job_id: expected_qid,
                                    },
                                    MacosQueueJobIdentity::RequestId {
                                        runner_request_id: incoming_id,
                                        queue_job_id: incoming_qid,
                                    },
                                ) if expected_id == incoming_id => {
                                    if expected_qid != incoming_qid {
                                        return Err(ScaleSetError::CorrelationMismatch(
                                            "redelivered job had mismatched queue jobId (runnerRequestId=positive)"
                                                .into(),
                                        )
                                        .into_job_error());
                                    }
                                }
                                _ => {
                                    return Err(ScaleSetError::CorrelationMismatch(format!(
                                        "redelivered job identity conflicted with dispatched {} identity",
                                        dispatched.id_category()
                                    ))
                                    .into_job_error());
                                }
                            }
                        }
                        CompletionIdentityMatch::ConflictingIdentity(msg) => {
                            return Err(ScaleSetError::CorrelationMismatch(msg).into_job_error());
                        }
                        CompletionIdentityMatch::ForeignJob(msg) => {
                            return Err(ScaleSetError::UnexpectedJob(msg).into_job_error());
                        }
                    }
                }
                JobMessage::Started(base) => {
                    match classify_macos_completion_identity(dispatched, base) {
                        CompletionIdentityMatch::SameJob => {
                            verify_macos_job_started(
                                approved,
                                dispatched,
                                expected_runner_id,
                                expected_runner_name,
                                base,
                            )
                            .map_err(ScaleSetError::into_job_error)?;
                        }
                        CompletionIdentityMatch::ConflictingIdentity(msg) => {
                            return Err(ScaleSetError::CorrelationMismatch(msg).into_job_error());
                        }
                        CompletionIdentityMatch::ForeignJob(msg) => {
                            return Err(ScaleSetError::UnexpectedJob(msg).into_job_error());
                        }
                    }
                }
                JobMessage::Unknown(_) => {
                    return Err(ScaleSetError::UpstreamUnavailable(
                        "unexpected Scale Set job message type while observing completion (messageType=unknown)"
                            .into(),
                    )
                    .into_job_error());
                }
            }
        }

        client
            .delete_message(scale_set_id, session, message.message_id)
            .await
            .map_err(ScaleSetError::into_job_error)?;
        *last_message_id = (*last_message_id).max(message.message_id);
        seen_message_ids.insert(message.message_id);

        if let Some(result) = completed_result {
            return Ok(result);
        }
    }
}

/// Fail-closed Hub restart recovery for a `ci.scaleset_macos_native` Operation left `running` when
/// the Gateway stopped.
///
/// NEVER replays the job, NEVER mints a new JIT config, and NEVER resends `ci.scaleset_run`.
/// Reuses the unified reconciliation engine to query existing Technician cancel/journal evidence,
/// never deletes a busy/online GitHub runner, and keeps any unverified slot durably quarantined.
pub async fn resume_interrupted_macos_assignment(
    state: AppState,
    operation_id: Uuid,
) -> Result<serde_json::Value, JobError> {
    let hub = laravel::container::resolve::<MacosScaleSetHub>()
        .await
        .map(|h| (*h).clone())
        .unwrap_or_default();

    match reconcile_assignment_record(&state, &hub, operation_id).await? {
        ReconcileAssignmentOutcome::AlreadyCleaned => Err(JobError::coded(
            "scaleset.interrupted_recovered",
            "Gateway restarted after native macOS assignment cleanup was already verified; not replayed",
        )),
        ReconcileAssignmentOutcome::Cleaned {
            run_id,
            waiting_slot,
        } => {
            let msg = if waiting_slot {
                format!(
                    "Gateway restarted while native macOS assignment {run_id} waited for a host slot; cleaned with no replay"
                )
            } else {
                format!(
                    "Gateway restarted during native macOS assignment {run_id}; verified cleanup completed with no replay"
                )
            };
            Err(JobError::coded("scaleset.interrupted_recovered", msg))
        }
        ReconcileAssignmentOutcome::Quarantined(reason) => {
            Err(ScaleSetError::Quarantined(reason).into_job_error())
        }
    }
}

/// Reconciles previously quarantined native macOS Scale Set assignments and Scale Set incarnations
/// on Gateway startup (after `operations::resume`). Never replays jobs or deletes busy runners.
pub async fn reconcile_quarantined_macos_on_startup(state: AppState, hub: MacosScaleSetHub) {
    if let Err(err) = reconcile_quarantined_macos_state(&state, &hub, MACOS_NATIVE_NODE, None).await
    {
        tracing::warn!(
            node = MACOS_NATIVE_NODE,
            error = %err,
            "startup macOS Scale Set quarantine reconciliation encountered an error"
        );
    }
}

/// Verified quarantine recovery path reusing the unified restart reconciliation engine.
///
/// Called both on Gateway startup and pre-admission when quarantine blocks a host slot or target
/// `scale_set_name`. Short-circuits with zero NATS/GitHub calls when no quarantined rows exist.
/// Clears quarantine ONLY when BOTH Technician and Hub cleanup positively verify; otherwise leaves
/// the durable quarantine record intact.
pub async fn reconcile_quarantined_macos_state(
    state: &AppState,
    hub: &MacosScaleSetHub,
    node: &str,
    scale_set_name_filter: Option<&str>,
) -> Result<(), JobError> {
    let quarantined_assignments = mdb::list_quarantined_assignments(node)
        .await
        .map_err(db_job_err)?;
    let quarantined_sets = mdb::list_quarantined_sets(node).await.map_err(db_job_err)?;

    if quarantined_assignments.is_empty() && quarantined_sets.is_empty() {
        return Ok(());
    }

    for rec in quarantined_assignments {
        let relevant = match scale_set_name_filter {
            None => true,
            Some(label) => rec.host_slot.is_some() || rec.scale_set_name == label,
        };
        if !relevant {
            continue;
        }
        match reconcile_assignment_record(state, hub, rec.operation_id).await {
            Ok(ReconcileAssignmentOutcome::Cleaned { run_id, .. }) => {
                tracing::info!(
                    operation_id = %rec.operation_id,
                    run_id = %run_id,
                    "verified quarantine recovery cleared macOS Scale Set assignment"
                );
            }
            Ok(ReconcileAssignmentOutcome::AlreadyCleaned) => {}
            Ok(ReconcileAssignmentOutcome::Quarantined(reason)) => {
                tracing::debug!(
                    operation_id = %rec.operation_id,
                    run_id = %rec.run_id,
                    %reason,
                    "macOS Scale Set assignment remains quarantined after reconciliation"
                );
            }
            Err(err) => {
                tracing::warn!(
                    operation_id = %rec.operation_id,
                    run_id = %rec.run_id,
                    error = %err,
                    "macOS Scale Set assignment quarantine reconciliation failed closed"
                );
            }
        }
    }

    // Re-read remaining quarantined sets after assignment reconciliation so sets freed above can
    // also verify cleanup if they were quarantined standalone (e.g., ambiguous create failure).
    let remaining_sets = mdb::list_quarantined_sets(node).await.map_err(db_job_err)?;
    for set_rec in remaining_sets {
        if let Some(label) = scale_set_name_filter
            && set_rec.scale_set_name != label
        {
            continue;
        }
        reconcile_standalone_quarantined_set(state, hub, set_rec.id).await;
    }

    Ok(())
}

enum ReconcileAssignmentOutcome {
    AlreadyCleaned,
    Cleaned { run_id: String, waiting_slot: bool },
    Quarantined(String),
}

async fn reconcile_assignment_record(
    state: &AppState,
    hub: &MacosScaleSetHub,
    operation_id: Uuid,
) -> Result<ReconcileAssignmentOutcome, JobError> {
    let assign_lock = hub.assignment_lock(operation_id).await;
    let _assign_guard = assign_lock.lock().await;

    let Some(mut record) = mdb::get_assignment(operation_id)
        .await
        .map_err(db_job_err)?
    else {
        return Ok(ReconcileAssignmentOutcome::Quarantined(
            "interrupted ci.scaleset_macos_native missing durable ownership record".into(),
        ));
    };

    if record.phase == AssignmentPhase::Cleaned {
        return Ok(ReconcileAssignmentOutcome::AlreadyCleaned);
    }

    // Validate immutable durable ownership pins before touching Technician or GitHub.
    if record.node != MACOS_NATIVE_NODE || record.runner_group_id != DEFAULT_RUNNER_GROUP_ID {
        let reason = format!(
            "durable native macOS assignment had unapproved node {:?} or runner_group_id {}",
            record.node, record.runner_group_id
        );
        mdb::mark_assignment_quarantined(
            operation_id,
            false,
            record.technician_cleanup_verified,
            &reason,
            Utc::now(),
        )
        .await
        .map_err(db_job_err)?;
        wake_slot_waiters(state);
        return Ok(ReconcileAssignmentOutcome::Quarantined(reason));
    }
    if !valid_macos_scale_set_name(&record.scale_set_name) {
        let reason = format!(
            "durable native macOS assignment had invalid scale_set_name {:?}",
            record.scale_set_name
        );
        mdb::mark_assignment_quarantined(
            operation_id,
            false,
            record.technician_cleanup_verified,
            &reason,
            Utc::now(),
        )
        .await
        .map_err(db_job_err)?;
        wake_slot_waiters(state);
        return Ok(ReconcileAssignmentOutcome::Quarantined(reason));
    }
    let target = match PrivateRepoTarget::from_durable_macos_record(
        &record.organization,
        record.organization_id,
        record.installation_id,
        &record.repository,
        record.repository_id,
    ) {
        Ok(target) => target,
        Err(err) => {
            let reason = format!("durable native macOS target failed pin validation: {err}");
            mdb::mark_assignment_quarantined(
                operation_id,
                false,
                record.technician_cleanup_verified,
                &reason,
                Utc::now(),
            )
            .await
            .map_err(db_job_err)?;
            wake_slot_waiters(state);
            return Ok(ReconcileAssignmentOutcome::Quarantined(reason));
        }
    };

    // Interrupted while still waiting for a slot: zero GitHub or Technician side effects.
    if record.phase == AssignmentPhase::WaitingSlot && record.host_slot.is_none() {
        mdb::mark_assignment_cleaned(operation_id, Utc::now())
            .await
            .map_err(db_job_err)?;
        wake_slot_waiters(state);
        return Ok(ReconcileAssignmentOutcome::Cleaned {
            run_id: record.run_id,
            waiting_slot: true,
        });
    }

    // Step 1: Reconcile Technician cleanup using existing agent cancel/journal evidence.
    let tech_result = reconcile_technician_cleanup(state, &mut record).await;
    let tech_clean = tech_result.is_ok();

    // Step 2: Reconcile Hub cleanup (owned GitHub runner + Scale Set), never deleting a busy or
    // online runner and failing closed on any DB error.
    let may_have_runner = record.runner_id.is_some()
        || record.runner_name.is_some()
        || record.phase == AssignmentPhase::GeneratingJit;
    let no_github_side_effects =
        record.set_record_id.is_none() && record.scale_set_id.is_none() && !may_have_runner;

    let mut _set_recovery_guard: Option<tokio::sync::OwnedMutexGuard<()>> = None;

    let hub_teardown: Result<(), ScaleSetError> = if no_github_side_effects {
        verify_private_repo_live_for_recovery(state.github_api.as_ref(), &target)
            .await
            .map_err(|err| {
                ScaleSetError::Quarantined(format!(
                    "Hub reconciliation failed live private repository validation: {err}"
                ))
            })
    } else {
        match prepare_private_repo_admin_client(state.github_api.as_ref(), &target).await {
            Ok(client) => {
                let mut first_err: Option<ScaleSetError> = None;

                // 2a. Verify this assignment's own ephemeral runner is absent (never deleting a
                //     busy/online runner).
                if let Some(scale_set_id) = record.scale_set_id {
                    if let Some(runner_id) = record.runner_id {
                        match tokio::time::timeout(
                            RECOVERY_TEARDOWN_TIMEOUT,
                            verify_and_remove_macos_runner_by_id(
                                &client,
                                scale_set_id,
                                runner_id,
                                record.runner_name.as_deref(),
                            ),
                        )
                        .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => {
                                first_err.get_or_insert(err);
                            }
                            Err(_) => {
                                first_err.get_or_insert_with(|| {
                                    ScaleSetError::Quarantined(
                                        "Hub reconciliation runner verification timed out".into(),
                                    )
                                });
                            }
                        }
                    } else if let Some(runner_name) = record.runner_name.as_deref() {
                        match tokio::time::timeout(
                            RECOVERY_TEARDOWN_TIMEOUT,
                            verify_and_remove_macos_runner_by_name(
                                &client,
                                scale_set_id,
                                runner_name,
                            ),
                        )
                        .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => {
                                first_err.get_or_insert(err);
                            }
                            Err(_) => {
                                first_err.get_or_insert_with(|| {
                                    ScaleSetError::Quarantined(
                                        "Hub reconciliation runner-by-name verification timed out"
                                            .into(),
                                    )
                                });
                            }
                        }
                    } else if record.phase == AssignmentPhase::GeneratingJit {
                        first_err.get_or_insert_with(|| {
                            ScaleSetError::Quarantined(
                                "interrupted JIT generation missing persisted runner_name".into(),
                            )
                        });
                    }
                } else if may_have_runner {
                    first_err.get_or_insert_with(|| {
                        ScaleSetError::Quarantined(
                            "interrupted assignment has runner state without persisted scale_set_id"
                                .into(),
                        )
                    });
                }

                // 2b. Serialize Scale Set teardown under `set_lock`, verify zero sibling
                //     non-cleaned assignments (failing closed on DB error), and NEVER tear down a
                //     Scale Set if our owned runner could not be verified absent (e.g., busy).
                if let Some(set_id) = record.set_record_id {
                    let lock = hub.set_lock(set_id).await;
                    _set_recovery_guard = Some(lock.lock_owned().await);
                    if first_err.is_some() {
                        let reason =
                            "refusing Scale Set teardown while owned runner is busy or unverified";
                        let _ = mdb::mark_set_quarantined(set_id, reason, Utc::now()).await;
                    } else {
                        match mdb::get_set(set_id).await {
                            Ok(Some(set_rec)) if set_rec.phase == SetPhase::Cleaned => {}
                            Ok(Some(set_rec)) => {
                                match mdb::count_other_non_cleaned_assignments_for_set(
                                    set_id,
                                    operation_id,
                                )
                                .await
                                {
                                    Ok(0) => {
                                        match tokio::time::timeout(
                                            RECOVERY_TEARDOWN_TIMEOUT,
                                            verified_set_teardown(
                                                &client,
                                                set_rec.id,
                                                set_rec.scale_set_id,
                                                set_rec.session_id.as_deref(),
                                                &set_rec.scale_set_name,
                                                set_rec.runner_group_id,
                                            ),
                                        )
                                        .await
                                        {
                                            Ok(Ok(())) => {}
                                            Ok(Err(err)) => {
                                                first_err.get_or_insert(err);
                                            }
                                            Err(_) => {
                                                let reason = "Hub reconciliation Scale Set teardown timed out";
                                                let _ = mdb::mark_set_quarantined(
                                                    set_rec.id,
                                                    reason,
                                                    Utc::now(),
                                                )
                                                .await;
                                                first_err.get_or_insert_with(|| {
                                                    ScaleSetError::Quarantined(reason.into())
                                                });
                                            }
                                        }
                                    }
                                    Ok(_) => {}
                                    Err(err) => {
                                        first_err.get_or_insert_with(|| {
                                            ScaleSetError::Quarantined(format!(
                                                "could not count sibling Scale Set assignments during reconciliation (failing closed): {err}"
                                            ))
                                        });
                                    }
                                }
                            }
                            Ok(None) => {
                                first_err.get_or_insert_with(|| {
                                    ScaleSetError::Quarantined(
                                        "linked macOS Scale Set ownership record missing on reconciliation"
                                            .into(),
                                    )
                                });
                            }
                            Err(err) => {
                                first_err.get_or_insert_with(|| {
                                    ScaleSetError::Quarantined(format!(
                                        "could not load linked macOS Scale Set record: {err}"
                                    ))
                                });
                            }
                        }
                    }
                }

                match first_err {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            }
            Err(err) => {
                let reason = format!(
                    "Hub reconciliation could not authenticate to GitHub to verify cleanup: {err}"
                );
                if let Some(set_id) = record.set_record_id {
                    let lock = hub.set_lock(set_id).await;
                    _set_recovery_guard = Some(lock.lock_owned().await);
                    if let Ok(Some(set_rec)) = mdb::get_set(set_id).await
                        && set_rec.phase != SetPhase::Cleaned
                    {
                        let _ = mdb::mark_set_quarantined(set_id, &reason, Utc::now()).await;
                    }
                }
                Err(ScaleSetError::Quarantined(reason))
            }
        }
    };

    let hub_clean = hub_teardown.is_ok();
    let now = Utc::now();
    if hub_clean && tech_clean {
        mdb::mark_assignment_cleaned(operation_id, now)
            .await
            .map_err(db_job_err)?;
        drop(_set_recovery_guard);
        wake_slot_waiters(state);
        Ok(ReconcileAssignmentOutcome::Cleaned {
            run_id: record.run_id,
            waiting_slot: false,
        })
    } else {
        let mut reasons = Vec::new();
        if let Err(err) = hub_teardown {
            reasons.push(format!("hub recovery failed: {err}"));
        }
        if let Err(tech_reason) = tech_result {
            reasons.push(tech_reason);
        }
        let reason = reasons.join("; ");
        mdb::mark_assignment_quarantined(operation_id, hub_clean, tech_clean, &reason, now)
            .await
            .map_err(db_job_err)?;
        drop(_set_recovery_guard);
        wake_slot_waiters(state);
        Ok(ReconcileAssignmentOutcome::Quarantined(reason))
    }
}

async fn reconcile_standalone_quarantined_set(
    state: &AppState,
    hub: &MacosScaleSetHub,
    set_record_id: Uuid,
) {
    let lock = hub.set_lock(set_record_id).await;
    let _guard = lock.lock().await;

    let Ok(Some(set_rec)) = mdb::get_set(set_record_id).await else {
        return;
    };
    if set_rec.phase != SetPhase::Quarantined {
        return;
    }
    match mdb::count_non_cleaned_assignments_for_set(set_record_id).await {
        Ok(0) => {}
        Ok(_) | Err(_) => return,
    }
    let Ok(target) = PrivateRepoTarget::from_durable_macos_record(
        &set_rec.organization,
        set_rec.organization_id,
        set_rec.installation_id,
        &set_rec.repository,
        set_rec.repository_id,
    ) else {
        return;
    };
    let Ok(client) = prepare_private_repo_admin_client(state.github_api.as_ref(), &target).await
    else {
        return;
    };
    match tokio::time::timeout(
        RECOVERY_TEARDOWN_TIMEOUT,
        verified_set_teardown(
            &client,
            set_rec.id,
            set_rec.scale_set_id,
            set_rec.session_id.as_deref(),
            &set_rec.scale_set_name,
            set_rec.runner_group_id,
        ),
    )
    .await
    {
        Ok(Ok(())) => {
            tracing::info!(
                set_record_id = %set_rec.id,
                scale_set_name = %set_rec.scale_set_name,
                "verified quarantine recovery cleared standalone macOS Scale Set"
            );
            wake_slot_waiters(state);
        }
        Ok(Err(err)) => {
            tracing::debug!(
                set_record_id = %set_rec.id,
                scale_set_name = %set_rec.scale_set_name,
                error = %err,
                "standalone macOS Scale Set remains quarantined after reconciliation"
            );
        }
        Err(_) => {
            tracing::warn!(
                set_record_id = %set_rec.id,
                scale_set_name = %set_rec.scale_set_name,
                "standalone macOS Scale Set quarantine reconciliation timed out"
            );
        }
    }
}

/// Reconciles Technician slot cleanup for an interrupted or quarantined assignment using ONLY
/// existing agent `CancelOrder` RPC and expired empty-params journal recall (never replaying an
/// order or minting JIT config).
async fn reconcile_technician_cleanup(
    state: &AppState,
    record: &mut mdb::AssignmentRecord,
) -> Result<(), String> {
    if record.technician_cleanup_verified {
        return Ok(());
    }
    if !record.phase.may_have_dispatched_order() && record.order_id.is_none() {
        mdb::mark_technician_cleanup_verified(record.operation_id, None, None, Utc::now())
            .await
            .map_err(|err| format!("failed to persist pre-dispatch technician cleanup: {err}"))?;
        record.technician_cleanup_verified = true;
        return Ok(());
    }
    let Some(order_id) = record.order_id.clone() else {
        return Err(format!(
            "native macOS assignment {} in phase {:?} lacks persisted order_id; Technician cleanup unverified",
            record.run_id, record.phase
        ));
    };

    if !state.presence.is_online(&record.node) {
        return Err(format!(
            "Technician node {} is offline; cannot verify cleanup for order {order_id}",
            record.node
        ));
    }
    let recipient = match db::node_seal_key(&record.node).await {
        Ok(Some(Some(key))) => key,
        Ok(_) => {
            return Err(format!(
                "Technician node {} has no active seal key; cannot verify cleanup for order {order_id}",
                record.node
            ));
        }
        Err(err) => {
            return Err(format!(
                "failed to read seal key for node {} during reconciliation: {err}",
                record.node
            ));
        }
    };

    let cancel_call = CancelOrder {
        id: order_id.clone(),
        kind: action::CI_SCALESET_RUN.to_owned(),
    };
    let reply = state
        .bus
        .call(&record.node, &recipient, &cancel_call, RECOVERY_CANCEL_RPC_TIMEOUT)
        .await
        .map_err(|_| {
            format!(
                "CancelOrder probe to {} for order {order_id} failed; Technician cleanup unverified",
                record.node
            )
        })?;

    match reply {
        CancelOrderReply::Fenced => {
            mdb::mark_technician_cleanup_verified(record.operation_id, None, None, Utc::now())
                .await
                .map_err(|err| format!("failed to persist fenced technician cleanup: {err}"))?;
            record.technician_cleanup_verified = true;
            Ok(())
        }
        CancelOrderReply::Finished => {
            recall_and_verify_journal_receipt(state, record, &order_id).await
        }
        CancelOrderReply::Signaled => {
            match operations::wait_order_receipt(
                state,
                &record.node,
                &order_id,
                RECOVERY_RECEIPT_WAIT_TIMEOUT,
            )
            .await
            {
                Ok(receipt) => verify_and_persist_reconciled_receipt(record, &receipt).await,
                Err(_) => {
                    // Handle the narrow race where the Technician finished and journaled the
                    // receipt right after `Signaled` before `wait_order_receipt` subscribed.
                    match state
                        .bus
                        .call(
                            &record.node,
                            &recipient,
                            &cancel_call,
                            RECOVERY_CANCEL_RPC_TIMEOUT,
                        )
                        .await
                    {
                        Ok(CancelOrderReply::Finished) => {
                            recall_and_verify_journal_receipt(state, record, &order_id).await
                        }
                        Ok(CancelOrderReply::Fenced) => {
                            mdb::mark_technician_cleanup_verified(
                                record.operation_id,
                                None,
                                None,
                                Utc::now(),
                            )
                            .await
                            .map_err(|err| {
                                format!("failed to persist fenced technician cleanup: {err}")
                            })?;
                            record.technician_cleanup_verified = true;
                            Ok(())
                        }
                        Ok(other) => Err(format!(
                            "Technician order {order_id} on {} remained {other:?} after cancellation signal; cleanup unverified",
                            record.node
                        )),
                        Err(_) => Err(format!(
                            "follow-up CancelOrder probe for {order_id} on {} failed; cleanup unverified",
                            record.node
                        )),
                    }
                }
            }
        }
        CancelOrderReply::Recovering => Err(format!(
            "Technician node {} reports order {order_id} is Recovering; cleanup unverified",
            record.node
        )),
    }
}

async fn recall_and_verify_journal_receipt(
    state: &AppState,
    record: &mut mdb::AssignmentRecord,
    order_id: &str,
) -> Result<(), String> {
    let receipt = operations::recall_order_journal(
        state,
        &record.node,
        action::CI_SCALESET_RUN,
        order_id,
        RECOVERY_JOURNAL_RECALL_TIMEOUT,
    )
    .await
    .map_err(|err| {
        format!(
            "journal recall for finished order {order_id} on {} failed ({}); Technician cleanup unverified",
            record.node, err
        )
    })?;
    verify_and_persist_reconciled_receipt(record, &receipt).await
}

async fn verify_and_persist_reconciled_receipt(
    record: &mut mdb::AssignmentRecord,
    receipt: &orbit_proto::ActionResult,
) -> Result<(), String> {
    let Some(expected_runner_name) = record.runner_name.as_deref() else {
        // Without a persisted runner_name, only a journaled pre-start fence (which created no
        // worker at all) can verify Technician cleanup.
        if is_journaled_prestart_fence(receipt) {
            mdb::mark_technician_cleanup_verified(record.operation_id, None, None, Utc::now())
                .await
                .map_err(|err| {
                    format!("failed to persist journaled fence technician cleanup: {err}")
                })?;
            record.technician_cleanup_verified = true;
            return Ok(());
        }
        return Err(format!(
            "reconciled assignment {} lacks persisted runner_name to match Technician receipt",
            record.run_id
        ));
    };

    if receipt.ok {
        let Ok(RunOutcome::MacosNative(res)) =
            serde_json::from_value::<RunOutcome>(receipt.output.clone())
        else {
            return Err(format!(
                "reconciled receipt for {} was not a valid macos_native RunOutcome",
                record.run_id
            ));
        };
        let valid_slot = matches!(res.slot.as_str(), "slot-0" | "slot-1");
        if res.run_id != record.run_id
            || res.runner_name != expected_runner_name
            || !valid_slot
            || !res.cleanup_verified
        {
            return Err(format!(
                "reconciled macos_native receipt for {} did not verify cleanup for runner {expected_runner_name:?}",
                record.run_id
            ));
        }
        mdb::mark_technician_cleanup_verified(
            record.operation_id,
            Some(&res.slot),
            None,
            Utc::now(),
        )
        .await
        .map_err(|err| format!("failed to persist verified technician cleanup: {err}"))?;
        record.technician_cleanup_verified = true;
        return Ok(());
    }

    if verify_failure_receipt_cleanup(receipt, &record.run_id, expected_runner_name) {
        mdb::mark_technician_cleanup_verified(record.operation_id, None, None, Utc::now())
            .await
            .map_err(|err| {
                format!("failed to persist verified failure technician cleanup: {err}")
            })?;
        record.technician_cleanup_verified = true;
        Ok(())
    } else {
        Err(format!(
            "reconciled failure receipt for {} (code={:?}) did not carry verified MacosCleanupEvidence",
            record.run_id, receipt.error_code
        ))
    }
}

/// Returns whether a failure receipt is either a verified [`CleanupAttestation::MacosNative`]
/// matching `(run_id, runner_name)` with `cleanup_verified == true`, or a journaled pre-start
/// fence produced by the agent's `InFlight::cancel` (`id == Uuid::nil()`,
/// `error_code == "operation.cancelled"`, `output == null`).
fn verify_failure_receipt_cleanup(
    receipt: &orbit_proto::ActionResult,
    run_id: &str,
    runner_name: &str,
) -> bool {
    if is_journaled_prestart_fence(receipt) {
        return true;
    }
    serde_json::from_value::<CleanupAttestation>(receipt.output.clone())
        .ok()
        .is_some_and(|attestation| match attestation {
            CleanupAttestation::MacosNative(ev) => ev.matches_assignment(run_id, runner_name),
            CleanupAttestation::LinuxIncus(_) => false,
        })
}

fn is_journaled_prestart_fence(receipt: &orbit_proto::ActionResult) -> bool {
    !receipt.ok
        && receipt.id.is_nil()
        && receipt.error_code.as_deref() == Some(rpc::CANCELLED)
        && receipt.output.is_null()
}

/// Verifies owned ephemeral runner absence by ID. Refuses to delete a foreign runner or a runner
/// GitHub currently reports as busy or online.
async fn verify_and_remove_macos_runner_by_id(
    client: &ScaleSetClient,
    scale_set_id: i64,
    runner_id: i64,
    expected_name: Option<&str>,
) -> Result<(), ScaleSetError> {
    let Some(runner) = client.get_runner(runner_id).await? else {
        return Ok(());
    };
    let Some(expected_name) = expected_name else {
        return Err(ScaleSetError::Quarantined(format!(
            "runner {runner_id} ({}) cannot be verified without persisted runner_name; refusing to delete",
            runner.name
        )));
    };
    if runner.id != runner_id
        || runner.name != expected_name
        || runner.runner_scale_set_id != Some(scale_set_id)
    {
        return Err(ScaleSetError::Quarantined(format!(
            "runner {runner_id} ({}, scale_set {:?}) does not match owned runner {expected_name:?} on Scale Set {scale_set_id}; refusing to delete foreign runner",
            runner.name, runner.runner_scale_set_id
        )));
    }
    if runner.is_busy_or_online() {
        return Err(ScaleSetError::Quarantined(format!(
            "owned runner {runner_id} ({expected_name}) is currently busy or online on GitHub; refusing to delete active runner"
        )));
    }
    client.remove_runner(runner_id).await?;
    if client.get_runner(runner_id).await?.is_some() {
        return Err(ScaleSetError::Quarantined(format!(
            "owned runner {runner_id} still exists after removal"
        )));
    }
    Ok(())
}

/// Verifies owned ephemeral runner absence by exact name. Refuses to delete a foreign runner or a
/// runner GitHub currently reports as busy or online.
async fn verify_and_remove_macos_runner_by_name(
    client: &ScaleSetClient,
    scale_set_id: i64,
    runner_name: &str,
) -> Result<(), ScaleSetError> {
    let Some(runner) = client.get_runner_by_name(runner_name).await? else {
        return Ok(());
    };
    if runner.name != runner_name || runner.runner_scale_set_id != Some(scale_set_id) {
        return Err(ScaleSetError::Quarantined(format!(
            "runner {runner_name} (id {}, scale_set {:?}) does not match owned Scale Set {scale_set_id}; refusing to delete foreign runner",
            runner.id, runner.runner_scale_set_id
        )));
    }
    if runner.is_busy_or_online() {
        return Err(ScaleSetError::Quarantined(format!(
            "owned runner {} ({runner_name}) is currently busy or online on GitHub; refusing to delete active runner",
            runner.id
        )));
    }
    client.remove_runner(runner.id).await?;
    if client.get_runner(runner.id).await?.is_some() {
        return Err(ScaleSetError::Quarantined(format!(
            "owned runner {} still exists after removal",
            runner.id
        )));
    }
    Ok(())
}

async fn verified_set_teardown(
    client: &ScaleSetClient,
    set_record_id: Uuid,
    scale_set_id: Option<i64>,
    session_id: Option<&str>,
    scale_set_name: &str,
    runner_group_id: i64,
) -> Result<(), ScaleSetError> {
    mdb::set_set_phase(set_record_id, SetPhase::TearingDown, Utc::now())
        .await
        .map_err(|err| {
            ScaleSetError::Quarantined(format!(
                "failed to persist Scale Set TearingDown phase (failing closed): {err}"
            ))
        })?;

    let Some(scale_set_id) = scale_set_id else {
        return match client
            .find_scale_set_by_name(runner_group_id, scale_set_name)
            .await
        {
            Ok(None) => {
                mdb::mark_set_cleaned(set_record_id, Utc::now())
                    .await
                    .map_err(|err| {
                        ScaleSetError::Quarantined(format!(
                            "failed to persist Scale Set Cleaned state (failing closed): {err}"
                        ))
                    })?;
                Ok(())
            }
            Ok(Some(found)) => {
                let reason = format!(
                    "ambiguous Scale Set {} (id {}) exists without persisted ID; refusing to delete",
                    found.name, found.id
                );
                let _ = mdb::mark_set_quarantined(set_record_id, &reason, Utc::now()).await;
                Err(ScaleSetError::Quarantined(reason))
            }
            Err(err) => {
                let reason = format!("could not verify Scale Set absence: {err}");
                let _ = mdb::mark_set_quarantined(set_record_id, &reason, Utc::now()).await;
                Err(err)
            }
        };
    };

    let scale_set_present = match client.get_scale_set_by_id(scale_set_id).await {
        Ok(None) => false,
        Ok(Some(ss)) => {
            if ss.id != scale_set_id
                || ss.name != scale_set_name
                || ss.runner_group_id != runner_group_id
            {
                let reason = format!(
                    "Scale Set id {scale_set_id} belongs to {:?} (group {}), expected {:?} (group {}); refusing to delete foreign resource",
                    ss.name, ss.runner_group_id, scale_set_name, runner_group_id
                );
                let _ = mdb::mark_set_quarantined(set_record_id, &reason, Utc::now()).await;
                return Err(ScaleSetError::Quarantined(reason));
            }
            true
        }
        Err(err) => {
            let reason = format!("could not verify Scale Set ownership: {err}");
            let _ = mdb::mark_set_quarantined(set_record_id, &reason, Utc::now()).await;
            return Err(err);
        }
    };

    let mut first_error: Option<ScaleSetError> = None;

    if scale_set_present
        && let Some(session_id) = session_id
        && let Err(err) = client.delete_session(scale_set_id, session_id).await
    {
        first_error.get_or_insert(err);
    }

    if scale_set_present {
        if let Err(err) = client.delete_scale_set(scale_set_id).await {
            first_error.get_or_insert(err);
        } else {
            match client.get_scale_set_by_id(scale_set_id).await {
                Ok(None) => {}
                Ok(Some(_)) => {
                    first_error.get_or_insert_with(|| {
                        ScaleSetError::Quarantined(format!(
                            "Scale Set {scale_set_id} still exists after deletion"
                        ))
                    });
                }
                Err(err) => {
                    first_error.get_or_insert(err);
                }
            }
        }
    }

    match first_error {
        None => {
            mdb::mark_set_cleaned(set_record_id, Utc::now())
                .await
                .map_err(|err| {
                    ScaleSetError::Quarantined(format!(
                        "failed to persist Scale Set Cleaned state (failing closed): {err}"
                    ))
                })?;
            Ok(())
        }
        Some(err) => {
            let _ = mdb::mark_set_quarantined(set_record_id, &err.to_string(), Utc::now()).await;
            Err(err)
        }
    }
}

async fn prepare_private_repo_tokens(
    api: &str,
    target: &PrivateRepoTarget,
) -> Result<(RedactedSecret, RedactedSecret), ScaleSetError> {
    let credentials = Credentials::stored()
        .await
        .map_err(|_| ScaleSetError::AppMissing)?;
    verify_repo_installation(api, &credentials, target, RepoInstallationPurpose::ProofRun).await?;
    let repo_admin_token = mint_private_repo_admin_token(api, &credentials, target).await?;
    verify_live_private_repository(api, &repo_admin_token, target).await?;
    let actions_read_token =
        mint_private_repo_actions_read_token(api, &credentials, target).await?;
    Ok((repo_admin_token, actions_read_token))
}

async fn verify_private_repo_live_for_recovery(
    api: &str,
    target: &PrivateRepoTarget,
) -> Result<(), ScaleSetError> {
    let credentials = Credentials::stored()
        .await
        .map_err(|_| ScaleSetError::AppMissing)?;
    verify_repo_installation(api, &credentials, target, RepoInstallationPurpose::Recovery).await?;
    let repo_admin_token = mint_private_repo_admin_token(api, &credentials, target).await?;
    verify_live_private_repository(api, &repo_admin_token, target).await
}

async fn prepare_private_repo_admin_client(
    api: &str,
    target: &PrivateRepoTarget,
) -> Result<ScaleSetClient, ScaleSetError> {
    let credentials = Credentials::stored()
        .await
        .map_err(|_| ScaleSetError::AppMissing)?;
    verify_repo_installation(api, &credentials, target, RepoInstallationPurpose::Recovery).await?;
    let repo_admin_token = mint_private_repo_admin_token(api, &credentials, target).await?;
    verify_live_private_repository(api, &repo_admin_token, target).await?;
    let admin_auth = exchange_repo_actions_admin_token(api, target, &repo_admin_token).await?;
    Ok(ScaleSetClient::new(api.to_owned(), admin_auth))
}

impl PrivateRepoTarget {
    /// Constructs a verified [`PrivateRepoTarget`] from an allowlisted native macOS entry.
    pub fn from_macos_allowlist(entry: &MacosNativeAllowlistEntry) -> Result<Self, ScaleSetError> {
        entry.validate().map_err(ScaleSetError::NotAuthorized)?;
        Ok(Self {
            app_id: MACOS_NATIVE_APPROVED_APP_ID,
            organization: MACOS_NATIVE_APPROVED_ORGANIZATION.to_owned(),
            organization_id: MACOS_NATIVE_APPROVED_ORGANIZATION_ID,
            installation_id: MACOS_NATIVE_APPROVED_INSTALLATION_ID,
            repository_name: entry.repository_name().to_owned(),
            repository_id: entry.repository_id,
        })
    }

    /// Constructs a verified [`PrivateRepoTarget`] from a durable SQLite macOS record, enforcing
    /// immutable org/installation pins and permanent public/Sabre repository exclusions.
    pub fn from_durable_macos_record(
        organization: &str,
        organization_id: i64,
        installation_id: i64,
        repository: &str,
        repository_id: i64,
    ) -> Result<Self, ScaleSetError> {
        if !organization.eq_ignore_ascii_case(MACOS_NATIVE_APPROVED_ORGANIZATION) {
            return Err(ScaleSetError::NotAuthorized(format!(
                "organization {organization:?} does not match approved {MACOS_NATIVE_APPROVED_ORGANIZATION}"
            )));
        }
        if organization_id != MACOS_NATIVE_APPROVED_ORGANIZATION_ID {
            return Err(ScaleSetError::NotAuthorized(format!(
                "organization_id {organization_id} does not match approved {MACOS_NATIVE_APPROVED_ORGANIZATION_ID}"
            )));
        }
        if installation_id != MACOS_NATIVE_APPROVED_INSTALLATION_ID {
            return Err(ScaleSetError::NotAuthorized(format!(
                "installation_id {installation_id} does not match approved {MACOS_NATIVE_APPROVED_INSTALLATION_ID}"
            )));
        }
        validate_private_repository_identity(organization, repository, repository_id)
            .map_err(ScaleSetError::NotAuthorized)?;
        let (_, repo_name) = repository.split_once('/').ok_or_else(|| {
            ScaleSetError::NotAuthorized("repository must be in owner/name form".into())
        })?;
        Ok(Self {
            app_id: MACOS_NATIVE_APPROVED_APP_ID,
            organization: MACOS_NATIVE_APPROVED_ORGANIZATION.to_owned(),
            organization_id: MACOS_NATIVE_APPROVED_ORGANIZATION_ID,
            installation_id: MACOS_NATIVE_APPROVED_INSTALLATION_ID,
            repository_name: repo_name.to_owned(),
            repository_id,
        })
    }
}

fn classify_macos_completion_identity(
    dispatched: &MacosQueueJobIdentity,
    message: &JobMessageBase,
) -> CompletionIdentityMatch {
    let msg_type = message_type_category(&message.message_type);
    let req_cat = runner_request_id_category(message.runner_request_id);
    let jid_cat = queue_job_id_category(&message.job_id);

    match dispatched {
        MacosQueueJobIdentity::DirectAssignedUuid(expected_uuid) => {
            if message.runner_request_id < 0 {
                return CompletionIdentityMatch::ConflictingIdentity(format!(
                    "Scale Set {msg_type} has negative runnerRequestId (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
                ));
            }
            if message.runner_request_id > 0 {
                if parse_non_nil_queue_uuid(&message.job_id) == Some(*expected_uuid) {
                    return CompletionIdentityMatch::ConflictingIdentity(format!(
                        "Scale Set {msg_type} switched identity from direct zero_uuid to positive runnerRequestId (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
                    ));
                }
                return CompletionIdentityMatch::ForeignJob(format!(
                    "unexpected foreign {msg_type} arrived while observing direct zero_uuid job (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
                ));
            }
            match parse_non_nil_queue_uuid(&message.job_id) {
                Some(incoming) if incoming == *expected_uuid => CompletionIdentityMatch::SameJob,
                Some(_) => CompletionIdentityMatch::ForeignJob(format!(
                    "unexpected foreign zero-ID {msg_type} with distinct jobId UUID arrived while observing direct zero_uuid job (messageType={msg_type}, runnerRequestId=zero, jobId=valid_uuid)"
                )),
                None => CompletionIdentityMatch::ConflictingIdentity(format!(
                    "Scale Set {msg_type} with zero runnerRequestId lacks valid non-nil jobId UUID (messageType={msg_type}, runnerRequestId=zero, jobId={jid_cat})"
                )),
            }
        }
        MacosQueueJobIdentity::RequestId {
            runner_request_id: expected_id,
            queue_job_id: expected_qid,
        } => {
            if message.runner_request_id < 0 {
                return CompletionIdentityMatch::ConflictingIdentity(format!(
                    "Scale Set {msg_type} has negative runnerRequestId (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
                ));
            }
            if message.runner_request_id == 0 {
                let same_queue_job = !message.job_id.trim().is_empty()
                    && (message.job_id.trim() == expected_qid
                        || parse_non_nil_queue_uuid(&message.job_id)
                            .zip(parse_non_nil_queue_uuid(expected_qid))
                            .is_some_and(|(a, b)| a == b));
                if same_queue_job {
                    return CompletionIdentityMatch::ConflictingIdentity(format!(
                        "Scale Set {msg_type} switched identity from positive runnerRequestId to zero (messageType={msg_type}, runnerRequestId=zero, jobId={jid_cat})"
                    ));
                }
                return CompletionIdentityMatch::ForeignJob(format!(
                    "unexpected foreign zero-ID {msg_type} arrived while observing positive runnerRequestId (messageType={msg_type}, runnerRequestId=zero, jobId={jid_cat})"
                ));
            }
            if message.runner_request_id == *expected_id {
                CompletionIdentityMatch::SameJob
            } else {
                CompletionIdentityMatch::ForeignJob(format!(
                    "unexpected foreign {msg_type} arrived while observing positive runnerRequestId (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
                ))
            }
        }
    }
}

/// Verifies a Scale Set `JobAvailable` / `JobAssigned` message against a native macOS approved
/// private job tuple and returns its authoritative [`MacosQueueJobIdentity`].
///
/// Permits `runnerRequestId == 0` ONLY on direct `JobAssigned` with a valid non-nil hyphenated
/// `jobId` UUID and all private checks; rejects negative IDs, zero `JobAvailable`, and any
/// mismatch or untrusted field.
pub fn verify_macos_job_message(
    approved: &MacosApprovedJob,
    message: &JobMessageBase,
) -> Result<MacosQueueJobIdentity, ScaleSetError> {
    let msg_type = message_type_category(&message.message_type);
    let req_cat = runner_request_id_category(message.runner_request_id);
    let jid_cat = queue_job_id_category(&message.job_id);

    if !matches!(
        message.message_type.as_str(),
        "JobAvailable" | "JobAssigned"
    ) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set job message has unsupported type for assignment correlation (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
        )));
    }

    let identity = if message.runner_request_id < 0 {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set job message has negative runnerRequestId (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
        )));
    } else if message.runner_request_id == 0 {
        if message.message_type != "JobAssigned" {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "Scale Set zero runnerRequestId is only permitted for private direct JobAssigned (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
            )));
        }
        let Some(job_uuid) = parse_non_nil_queue_uuid(&message.job_id) else {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "Scale Set private direct JobAssigned with zero runnerRequestId requires a valid non-nil jobId UUID (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
            )));
        };
        MacosQueueJobIdentity::DirectAssignedUuid(job_uuid)
    } else {
        let trimmed_qid = message.job_id.trim();
        if trimmed_qid.is_empty() {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "Scale Set job message missing queue jobId (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
            )));
        }
        MacosQueueJobIdentity::RequestId {
            runner_request_id: message.runner_request_id,
            queue_job_id: trimmed_qid.to_owned(),
        }
    };

    if !message
        .owner_name
        .eq_ignore_ascii_case(&approved.target.organization)
        || !message
            .repository_name
            .eq_ignore_ascii_case(&approved.target.repository_name)
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set job repository {}/{} does not match approved {} (messageType={msg_type}, runnerRequestId={req_cat})",
            message.owner_name,
            message.repository_name,
            approved.repository_full_name()
        )));
    }
    if message.workflow_run_id != approved.run_id {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set workflowRunId {} does not match approved {} (messageType={msg_type}, runnerRequestId={req_cat})",
            message.workflow_run_id, approved.run_id
        )));
    }
    if !macos_workflow_ref_matches(&message.job_workflow_ref, approved) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set jobWorkflowRef {:?} does not match approved {:?} (messageType={msg_type}, runnerRequestId={req_cat})",
            message.job_workflow_ref,
            approved.expected_workflow_ref()
        )));
    }
    if message.job_display_name != approved.job_name {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set jobDisplayName {:?} does not match approved {:?} (messageType={msg_type}, runnerRequestId={req_cat})",
            message.job_display_name, approved.job_name
        )));
    }
    if message.event_name != MACOS_NATIVE_EVENT {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set job eventName {:?} does not match pinned {MACOS_NATIVE_EVENT:?} (messageType={msg_type}, runnerRequestId={req_cat})",
            message.event_name
        )));
    }
    if message.request_labels.len() != 1 || message.request_labels[0] != approved.scale_set_name {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set job requestLabels {:?} must contain only the sole pinned label {:?} (messageType={msg_type}, runnerRequestId={req_cat})",
            message.request_labels, approved.scale_set_name
        )));
    }
    Ok(identity)
}

/// Verifies a `JobStarted` Scale Set message against the dispatched [`MacosQueueJobIdentity`] and
/// runner identity.
pub fn verify_macos_job_started(
    approved: &MacosApprovedJob,
    dispatched: &MacosQueueJobIdentity,
    expected_runner_id: i64,
    expected_runner_name: &str,
    message: &JobMessageBase,
) -> Result<(), ScaleSetError> {
    let msg_type = message_type_category(&message.message_type);
    let req_cat = runner_request_id_category(message.runner_request_id);
    let jid_cat = queue_job_id_category(&message.job_id);

    if message.message_type != "JobStarted" {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "expected JobStarted message (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
        )));
    }
    match classify_macos_completion_identity(dispatched, message) {
        CompletionIdentityMatch::SameJob => {}
        CompletionIdentityMatch::ConflictingIdentity(msg) => {
            return Err(ScaleSetError::CorrelationMismatch(msg));
        }
        CompletionIdentityMatch::ForeignJob(msg) => {
            return Err(ScaleSetError::UnexpectedJob(msg));
        }
    }
    verify_macos_lifecycle_fields(
        approved,
        dispatched,
        expected_runner_id,
        expected_runner_name,
        message,
        "JobStarted",
    )
}

/// Verifies an authoritative `JobCompleted` Scale Set message for a dispatched native macOS job.
pub fn verify_macos_job_completed(
    approved: &MacosApprovedJob,
    dispatched: &MacosQueueJobIdentity,
    expected_runner_id: i64,
    expected_runner_name: &str,
    message: &JobMessageBase,
) -> Result<String, ScaleSetError> {
    let msg_type = message_type_category(&message.message_type);
    let req_cat = runner_request_id_category(message.runner_request_id);
    let jid_cat = queue_job_id_category(&message.job_id);

    if message.message_type != "JobCompleted" {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "expected JobCompleted message (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
        )));
    }
    match classify_macos_completion_identity(dispatched, message) {
        CompletionIdentityMatch::SameJob => {}
        CompletionIdentityMatch::ConflictingIdentity(msg) => {
            return Err(ScaleSetError::CorrelationMismatch(msg));
        }
        CompletionIdentityMatch::ForeignJob(msg) => {
            return Err(ScaleSetError::UnexpectedJob(msg));
        }
    }
    verify_macos_lifecycle_fields(
        approved,
        dispatched,
        expected_runner_id,
        expected_runner_name,
        message,
        "JobCompleted",
    )?;
    let raw_result = message
        .result
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ScaleSetError::CompletionUnverified(
                "GitHub JobCompleted omitted an authoritative job conclusion".into(),
            )
        })?;
    if !raw_result.eq_ignore_ascii_case("succeeded") {
        return Err(ScaleSetError::JobNotSucceeded(format!(
            "GitHub Actions reported non-successful job conclusion {raw_result:?} despite runner exit 0"
        )));
    }
    Ok(raw_result.to_owned())
}

fn verify_macos_lifecycle_fields(
    approved: &MacosApprovedJob,
    dispatched: &MacosQueueJobIdentity,
    expected_runner_id: i64,
    expected_runner_name: &str,
    message: &JobMessageBase,
    event_label: &'static str,
) -> Result<(), ScaleSetError> {
    let req_cat = runner_request_id_category(message.runner_request_id);
    let jid_cat = queue_job_id_category(&message.job_id);

    if message.runner_id != Some(expected_runner_id) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "{event_label} runnerId {:?} does not match dispatched runner {expected_runner_id} (messageType={event_label}, runnerRequestId={req_cat})",
            message.runner_id
        )));
    }
    if message.runner_name.as_deref() != Some(expected_runner_name) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "{event_label} runnerName {:?} does not match dispatched runner {expected_runner_name:?} (messageType={event_label}, runnerRequestId={req_cat})",
            message.runner_name
        )));
    }
    match dispatched {
        MacosQueueJobIdentity::DirectAssignedUuid(expected_uuid) => {
            if message.runner_request_id != 0
                || parse_non_nil_queue_uuid(&message.job_id) != Some(*expected_uuid)
            {
                return Err(ScaleSetError::CorrelationMismatch(format!(
                    "{event_label} direct zero_uuid identity mismatch (messageType={event_label}, runnerRequestId={req_cat}, jobId={jid_cat})"
                )));
            }
        }
        MacosQueueJobIdentity::RequestId { queue_job_id, .. } => {
            if message.job_id.trim().is_empty() || message.job_id.trim() != queue_job_id {
                return Err(ScaleSetError::CorrelationMismatch(format!(
                    "{event_label} jobId mismatch (messageType={event_label}, runnerRequestId={req_cat}, jobId={jid_cat})"
                )));
            }
        }
    }
    if message.workflow_run_id != approved.run_id {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "{event_label} workflowRunId {} does not match approved {} (messageType={event_label}, runnerRequestId={req_cat})",
            message.workflow_run_id, approved.run_id
        )));
    }
    if !message
        .owner_name
        .eq_ignore_ascii_case(&approved.target.organization)
        || !message
            .repository_name
            .eq_ignore_ascii_case(&approved.target.repository_name)
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "{event_label} repository {}/{} does not match approved {} (messageType={event_label}, runnerRequestId={req_cat})",
            message.owner_name,
            message.repository_name,
            approved.repository_full_name()
        )));
    }
    if message.job_display_name != approved.job_name {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "{event_label} jobDisplayName {:?} does not match approved {:?} (messageType={event_label}, runnerRequestId={req_cat})",
            message.job_display_name, approved.job_name
        )));
    }
    if !macos_workflow_ref_matches(&message.job_workflow_ref, approved) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "{event_label} jobWorkflowRef {:?} does not match approved {:?} (messageType={event_label}, runnerRequestId={req_cat})",
            message.job_workflow_ref,
            approved.expected_workflow_ref()
        )));
    }
    if message.event_name != MACOS_NATIVE_EVENT {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "{event_label} eventName {:?} does not match pinned {MACOS_NATIVE_EVENT:?} (messageType={event_label}, runnerRequestId={req_cat})",
            message.event_name
        )));
    }
    Ok(())
}

fn macos_workflow_ref_matches(actual: &str, approved: &MacosApprovedJob) -> bool {
    let Some((repo_and_path, git_ref)) = actual.split_once('@') else {
        return false;
    };
    if git_ref != approved.git_ref {
        return false;
    }
    let mut parts = repo_and_path.splitn(3, '/');
    let (Some(owner), Some(repo), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    owner.eq_ignore_ascii_case(&approved.target.organization)
        && repo.eq_ignore_ascii_case(&approved.target.repository_name)
        && path == approved.workflow_path
}

#[derive(Deserialize)]
struct WorkflowRunAttempt {
    id: i64,
    run_attempt: u32,
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    actor: Option<RunActor>,
    #[serde(default)]
    triggering_actor: Option<RunActor>,
    path: String,
    head_branch: Option<String>,
    head_sha: String,
    repository: RunRepository,
    head_repository: Option<RunRepository>,
}

#[derive(Deserialize)]
struct RunActor {
    #[serde(default)]
    login: Option<String>,
}

#[derive(Deserialize)]
struct RunRepository {
    id: i64,
    full_name: String,
    #[serde(default)]
    private: Option<bool>,
    #[serde(default)]
    visibility: Option<String>,
    #[serde(default)]
    fork: Option<bool>,
    #[serde(default)]
    owner: Option<RunRepositoryOwner>,
}

#[derive(Deserialize)]
struct RunRepositoryOwner {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    login: Option<String>,
}

#[derive(Deserialize)]
struct WorkflowJobsPage {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    jobs: Vec<WorkflowJob>,
}

#[derive(Clone, Deserialize)]
struct WorkflowJob {
    id: i64,
    run_id: i64,
    run_attempt: u32,
    head_sha: String,
    name: String,
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    runner_id: Option<i64>,
    #[serde(default)]
    runner_name: Option<String>,
    #[serde(default)]
    labels: Vec<String>,
}

/// Correlates a native macOS private assignment against GitHub's Actions REST API (`attempts` and
/// `jobs?per_page=100`). Requires exact unique `(job_id, job_name)`, sole job in the attempt
/// targeting `scale_set_name`, sole pinned label, private non-fork repository & head_repository,
/// `workflow_dispatch`, and allowlisted actor/triggering_actor.
async fn verify_macos_github_run_and_job(
    api: &str,
    actions_read_token: &RedactedSecret,
    approved: &MacosApprovedJob,
) -> Result<(), ScaleSetError> {
    let attempt_path = format!(
        "/repos/{}/{}/actions/runs/{}/attempts/{}",
        approved.target.organization,
        approved.target.repository_name,
        approved.run_id,
        approved.run_attempt
    );
    let run_resp =
        send(request(Method::GET, api, &attempt_path).token(actions_read_token.expose()))
            .await
            .map_err(|_| {
                ScaleSetError::UpstreamUnavailable(
                    "could not fetch GitHub workflow run attempt".into(),
                )
            })?;
    let run_status = run_resp.status().as_u16();
    if (300..400).contains(&run_status) {
        return Err(ScaleSetError::NotAuthorized(
            "GitHub redirected workflow run attempt lookup; failing closed".into(),
        ));
    }
    if run_status == 404 {
        return Err(ScaleSetError::CorrelationMismatch(
            "approved workflow run attempt does not exist on GitHub".into(),
        ));
    }
    if !run_resp.successful() {
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "workflow run attempt read failed (HTTP {run_status})"
        )));
    }
    let run: WorkflowRunAttempt = run_resp.json().map_err(|_| {
        ScaleSetError::UpstreamUnavailable("malformed workflow run attempt response".into())
    })?;

    verify_macos_run_attempt(approved, &run)?;
    let page = fetch_workflow_jobs_page(api, actions_read_token, &attempt_path)
        .await
        .map_err(PollMessageError::into_scale_set_error)?;
    verify_macos_runnable_job(approved, &page)
}

async fn verify_macos_github_job_completed(
    api: &str,
    actions_read_token: &RedactedSecret,
    approved: &MacosApprovedJob,
    expected_runner_id: i64,
    expected_runner_name: &str,
    deadline: Instant,
) -> Result<(), ScaleSetError> {
    let attempt_path = format!(
        "/repos/{}/{}/actions/runs/{}/attempts/{}",
        approved.target.organization,
        approved.target.repository_name,
        approved.run_id,
        approved.run_attempt
    );
    let mut transient_attempts: u32 = 0;

    loop {
        let page = match fetch_workflow_jobs_page(api, actions_read_token, &attempt_path).await {
            Ok(page) => {
                transient_attempts = 0;
                page
            }
            Err(PollMessageError::Fatal(err)) => return Err(err),
            Err(PollMessageError::Transient(err)) => {
                transient_attempts += 1;
                if transient_attempts > MAX_TRANSIENT_REST_RETRIES {
                    return Err(err);
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(ScaleSetError::CompletionUnverified(
                        "timed out waiting for GitHub REST workflow job completion after JobCompleted"
                            .into(),
                    ));
                };
                if remaining.is_zero() {
                    return Err(ScaleSetError::CompletionUnverified(
                        "timed out waiting for GitHub REST workflow job completion after JobCompleted"
                            .into(),
                    ));
                }
                let wait = remaining.min(COMPLETION_REST_POLL_INTERVAL);
                cancel::wait(async {
                    tokio::time::sleep(wait).await;
                    Ok(())
                })
                .await
                .map_err(|_| ScaleSetError::Cancelled)?;
                continue;
            }
        };

        let matches: Vec<&WorkflowJob> = page
            .jobs
            .iter()
            .filter(|job| job.id == approved.job_id)
            .collect();
        let [job] = matches.as_slice() else {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "REST completion expected exactly 1 job with id {}, found {}",
                approved.job_id,
                matches.len()
            )));
        };
        if job.run_id != approved.run_id
            || job.run_attempt != approved.run_attempt
            || !job.head_sha.eq_ignore_ascii_case(&approved.head_sha)
            || job.name != approved.job_name
            || job.labels.len() != 1
            || job.labels[0] != approved.scale_set_name
        {
            return Err(ScaleSetError::CorrelationMismatch(
                "REST workflow job identity diverged during completion verification".into(),
            ));
        }
        match job.status.as_str() {
            "queued" | "in_progress" => {}
            "completed" => {
                if job.runner_id != Some(expected_runner_id)
                    || job.runner_name.as_deref() != Some(expected_runner_name)
                {
                    return Err(ScaleSetError::CorrelationMismatch(format!(
                        "REST completed job runner ({:?}, {:?}) does not match dispatched runner ({expected_runner_id}, {expected_runner_name:?})",
                        job.runner_id, job.runner_name
                    )));
                }
                let conclusion = job
                    .conclusion
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ScaleSetError::CompletionUnverified(
                            "GitHub REST completed job omitted conclusion".into(),
                        )
                    })?;
                if !conclusion.eq_ignore_ascii_case("success") {
                    return Err(ScaleSetError::JobNotSucceeded(format!(
                        "GitHub REST reported non-success job conclusion {conclusion:?}"
                    )));
                }
                return Ok(());
            }
            other => {
                return Err(ScaleSetError::CompletionUnverified(format!(
                    "unexpected GitHub REST job status {other:?} during completion verification"
                )));
            }
        }

        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(ScaleSetError::CompletionUnverified(
                "timed out waiting for GitHub REST workflow job completion after JobCompleted"
                    .into(),
            ));
        };
        if remaining.is_zero() {
            return Err(ScaleSetError::CompletionUnverified(
                "timed out waiting for GitHub REST workflow job completion after JobCompleted"
                    .into(),
            ));
        }
        let wait = remaining.min(COMPLETION_REST_POLL_INTERVAL);
        cancel::wait(async {
            tokio::time::sleep(wait).await;
            Ok(())
        })
        .await
        .map_err(|_| ScaleSetError::Cancelled)?;
    }
}

async fn fetch_workflow_jobs_page(
    api: &str,
    actions_read_token: &RedactedSecret,
    attempt_path: &str,
) -> Result<WorkflowJobsPage, PollMessageError> {
    let jobs_path = format!("{attempt_path}/jobs?per_page=100");
    let jobs_resp = send(request(Method::GET, api, &jobs_path).token(actions_read_token.expose()))
        .await
        .map_err(|_| {
            PollMessageError::Transient(ScaleSetError::UpstreamUnavailable(
                "could not fetch GitHub workflow run jobs".into(),
            ))
        })?;
    let status = jobs_resp.status().as_u16();
    if (300..400).contains(&status) {
        return Err(PollMessageError::Fatal(ScaleSetError::NotAuthorized(
            "GitHub redirected workflow run jobs lookup; failing closed".into(),
        )));
    }
    if !jobs_resp.successful() {
        let err = ScaleSetError::UpstreamUnavailable(format!(
            "workflow run jobs read failed (HTTP {status})"
        ));
        return if status == 429 || (500..600).contains(&status) {
            Err(PollMessageError::Transient(err))
        } else {
            Err(PollMessageError::Fatal(err))
        };
    }
    let page: WorkflowJobsPage = jobs_resp.json().map_err(|_| {
        PollMessageError::Fatal(ScaleSetError::UpstreamUnavailable(
            "malformed workflow run jobs response".into(),
        ))
    })?;
    if page.total_count > page.jobs.len() {
        return Err(PollMessageError::Fatal(ScaleSetError::AmbiguousJob(
            "workflow run attempt has more than 100 jobs; refusing ambiguous correlation".into(),
        )));
    }
    Ok(page)
}

fn verify_macos_run_attempt(
    approved: &MacosApprovedJob,
    run: &WorkflowRunAttempt,
) -> Result<(), ScaleSetError> {
    if run.id != approved.run_id || run.run_attempt != approved.run_attempt {
        return Err(ScaleSetError::CorrelationMismatch(
            "GitHub workflow run ID or attempt does not match approved tuple".into(),
        ));
    }
    verify_private_run_repo(&approved.target, &run.repository, "repository")?;
    let Some(head_repo) = &run.head_repository else {
        return Err(ScaleSetError::CorrelationMismatch(
            "workflow run missing head_repository identity".into(),
        ));
    };
    verify_private_run_repo(&approved.target, head_repo, "head_repository")?;

    if run.path != approved.workflow_path {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow path {:?} does not match approved {:?}",
            run.path, approved.workflow_path
        )));
    }
    if !run.head_sha.eq_ignore_ascii_case(&approved.head_sha) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow head_sha {} does not match approved {}",
            run.head_sha, approved.head_sha
        )));
    }
    let expected_branch_or_tag = approved
        .git_ref
        .strip_prefix("refs/heads/")
        .or_else(|| approved.git_ref.strip_prefix("refs/tags/"));
    if expected_branch_or_tag.is_none() || run.head_branch.as_deref() != expected_branch_or_tag {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow head_branch {:?} does not match approved ref {:?}",
            run.head_branch, approved.git_ref
        )));
    }
    if run.event.as_deref() != Some(MACOS_NATIVE_EVENT) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow run event {:?} does not match pinned {MACOS_NATIVE_EVENT:?}",
            run.event
        )));
    }
    let actor_ok = run
        .actor
        .as_ref()
        .and_then(|a| a.login.as_deref())
        .is_some_and(|login| {
            approved
                .allowed_actors
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(login))
        });
    if !actor_ok {
        return Err(ScaleSetError::CorrelationMismatch(
            "workflow run actor is not in the allowlisted actors for this repository".into(),
        ));
    }
    if let Some(triggering) = &run.triggering_actor
        && !triggering.login.as_deref().is_some_and(|login| {
            approved
                .allowed_actors
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(login))
        })
    {
        return Err(ScaleSetError::CorrelationMismatch(
            "workflow run triggering_actor is not in the allowlisted actors for this repository"
                .into(),
        ));
    }
    Ok(())
}

fn verify_private_run_repo(
    target: &PrivateRepoTarget,
    repo: &RunRepository,
    field: &str,
) -> Result<(), ScaleSetError> {
    if repo.id != target.repository_id || !repo.full_name.eq_ignore_ascii_case(&target.full_name())
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow run {field} {} ({}) does not match approved {} ({})",
            repo.full_name,
            repo.id,
            target.full_name(),
            target.repository_id
        )));
    }
    if repo.private != Some(true)
        || repo
            .visibility
            .as_deref()
            .is_some_and(|vis| vis != "private")
    {
        return Err(ScaleSetError::NotAuthorized(format!(
            "workflow run {field} is not private"
        )));
    }
    if repo.fork == Some(true) {
        return Err(ScaleSetError::NotAuthorized(format!(
            "workflow run {field} is a fork; forked repositories are not permitted"
        )));
    }
    let Some(owner) = &repo.owner else {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow run {field} missing owner identity"
        )));
    };
    if owner.id != Some(target.organization_id)
        || !owner
            .login
            .as_deref()
            .is_some_and(|login| login.eq_ignore_ascii_case(&target.organization))
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow run {field} owner does not match pinned organization identity"
        )));
    }
    Ok(())
}

fn verify_macos_runnable_job(
    approved: &MacosApprovedJob,
    page: &WorkflowJobsPage,
) -> Result<(), ScaleSetError> {
    let same_name_count = page
        .jobs
        .iter()
        .filter(|job| job.name == approved.job_name)
        .count();
    if same_name_count > 1 {
        return Err(ScaleSetError::AmbiguousJob(format!(
            "{same_name_count} jobs in run attempt share name {:?}; refusing ambiguous routing",
            approved.job_name
        )));
    }
    let same_label_count = page
        .jobs
        .iter()
        .filter(|job| job.labels.iter().any(|l| l == &approved.scale_set_name))
        .count();
    if same_label_count > 1 {
        return Err(ScaleSetError::AmbiguousJob(format!(
            "{same_label_count} jobs in run attempt target label {:?}; single-job Scale Set requires a unique label per job",
            approved.scale_set_name
        )));
    }
    let matches: Vec<&WorkflowJob> = page
        .jobs
        .iter()
        .filter(|job| job.id == approved.job_id && job.name == approved.job_name)
        .collect();
    let [job] = matches.as_slice() else {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "no single job matched approved (job_id={}, job_name={:?})",
            approved.job_id, approved.job_name
        )));
    };
    if job.id <= 0
        || job.run_id != approved.run_id
        || job.run_attempt != approved.run_attempt
        || !job.head_sha.eq_ignore_ascii_case(&approved.head_sha)
    {
        return Err(ScaleSetError::CorrelationMismatch(
            "matched workflow job metadata disagrees with approved run/attempt/head".into(),
        ));
    }
    if !matches!(job.status.as_str(), "queued" | "in_progress") {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "matched workflow job is in non-runnable status {:?}",
            job.status
        )));
    }
    if job.labels.len() != 1 || job.labels[0] != approved.scale_set_name {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "matched private workflow job labels {:?} must contain only the sole pinned label {:?}",
            job.labels, approved.scale_set_name
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_approved() -> MacosApprovedJob {
        MacosApprovedJob {
            target: PrivateRepoTarget {
                app_id: MACOS_NATIVE_APPROVED_APP_ID,
                organization: MACOS_NATIVE_APPROVED_ORGANIZATION.to_owned(),
                organization_id: MACOS_NATIVE_APPROVED_ORGANIZATION_ID,
                installation_id: MACOS_NATIVE_APPROVED_INSTALLATION_ID,
                repository_name: "orbit-ci-nick-proof".to_owned(),
                repository_id: 1_500_000_001,
            },
            scale_set_name: "orbit-ci-nick-macos-proof-a".to_owned(),
            workflow_path: ".github/workflows/orbit-nick-macos-proof.yml".to_owned(),
            git_ref: "refs/heads/main".to_owned(),
            head_sha: "1111111111111111111111111111111111111111".to_owned(),
            run_id: 920_001,
            run_attempt: 1,
            job_name: "macos-swift-a".to_owned(),
            job_id: 820_001,
            allowed_actors: vec!["nckrtl".to_owned()],
        }
    }

    #[test]
    fn direct_zero_assignment_requires_job_assigned_and_non_nil_uuid() {
        let approved = sample_approved();
        let valid_uuid = "0b6f1c2e-6a1d-5c3e-9f4a-2d7e8b1c3a5f";
        let foreign_uuid = "99999999-8888-4777-8666-555555555555";

        let base = || JobMessageBase {
            message_type: "JobAssigned".into(),
            runner_request_id: 0,
            repository_name: "orbit-ci-nick-proof".into(),
            owner_name: MACOS_NATIVE_APPROVED_ORGANIZATION.into(),
            job_id: valid_uuid.into(),
            job_display_name: "macos-swift-a".into(),
            workflow_run_id: approved.run_id,
            job_workflow_ref: approved.expected_workflow_ref(),
            event_name: MACOS_NATIVE_EVENT.into(),
            request_labels: vec![approved.scale_set_name.clone()],
            acquire_job_url: None,
            runner_id: None,
            runner_name: None,
            result: None,
        };

        let identity = verify_macos_job_message(&approved, &base())
            .expect("direct zero JobAssigned with valid UUID must succeed");
        assert_eq!(
            identity,
            MacosQueueJobIdentity::DirectAssignedUuid(Uuid::parse_str(valid_uuid).unwrap())
        );
        assert_eq!(identity.positive_request_id(), None);

        // Zero JobAvailable must be rejected.
        let mut zero_avail = base();
        zero_avail.message_type = "JobAvailable".into();
        assert!(matches!(
            verify_macos_job_message(&approved, &zero_avail),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        // Negative runnerRequestId must be rejected.
        let mut negative = base();
        negative.runner_request_id = -5;
        assert!(matches!(
            verify_macos_job_message(&approved, &negative),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        // Missing, nil, non-UUID, or whitespace-padded jobId must be rejected.
        for bad in [
            "",
            "   ",
            "00000000-0000-0000-0000-000000000000",
            "not-a-uuid",
            "0b6f1c2e6a1d5c3e9f4a2d7e8b1c3a5f",
            " 0b6f1c2e-6a1d-5c3e-9f4a-2d7e8b1c3a5f ",
        ] {
            let mut m = base();
            m.job_id = bad.into();
            assert!(
                matches!(
                    verify_macos_job_message(&approved, &m),
                    Err(ScaleSetError::CorrelationMismatch(_))
                ),
                "bad jobId {bad:?} must be rejected"
            );
        }

        // JobStarted and JobCompleted verify exact UUID + runner identity.
        let mut started = base();
        started.message_type = "JobStarted".into();
        started.runner_id = Some(500);
        started.runner_name = Some("orbit-ci-nick-abc".into());
        assert!(
            verify_macos_job_started(&approved, &identity, 500, "orbit-ci-nick-abc", &started)
                .is_ok()
        );

        let mut completed = started.clone();
        completed.message_type = "JobCompleted".into();
        completed.result = Some("succeeded".into());
        assert_eq!(
            verify_macos_job_completed(&approved, &identity, 500, "orbit-ci-nick-abc", &completed)
                .unwrap(),
            "succeeded"
        );

        // Foreign zero UUID fails as UnexpectedJob.
        let mut foreign = completed.clone();
        foreign.job_id = foreign_uuid.into();
        assert!(matches!(
            verify_macos_job_completed(&approved, &identity, 500, "orbit-ci-nick-abc", &foreign),
            Err(ScaleSetError::UnexpectedJob(_))
        ));

        // Switched positive ID with same UUID fails as CorrelationMismatch.
        let mut switched = completed.clone();
        switched.runner_request_id = 777;
        assert!(matches!(
            verify_macos_job_completed(&approved, &identity, 500, "orbit-ci-nick-abc", &switched),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));
    }

    #[test]
    fn runnable_job_rejects_shared_label_across_two_jobs_in_same_attempt() {
        let approved = sample_approved();
        let page = WorkflowJobsPage {
            total_count: 2,
            jobs: vec![
                WorkflowJob {
                    id: approved.job_id,
                    run_id: approved.run_id,
                    run_attempt: approved.run_attempt,
                    head_sha: approved.head_sha.clone(),
                    name: approved.job_name.clone(),
                    status: "queued".into(),
                    conclusion: None,
                    runner_id: None,
                    runner_name: None,
                    labels: vec![approved.scale_set_name.clone()],
                },
                WorkflowJob {
                    id: approved.job_id + 1,
                    run_id: approved.run_id,
                    run_attempt: approved.run_attempt,
                    head_sha: approved.head_sha.clone(),
                    name: "macos-swift-b".into(),
                    status: "queued".into(),
                    conclusion: None,
                    runner_id: None,
                    runner_name: None,
                    labels: vec![approved.scale_set_name.clone()],
                },
            ],
        };
        assert!(matches!(
            verify_macos_runnable_job(&approved, &page),
            Err(ScaleSetError::AmbiguousJob(_))
        ));
    }
}

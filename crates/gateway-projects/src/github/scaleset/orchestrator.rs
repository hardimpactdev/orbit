//! Hub-side bounded single-job Scale Set proof orchestrator with durable fail-closed restart
//! recovery.
//!
//! Enforces:
//! - Hub-only GitHub App auth, restricted org runner token minting, and official
//!   `actions/scaleset` v0.5.0 two-step registration (`auth.rs`)
//! - Durable non-secret intent/ownership persistence (`db::scaleset`) BEFORE every external side
//!   effect and immediate persistence of every returned GitHub/Actions ID
//! - One unique Scale Set (`X-ScaleSetMaxCapacity: 1`, `RunnerSetting.disableUpdate = true`),
//!   refusing existing names
//! - Fail-closed correlation against both Scale Set messages and GitHub REST API (`correlate.rs`)
//! - Deduplication of duplicate job messages, acknowledgement ONLY after validation/acquisition,
//!   and refusal of any second/foreign job
//! - Sealed one-use `ci.scaleset_run` order dispatch via
//!   `orbit_gateway_core::operations::send_order_receipt` (zeroizing transient JSON params before
//!   awaiting)
//! - Safe reconciliation boundaries (no blanket override):
//!   - Hub NEVER infers Technician container absence from an error code or error class alone.
//!   - Technician cleanup is marked verified ONLY when a received `ci.scaleset_run` receipt carries
//!     either a matching [`RunResult`] with `cleanup_verified == true` or an explicit,
//!     assignment-bound [`CleanupEvidence`] (`run_id`, `container_name`, `runner_name`,
//!     `image_alias`, `image_fingerprint`, `cleanup_verified == true`) in `ActionResult.output`.
//!   - Lost/timed-out order replies, missing/mismatched cleanup evidence, identity mismatch, or
//!     incomplete Hub/Technician teardown ALWAYS quarantine single-proof admission across restarts
//!     with no blanket override or unverified unlock switch.
//!   - Verified cleanup on a failed/cancelled Technician run preserves the original failure or
//!     cancellation outcome while marking the proof `Cleaned` once Hub teardown also verifies clean.
//! - Authoritative completion: runner exit `0` alone NEVER certifies proof success; a matching
//!   `JobCompleted` event with `"succeeded"` conclusion is mandatory.
//! - Durable Hub restart recovery (`resume_interrupted_proof`): never replays a proof, reconciles
//!   owned resources by exact persisted identity only, and quarantines on any ambiguity.

use std::collections::HashSet;
use std::time::Duration;

use chrono::Utc;
use orbit_gateway_core::AppState;
use orbit_gateway_core::db::scaleset::{self as sdb, Phase};
use orbit_gateway_core::operations::{self, JobError, cancel};
use orbit_proto::action;
use orbit_proto::scaleset::{
    APPROVED_INSTALLATION_ID, APPROVED_ORGANIZATION, APPROVED_REPOSITORY, APPROVED_REPOSITORY_ID,
    CleanupEvidence, ResourceLimits, RunRequest, RunResult,
};
use serde::Serialize;
use tokio::time::Instant;
use uuid::Uuid;

use super::auth::{
    RepoInstallationPurpose, exchange_actions_admin_token, exchange_repo_actions_admin_token,
    mint_org_runner_token, mint_private_repo_actions_read_token, mint_private_repo_admin_token,
    mint_repo_actions_read_token, verify_live_private_repository, verify_org_installation,
    verify_repo_installation,
};
use super::client::{
    DEFAULT_RUNNER_GROUP_ID, JobMessage, JobMessageBase, ScaleSetClient, ScaleSetSession,
    parse_non_nil_queue_uuid, queue_job_id_category, runner_request_id_category,
};
use super::correlate::{
    ApprovedJob, CompletionIdentityMatch, QueueJobIdentity, classify_completion_identity,
    verify_github_job_completed, verify_github_run_and_job, verify_job_completed,
    verify_job_message, verify_job_started,
};
use super::{
    PRIVATE_PROOF_NODE, PRIVATE_PROOF_REPOSITORY, PRIVATE_PROOF_SCALE_SET_NAME, PrivateRepoTarget,
    RedactedSecret, ScaleSetError, ScaleSetScope,
};
use crate::github::Credentials;

const RECOVERY_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(60);

/// Validated, secret-free inputs for one bounded single-job Scale Set proof.
#[derive(Debug, Clone)]
pub struct ProofConfig {
    pub run_id: String,
    pub node: String,
    pub scale_set_name: String,
    pub approved_job: ApprovedJob,
    pub image_alias: String,
    pub image_fingerprint: String,
    pub limits: ResourceLimits,
    pub wait_timeout: Duration,
    pub job_timeout: Duration,
    pub teardown_timeout: Duration,
}

/// Secret-free summary returned by the Hub Operation on completion.
#[derive(Debug, Clone, Serialize)]
pub struct ProofOutcome {
    pub run_id: String,
    pub node: String,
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
    pub runner: RunResult,
    pub teardown_verified: bool,
}

struct OwnedResources {
    scale_set_name: String,
    runner_group_id: i64,
    create_scale_set_attempted: bool,
    scale_set_id: Option<i64>,
    session_id: Option<String>,
    generate_jit_attempted: bool,
    runner_name: Option<String>,
    runner_id: Option<i64>,
    order_dispatched: bool,
    technician_cleanup_verified: bool,
}

fn db_job_err(err: impl std::fmt::Display) -> JobError {
    JobError::coded(
        "scaleset.state_error",
        format!("persist Scale Set proof state: {err}"),
    )
}

/// Executes one bounded single-job Scale Set proof inside a Hub Operation.
pub async fn run_proof(
    state: &AppState,
    operation_id: Uuid,
    cfg: ProofConfig,
) -> Result<ProofOutcome, JobError> {
    let api = state.github_api.as_ref();
    let mut owned = OwnedResources {
        scale_set_name: cfg.scale_set_name.clone(),
        runner_group_id: DEFAULT_RUNNER_GROUP_ID,
        create_scale_set_attempted: false,
        scale_set_id: None,
        session_id: None,
        generate_jit_attempted: false,
        runner_name: None,
        runner_id: None,
        order_dispatched: false,
        technician_cleanup_verified: true,
    };

    let setup = prepare_client(api, &cfg.approved_job).await;
    let (client, actions_read_token) = match setup {
        Ok(pair) => pair,
        Err(err) => {
            // No GitHub resources created and no Technician order dispatched.
            let _ = sdb::mark_cleaned(operation_id, Utc::now()).await;
            return Err(err.into_job_error());
        }
    };

    // Protect existing runner resources: refuse if a Scale Set with this name already exists.
    match client
        .find_scale_set_by_name(DEFAULT_RUNNER_GROUP_ID, &cfg.scale_set_name)
        .await
    {
        Ok(Some(_)) => {
            let _ = sdb::mark_cleaned(operation_id, Utc::now()).await;
            return Err(ScaleSetError::ScaleSetExists(format!(
                "Scale Set {} already exists; refusing to hijack or modify it",
                cfg.scale_set_name
            ))
            .into_job_error());
        }
        Ok(None) => {}
        Err(err) => {
            let _ = sdb::mark_cleaned(operation_id, Utc::now()).await;
            return Err(err.into_job_error());
        }
    }

    let outcome = execute_with_owned(
        state,
        operation_id,
        api,
        &client,
        &actions_read_token,
        &cfg,
        &mut owned,
    )
    .await;

    // Unconditional bounded teardown inside `cancel::settling`, cleaning up and verifying absence
    // of ONLY resources owned by this proof run.
    let _ = sdb::set_phase(operation_id, Phase::TearingDown, Utc::now()).await;
    let teardown_res = cancel::settling(tokio::time::timeout(
        cfg.teardown_timeout,
        verified_hub_teardown(&client, &owned),
    ))
    .await;

    let hub_teardown = match teardown_res {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(ScaleSetError::Quarantined(
            "Scale Set session/set teardown timed out".into(),
        )),
    };

    let hub_clean = hub_teardown.is_ok();
    let tech_clean = owned.technician_cleanup_verified;
    let now = Utc::now();

    if hub_clean && tech_clean {
        if let Err(err) = sdb::mark_cleaned(operation_id, now).await {
            tracing::error!(
                run_id = %cfg.run_id,
                %err,
                "failed to mark Scale Set proof cleaned"
            );
            return Err(db_job_err(err));
        }
    } else {
        let mut reasons = Vec::new();
        if let Err(err) = &hub_teardown {
            reasons.push(format!("hub cleanup unverified: {err}"));
        }
        if !tech_clean {
            reasons.push("technician container cleanup unverified or ambiguous".into());
        }
        let reason = reasons.join("; ");
        if let Err(err) =
            sdb::mark_quarantined(operation_id, hub_clean, tech_clean, &reason, now).await
        {
            tracing::error!(run_id = %cfg.run_id, %err, "failed to persist quarantine state");
        }
        return match outcome {
            Ok(_) => Err(ScaleSetError::Quarantined(reason).into_job_error()),
            Err(run_err) => {
                tracing::error!(
                    run_id = %cfg.run_id,
                    scale_set_id = ?owned.scale_set_id,
                    quarantine_reason = %reason,
                    primary_code = %run_err.code(),
                    "Scale Set proof quarantined after execution error"
                );
                Err(run_err)
            }
        };
    }

    match outcome {
        Ok(mut proof) => {
            proof.teardown_verified = true;
            Ok(proof)
        }
        Err(run_err) => Err(run_err),
    }
}

/// Fail-closed Hub restart recovery for a `ci.scaleset_proof` Operation left `running` when the
/// Gateway stopped.
///
/// NEVER replays the proof, NEVER mints a new JIT config, and NEVER resends `ci.scaleset_run`.
/// Reconciles ONLY resources with exact persisted ownership and quarantines single-proof
/// admission across restarts whenever either Hub or Technician cleanup cannot be verified.
pub async fn resume_interrupted_proof(
    state: AppState,
    operation_id: Uuid,
) -> Result<serde_json::Value, JobError> {
    let Some(record) = sdb::get(operation_id).await.map_err(db_job_err)? else {
        return Err(ScaleSetError::Quarantined(
            "interrupted ci.scaleset_proof missing durable ownership record".into(),
        )
        .into_job_error());
    };

    if record.phase == Phase::Cleaned {
        return Err(JobError::coded(
            "scaleset.interrupted_recovered",
            "Gateway restarted after Scale Set proof cleanup was already verified; not replayed",
        ));
    }
    if record.phase == Phase::Quarantined {
        return Err(
            ScaleSetError::Quarantined(record.quarantine_reason.unwrap_or_else(|| {
                "Scale Set proof is quarantined pending cleanup verification".into()
            }))
            .into_job_error(),
        );
    }

    // Technician side: only clean if already verified OR Hub never reached order dispatch.
    let tech_clean = record.technician_cleanup_verified
        || (!record.phase.may_have_dispatched_order() && record.order_id.is_none());

    let durable_target = match resolve_durable_target(&record) {
        Ok(target) => target,
        Err(err) => {
            let reason = format!("durable proof tuple failed target pin validation: {err}");
            sdb::mark_quarantined(operation_id, false, tech_clean, &reason, Utc::now())
                .await
                .map_err(db_job_err)?;
            return Err(ScaleSetError::Quarantined(reason).into_job_error());
        }
    };

    let no_github_side_effects = !record.phase.may_have_created_scale_set()
        && record.scale_set_id.is_none()
        && record.session_id.is_none()
        && record.runner_id.is_none();

    let hub_teardown: Result<(), ScaleSetError> = match (&durable_target, no_github_side_effects) {
        (DurableTarget::PublicOrganization { .. }, true) => Ok(()),
        (DurableTarget::PrivateRepository(target), true) => {
            // Even when interrupted before creating any GitHub resource, validate live private
            // repository identity and visibility on restart.
            verify_private_repo_live_for_recovery(state.github_api.as_ref(), target)
                .await
                .map_err(|err| {
                    ScaleSetError::Quarantined(format!(
                        "Hub restart recovery failed live private repository validation: {err}"
                    ))
                })
        }
        (_, false) => {
            let _ = sdb::set_phase(operation_id, Phase::TearingDown, Utc::now()).await;
            let client_res = match &durable_target {
                DurableTarget::PublicOrganization {
                    organization,
                    installation_id,
                } => {
                    prepare_org_admin_client(
                        state.github_api.as_ref(),
                        organization,
                        *installation_id,
                    )
                    .await
                }
                DurableTarget::PrivateRepository(target) => {
                    prepare_private_repo_admin_client(state.github_api.as_ref(), target).await
                }
            };
            match client_res {
                Ok(client) => {
                    let owned = OwnedResources {
                        scale_set_name: record.scale_set_name.clone(),
                        runner_group_id: record.runner_group_id,
                        create_scale_set_attempted: record.phase.may_have_created_scale_set(),
                        scale_set_id: record.scale_set_id,
                        session_id: record.session_id.clone(),
                        generate_jit_attempted: record.phase.may_have_generated_jit(),
                        runner_name: record.runner_name.clone(),
                        runner_id: record.runner_id,
                        order_dispatched: record.phase.may_have_dispatched_order()
                            || record.order_id.is_some(),
                        technician_cleanup_verified: tech_clean,
                    };
                    match tokio::time::timeout(
                        RECOVERY_TEARDOWN_TIMEOUT,
                        verified_hub_teardown(&client, &owned),
                    )
                    .await
                    {
                        Ok(res) => res,
                        Err(_) => Err(ScaleSetError::Quarantined(
                            "Hub restart recovery teardown timed out".into(),
                        )),
                    }
                }
                Err(err) => Err(ScaleSetError::Quarantined(format!(
                    "Hub restart recovery could not authenticate to GitHub to verify cleanup: {err}"
                ))),
            }
        }
    };

    let hub_clean = hub_teardown.is_ok();
    let now = Utc::now();
    if hub_clean && tech_clean {
        sdb::mark_cleaned(operation_id, now)
            .await
            .map_err(db_job_err)?;
        Err(JobError::coded(
            "scaleset.interrupted_recovered",
            format!(
                "Gateway restarted during Scale Set proof {}; verified cleanup completed with no replay",
                record.run_id
            ),
        ))
    } else {
        let mut reasons = Vec::new();
        if let Err(err) = hub_teardown {
            reasons.push(format!("hub recovery failed: {err}"));
        }
        if !tech_clean {
            reasons.push(format!(
                "Gateway restarted while ci.scaleset_run ({}) was in flight on {}; Technician cleanup unverified",
                record.container_name.as_deref().unwrap_or("unknown"),
                record.node
            ));
        }
        let reason = reasons.join("; ");
        sdb::mark_quarantined(operation_id, hub_clean, tech_clean, &reason, now)
            .await
            .map_err(db_job_err)?;
        Err(ScaleSetError::Quarantined(reason).into_job_error())
    }
}

enum DurableTarget {
    PublicOrganization {
        organization: String,
        installation_id: i64,
    },
    PrivateRepository(PrivateRepoTarget),
}

fn resolve_durable_target(record: &sdb::ProofRecord) -> Result<DurableTarget, ScaleSetError> {
    if record.runner_group_id != DEFAULT_RUNNER_GROUP_ID {
        return Err(ScaleSetError::NotAuthorized(format!(
            "durable runner_group_id {} does not match approved {DEFAULT_RUNNER_GROUP_ID}",
            record.runner_group_id
        )));
    }
    if record
        .repository
        .eq_ignore_ascii_case(PRIVATE_PROOF_REPOSITORY)
    {
        if record.node != PRIVATE_PROOF_NODE {
            return Err(ScaleSetError::NotAuthorized(format!(
                "durable private proof node {:?} does not match pinned {PRIVATE_PROOF_NODE:?}",
                record.node
            )));
        }
        if record.scale_set_name != PRIVATE_PROOF_SCALE_SET_NAME {
            return Err(ScaleSetError::NotAuthorized(format!(
                "durable private proof scale_set_name {:?} does not match pinned {PRIVATE_PROOF_SCALE_SET_NAME:?}",
                record.scale_set_name
            )));
        }
        let target = PrivateRepoTarget::try_pinned(
            &record.organization,
            record.installation_id,
            &record.repository,
            record.repository_id,
        )?;
        return Ok(DurableTarget::PrivateRepository(target));
    }
    if record.repository.eq_ignore_ascii_case(APPROVED_REPOSITORY)
        && record
            .organization
            .eq_ignore_ascii_case(APPROVED_ORGANIZATION)
        && record.installation_id == APPROVED_INSTALLATION_ID
        && record.repository_id == APPROVED_REPOSITORY_ID
    {
        return Ok(DurableTarget::PublicOrganization {
            organization: record.organization.clone(),
            installation_id: record.installation_id,
        });
    }
    Err(ScaleSetError::NotAuthorized(format!(
        "durable repository {} ({}) is not an approved Scale Set proof target",
        record.repository, record.repository_id
    )))
}

async fn prepare_client(
    api: &str,
    approved_job: &ApprovedJob,
) -> Result<(ScaleSetClient, RedactedSecret), ScaleSetError> {
    let credentials = Credentials::stored()
        .await
        .map_err(|_| ScaleSetError::AppMissing)?;
    match approved_job.scope {
        ScaleSetScope::PublicOrganization => {
            let installation = verify_org_installation(
                api,
                &credentials,
                &approved_job.organization,
                approved_job.installation_id,
            )
            .await?;
            let org_runner_token =
                mint_org_runner_token(api, &credentials, installation.id).await?;
            let actions_read_token = mint_repo_actions_read_token(
                api,
                &credentials,
                installation.id,
                &approved_job.repository_name,
            )
            .await?;
            let admin_auth =
                exchange_actions_admin_token(api, &installation.organization, &org_runner_token)
                    .await?;
            Ok((
                ScaleSetClient::new(api.to_owned(), admin_auth),
                actions_read_token,
            ))
        }
        ScaleSetScope::PrivateRepository => {
            let target = PrivateRepoTarget::try_pinned(
                &approved_job.organization,
                approved_job.installation_id,
                &approved_job.repository_full_name(),
                approved_job.repository_id,
            )?;
            verify_repo_installation(
                api,
                &credentials,
                &target,
                RepoInstallationPurpose::ProofRun,
            )
            .await?;
            let repo_admin_token =
                mint_private_repo_admin_token(api, &credentials, &target).await?;
            verify_live_private_repository(api, &repo_admin_token, &target).await?;
            let actions_read_token =
                mint_private_repo_actions_read_token(api, &credentials, &target).await?;
            let admin_auth =
                exchange_repo_actions_admin_token(api, &target, &repo_admin_token).await?;
            Ok((
                ScaleSetClient::new(api.to_owned(), admin_auth),
                actions_read_token,
            ))
        }
    }
}

async fn prepare_org_admin_client(
    api: &str,
    organization: &str,
    installation_id: i64,
) -> Result<ScaleSetClient, ScaleSetError> {
    let credentials = Credentials::stored()
        .await
        .map_err(|_| ScaleSetError::AppMissing)?;
    let installation =
        verify_org_installation(api, &credentials, organization, installation_id).await?;
    let org_runner_token = mint_org_runner_token(api, &credentials, installation.id).await?;
    let admin_auth =
        exchange_actions_admin_token(api, &installation.organization, &org_runner_token).await?;
    Ok(ScaleSetClient::new(api.to_owned(), admin_auth))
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

async fn execute_with_owned(
    state: &AppState,
    operation_id: Uuid,
    api: &str,
    client: &ScaleSetClient,
    actions_read_token: &RedactedSecret,
    cfg: &ProofConfig,
    owned: &mut OwnedResources,
) -> Result<ProofOutcome, JobError> {
    // 1. Persist intent BEFORE creating the Scale Set, then persist the returned ID immediately.
    sdb::set_phase(operation_id, Phase::CreatingScaleSet, Utc::now())
        .await
        .map_err(db_job_err)?;
    owned.create_scale_set_attempted = true;

    let scale_set = match client
        .create_scale_set(&cfg.scale_set_name, DEFAULT_RUNNER_GROUP_ID)
        .await
    {
        Ok(ss) => ss,
        Err(ScaleSetError::ScaleSetExists(msg)) => {
            // Definitively rejected with 409 Conflict: a foreign Scale Set already owns this name,
            // so we created nothing and must NOT touch it during teardown.
            owned.create_scale_set_attempted = false;
            return Err(ScaleSetError::ScaleSetExists(msg).into_job_error());
        }
        Err(err) => return Err(err.into_job_error()),
    };
    owned.scale_set_id = Some(scale_set.id);
    sdb::record_scale_set_id(operation_id, scale_set.id, Utc::now())
        .await
        .map_err(db_job_err)?;

    // 2. Persist intent BEFORE creating the session, then persist returned session_id immediately.
    sdb::set_phase(operation_id, Phase::CreatingSession, Utc::now())
        .await
        .map_err(db_job_err)?;
    let owner_name = format!("orbit-gateway-{}", cfg.run_id);
    let mut session = client
        .create_session(scale_set.id, &owner_name)
        .await
        .map_err(ScaleSetError::into_job_error)?;
    owned.session_id = Some(session.session_id.clone());
    sdb::record_session_id(operation_id, &session.session_id, Utc::now())
        .await
        .map_err(db_job_err)?;

    let mut last_message_id: i64 = 0;
    let mut seen_message_ids: HashSet<i64> = HashSet::new();
    let wait_deadline = Instant::now() + cfg.wait_timeout;

    // 3. Wait bounded for the exact approved synthetic job.
    let (queue_identity, acquisition, pending_ack_message_id) = wait_for_approved_job(
        client,
        scale_set.id,
        &mut session,
        &cfg.approved_job,
        &mut last_message_id,
        &mut seen_message_ids,
        wait_deadline,
    )
    .await?;

    // 4. Double-check against GitHub's REST API before acquiring or minting any JIT config.
    let verified_job = verify_github_run_and_job(api, actions_read_token, &cfg.approved_job)
        .await
        .map_err(ScaleSetError::into_job_error)?;

    // For private scope, re-verify live private repository identity and visibility right before
    // acquiring the job or generating any JIT config.
    if cfg.approved_job.scope == ScaleSetScope::PrivateRepository {
        let target = PrivateRepoTarget::try_pinned(
            &cfg.approved_job.organization,
            cfg.approved_job.installation_id,
            &cfg.approved_job.repository_full_name(),
            cfg.approved_job.repository_id,
        )
        .map_err(ScaleSetError::into_job_error)?;
        verify_live_private_repository(api, actions_read_token, &target)
            .await
            .map_err(ScaleSetError::into_job_error)?;
    }

    // 5. Persist intent BEFORE acquiring a positive-ID `JobAvailable` (using session's
    //    messageQueueAccessToken), then acknowledge the processed message (`listener.go:169-180`).
    //    Direct `JobAssigned` (including private `0 + UUID`) never calls `acquirejobs` and leaves
    //    nullable `ci_scaleset_proofs.runner_request_id` as `NULL`.
    if let AcquisitionMode::Acquire(runner_request_id) = acquisition {
        sdb::record_acquiring_job(operation_id, runner_request_id, Utc::now())
            .await
            .map_err(db_job_err)?;
        client
            .acquire_job(scale_set.id, &mut session, runner_request_id)
            .await
            .map_err(ScaleSetError::into_job_error)?;
    }
    client
        .delete_message(scale_set.id, &mut session, pending_ack_message_id)
        .await
        .map_err(ScaleSetError::into_job_error)?;

    // 6. Persist deterministic runner_name & container_name BEFORE generating the one-use JIT
    //    config.
    let short_id = &Uuid::new_v4().simple().to_string()[..12];
    let runner_name = format!("orbit-ci-runner-{short_id}");
    let container_name = format!("orbit-ci-{short_id}");
    sdb::record_generating_jit(operation_id, &runner_name, &container_name, Utc::now())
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

    let run_request = RunRequest {
        run_id: cfg.run_id.clone(),
        container_name: container_name.clone(),
        runner_name: generated.runner.name.clone(),
        image_alias: cfg.image_alias.clone(),
        image_fingerprint: cfg.image_fingerprint.clone(),
        jit_config: generated.jit_config,
        limits: cfg.limits,
        timeout_seconds: cfg.job_timeout.as_secs(),
        cleanup_timeout_seconds: cfg.teardown_timeout.as_secs(),
    };
    run_request
        .validate()
        .map_err(|msg| JobError::coded("ci.scaleset_input_invalid", msg))?;

    let mut order_params = ZeroizingValue(
        serde_json::to_value(&run_request)
            .map_err(|err| JobError::from(format!("encode ci.scaleset_run: {err}")))?,
    );
    drop(run_request);

    // 7. Persist returned runner_id and deterministic order_id BEFORE dispatching `ci.scaleset_run`.
    let order_id = operations::step_order_id(action::CI_SCALESET_RUN, "run");
    sdb::record_dispatching_order(operation_id, generated.runner.id, &order_id, Utc::now())
        .await
        .map_err(db_job_err)?;
    owned.order_dispatched = true;
    owned.technician_cleanup_verified = false;

    let raw_params = std::mem::take(&mut order_params.0);
    drop(order_params);

    // Receive the complete ActionResult receipt so verified-cleanup evidence bound to this exact
    // assignment survives execution failures/cancellations without ever inferring absence from
    // error codes alone. Transport errors, timeouts, or lost replies return `Err` and leave
    // `owned.technician_cleanup_verified == false` (quarantined).
    let receipt = operations::send_order_receipt(
        state,
        &cfg.node,
        action::CI_SCALESET_RUN,
        raw_params,
        order_id,
    )
    .await?;

    if !receipt.ok {
        let verified_cleanup = serde_json::from_value::<CleanupEvidence>(receipt.output.clone())
            .ok()
            .is_some_and(|evidence| {
                evidence.matches_assignment(
                    &cfg.run_id,
                    &container_name,
                    &generated.runner.name,
                    &cfg.image_alias,
                    &cfg.image_fingerprint,
                )
            });
        if verified_cleanup
            && sdb::mark_technician_cleanup_verified(operation_id, None, Utc::now())
                .await
                .is_ok()
        {
            owned.technician_cleanup_verified = true;
        }
        return Err(match receipt.into_result() {
            Err(err) => err,
            Ok(_) => JobError::coded(
                "ci.scaleset_receipt_invalid",
                "Technician returned a malformed ci.scaleset_run failure receipt",
            ),
        });
    }

    let runner_result: RunResult = serde_json::from_value(receipt.output).map_err(|_| {
        JobError::coded(
            "ci.scaleset_receipt_invalid",
            "Technician returned an invalid ci.scaleset_run receipt",
        )
    })?;

    let assignment_matches = runner_result.run_id == cfg.run_id
        && runner_result.container_name == container_name
        && runner_result.runner_name == generated.runner.name
        && runner_result.image_alias == cfg.image_alias
        && runner_result.image_fingerprint == cfg.image_fingerprint;
    if !assignment_matches {
        return Err(JobError::coded(
            "ci.scaleset_receipt_invalid",
            "Technician ci.scaleset_run receipt did not match the dispatched assignment",
        ));
    }

    if runner_result.cleanup_verified {
        sdb::mark_technician_cleanup_verified(
            operation_id,
            Some(Phase::WaitingCompletion),
            Utc::now(),
        )
        .await
        .map_err(db_job_err)?;
        owned.technician_cleanup_verified = true;
    } else {
        return Err(JobError::coded(
            "ci.runner_cleanup_failed",
            "Technician did not verify disposable CI container cleanup",
        ));
    }

    if runner_result.exit_code != 0 {
        return Err(JobError::coded(
            "ci.runner_nonzero_exit",
            format!(
                "disposable CI runner exited with code {} (cleanup_verified={})",
                runner_result.exit_code, runner_result.cleanup_verified
            ),
        ));
    }

    // 8. Require a matching authoritative `JobCompleted` with `"succeeded"` conclusion on the
    //    Scale Set session (inspecting the full batch before claiming success), and for private
    //    scope also confirm authoritative completion via GitHub's REST API. Runner exit 0 alone
    //    NEVER certifies GitHub job success.
    let completion_deadline = Instant::now() + cfg.teardown_timeout.min(Duration::from_secs(30));
    let job_result = observe_job_completion(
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

    if cfg.approved_job.scope == ScaleSetScope::PrivateRepository {
        verify_github_job_completed(
            api,
            actions_read_token,
            &cfg.approved_job,
            verified_job.job_id,
            generated.runner.id,
            &generated.runner.name,
            completion_deadline,
        )
        .await
        .map_err(ScaleSetError::into_job_error)?;
    }

    Ok(ProofOutcome {
        run_id: cfg.run_id.clone(),
        node: cfg.node.clone(),
        scale_set_id: scale_set.id,
        scale_set_name: scale_set.name,
        session_id: session.session_id,
        runner_request_id: queue_identity.positive_request_id(),
        queue_job_id: queue_identity.queue_job_id_string(),
        job_id: verified_job.job_id,
        job_name: verified_job.job_name,
        runner_id: generated.runner.id,
        runner_name: generated.runner.name,
        job_result,
        runner: runner_result,
        teardown_verified: false,
    })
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
    identity: QueueJobIdentity,
    acquisition: AcquisitionMode,
}

/// Long-polls the session queue (with `X-ScaleSetMaxCapacity: 1`) until the exact approved
/// synthetic job arrives, or fails closed on timeout, cancellation, mismatch, or unexpected extra
/// work. Inspects the full batch before returning and does NOT delete the matching message until
/// the caller has verified & acquired it.
async fn wait_for_approved_job(
    client: &ScaleSetClient,
    scale_set_id: i64,
    session: &mut ScaleSetSession,
    approved: &ApprovedJob,
    last_message_id: &mut i64,
    seen_message_ids: &mut HashSet<i64>,
    deadline: Instant,
) -> Result<(QueueJobIdentity, AcquisitionMode, i64), JobError> {
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(ScaleSetError::WaitTimeout.into_job_error());
        };
        if remaining.is_zero() {
            return Err(ScaleSetError::WaitTimeout.into_job_error());
        }
        let message = cancel::wait(async {
            match tokio::time::timeout(
                remaining,
                client.get_message(scale_set_id, session, *last_message_id, 1, remaining),
            )
            .await
            {
                Ok(res) => res.map_err(ScaleSetError::into_job_error),
                Err(_) => Err(ScaleSetError::WaitTimeout.into_job_error()),
            }
        })
        .await?;

        let Some(message) = message else {
            continue;
        };
        *last_message_id = (*last_message_id).max(message.message_id);

        if !seen_message_ids.insert(message.message_id) {
            client
                .delete_message(scale_set_id, session, message.message_id)
                .await
                .map_err(ScaleSetError::into_job_error)?;
            continue;
        }

        let mut matched: Option<MatchedQueueJob> = None;
        for job_msg in &message.jobs {
            match job_msg {
                JobMessage::Available(base) => {
                    select_or_reject(approved, base, IncomingJobKind::Available, &mut matched)?;
                }
                JobMessage::Assigned(base) => {
                    select_or_reject(approved, base, IncomingJobKind::Assigned, &mut matched)?;
                }
                JobMessage::Started(base) => {
                    if approved.scope == ScaleSetScope::PrivateRepository
                        || matched.as_ref().is_some_and(|m| {
                            m.identity.positive_request_id() != Some(base.runner_request_id)
                        })
                    {
                        return Err(ScaleSetError::UnexpectedJob(format!(
                            "unexpected JobStarted arrived before runner dispatch (messageType=JobStarted, runnerRequestId={}, jobId={})",
                            runner_request_id_category(base.runner_request_id),
                            queue_job_id_category(&base.job_id),
                        ))
                        .into_job_error());
                    }
                }
                JobMessage::Completed(base) => {
                    if approved.scope == ScaleSetScope::PrivateRepository {
                        return Err(ScaleSetError::UnexpectedJob(format!(
                            "unexpected JobCompleted arrived before runner dispatch (messageType=JobCompleted, runnerRequestId={}, jobId={})",
                            runner_request_id_category(base.runner_request_id),
                            queue_job_id_category(&base.job_id),
                        ))
                        .into_job_error());
                    }
                }
                JobMessage::Unknown(_) => {
                    if approved.scope == ScaleSetScope::PrivateRepository {
                        return Err(ScaleSetError::UpstreamUnavailable(
                            "unexpected Scale Set job message type before dispatch (messageType=unknown)"
                                .into(),
                        )
                        .into_job_error());
                    }
                }
            }
        }
        if let Some(found) = matched {
            return Ok((found.identity, found.acquisition, message.message_id));
        }

        // Empty or non-actionable message: acknowledge and keep waiting.
        client
            .delete_message(scale_set_id, session, message.message_id)
            .await
            .map_err(ScaleSetError::into_job_error)?;
    }
}

fn select_or_reject(
    approved: &ApprovedJob,
    base: &JobMessageBase,
    kind: IncomingJobKind,
    matched: &mut Option<MatchedQueueJob>,
) -> Result<(), JobError> {
    let incoming_identity =
        verify_job_message(approved, base).map_err(ScaleSetError::into_job_error)?;
    let incoming_acquisition = match (kind, &incoming_identity) {
        (
            IncomingJobKind::Available,
            QueueJobIdentity::RequestId {
                runner_request_id, ..
            },
        ) => AcquisitionMode::Acquire(*runner_request_id),
        (IncomingJobKind::Available, QueueJobIdentity::DirectAssignedUuid(_)) => {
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
                QueueJobIdentity::RequestId {
                    runner_request_id: existing_id,
                    queue_job_id: existing_qid,
                },
                QueueJobIdentity::RequestId {
                    runner_request_id: incoming_id,
                    queue_job_id: incoming_qid,
                },
            ) if *existing_id == incoming_id => {
                if let (Some(existing_s), Some(incoming_s)) =
                    (existing_qid.as_deref(), incoming_qid.as_deref())
                    && existing_s != incoming_s
                {
                    return Err(ScaleSetError::CorrelationMismatch(
                        "duplicate job delivery for positive runnerRequestId had conflicting jobId (runnerRequestId=positive)"
                            .into(),
                    )
                    .into_job_error());
                }
                if existing_qid.is_none() {
                    *existing_qid = incoming_qid;
                }
                if incoming_acquisition == AcquisitionMode::DirectAssigned {
                    existing.acquisition = AcquisitionMode::DirectAssigned;
                }
                Ok(())
            }
            (
                QueueJobIdentity::RequestId { .. },
                QueueJobIdentity::RequestId { .. },
            ) => Err(ScaleSetError::UnexpectedJob(
                "Max-1 Scale Set received multiple distinct jobs (runnerRequestId=positive)"
                    .into(),
            )
            .into_job_error()),
            (
                QueueJobIdentity::DirectAssignedUuid(existing_uuid),
                QueueJobIdentity::DirectAssignedUuid(incoming_uuid),
            ) if *existing_uuid == incoming_uuid => {
                existing.acquisition = AcquisitionMode::DirectAssigned;
                Ok(())
            }
            (
                QueueJobIdentity::DirectAssignedUuid(_),
                QueueJobIdentity::DirectAssignedUuid(_),
            ) => Err(ScaleSetError::UnexpectedJob(
                "Max-1 Scale Set received multiple distinct direct JobAssigned jobs (messageType=JobAssigned, runnerRequestId=zero, jobId=valid_uuid)"
                    .into(),
            )
            .into_job_error()),
            (
                QueueJobIdentity::RequestId { queue_job_id, .. },
                QueueJobIdentity::DirectAssignedUuid(uuid),
            ) => mixed_identity_error(queue_job_id.as_deref(), uuid),
            (
                QueueJobIdentity::DirectAssignedUuid(uuid),
                QueueJobIdentity::RequestId { queue_job_id, .. },
            ) => mixed_identity_error(queue_job_id.as_deref(), *uuid),
        },
    }
}

fn mixed_identity_error(queue_job_id: Option<&str>, uuid: Uuid) -> Result<(), JobError> {
    let same_uuid = queue_job_id
        .and_then(parse_non_nil_queue_uuid)
        .is_some_and(|existing_u| existing_u == uuid);
    if same_uuid {
        Err(ScaleSetError::CorrelationMismatch(
            "conflicting Scale Set job identity modes in same batch (positive vs zero_uuid)".into(),
        )
        .into_job_error())
    } else {
        Err(ScaleSetError::UnexpectedJob(
            "Max-1 Scale Set received multiple distinct jobs with mixed identity modes (positive vs zero_uuid)"
                .into(),
        )
        .into_job_error())
    }
}

/// Observes an authoritative `JobCompleted` for our single dispatched [`QueueJobIdentity`],
/// inspecting EVERY entry in each message batch before claiming success, deduplicating verified
/// redeliveries for that identity, and failing closed on missing completion, missing or
/// non-`"succeeded"` conclusion, identity mismatch, switched identity mode, unrelated zeros,
/// upstream error, or any foreign job.
#[expect(
    clippy::too_many_arguments,
    reason = "completion verification binds session cursor, approved job tuple, queue job identity, and dispatched runner identity"
)]
async fn observe_job_completion(
    client: &ScaleSetClient,
    scale_set_id: i64,
    session: &mut ScaleSetSession,
    approved: &ApprovedJob,
    dispatched: &QueueJobIdentity,
    expected_runner_id: i64,
    expected_runner_name: &str,
    last_message_id: &mut i64,
    seen_message_ids: &mut HashSet<i64>,
    deadline: Instant,
) -> Result<String, JobError> {
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(ScaleSetError::CompletionUnverified(
                "timed out waiting for authoritative GitHub JobCompleted after runner exit 0"
                    .into(),
            )
            .into_job_error());
        };
        if remaining.is_zero() {
            return Err(ScaleSetError::CompletionUnverified(
                "timed out waiting for authoritative GitHub JobCompleted after runner exit 0"
                    .into(),
            )
            .into_job_error());
        }
        let message = cancel::wait(async {
            match tokio::time::timeout(
                remaining,
                client.get_message(scale_set_id, session, *last_message_id, 1, remaining),
            )
            .await
            {
                Ok(res) => res.map_err(ScaleSetError::into_job_error),
                Err(_) => Err(ScaleSetError::CompletionUnverified(
                    "timed out waiting for authoritative GitHub JobCompleted after runner exit 0"
                        .into(),
                )
                .into_job_error()),
            }
        })
        .await?;

        let Some(message) = message else {
            continue;
        };
        *last_message_id = (*last_message_id).max(message.message_id);
        if !seen_message_ids.insert(message.message_id) {
            let _ = client
                .delete_message(scale_set_id, session, message.message_id)
                .await;
            continue;
        }

        // Check the ENTIRE batch before claiming success or acknowledging the message.
        let mut completed_result: Option<String> = None;
        for job_msg in &message.jobs {
            match job_msg {
                JobMessage::Completed(base) => {
                    match classify_completion_identity(dispatched, base) {
                        CompletionIdentityMatch::SameJob => {
                            let result = verify_job_completed(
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
                    match classify_completion_identity(dispatched, base) {
                        CompletionIdentityMatch::SameJob => {
                            // Deduplicated redelivery of the already-dispatched request: verify
                            // identity still matches (also rejecting zero JobAvailable) and never
                            // re-acquire or re-dispatch.
                            let redelivered = verify_job_message(approved, base)
                                .map_err(ScaleSetError::into_job_error)?;
                            match (dispatched, &redelivered) {
                                (
                                    QueueJobIdentity::DirectAssignedUuid(expected_u),
                                    QueueJobIdentity::DirectAssignedUuid(incoming_u),
                                ) if expected_u == incoming_u => {}
                                (
                                    QueueJobIdentity::RequestId {
                                        runner_request_id: expected_id,
                                        queue_job_id: expected_qid,
                                    },
                                    QueueJobIdentity::RequestId {
                                        runner_request_id: incoming_id,
                                        queue_job_id: incoming_qid,
                                    },
                                ) if expected_id == incoming_id => {
                                    if let (Some(exp), Some(inc)) =
                                        (expected_qid.as_deref(), incoming_qid.as_deref())
                                        && exp != inc
                                    {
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
                JobMessage::Started(base) => match classify_completion_identity(dispatched, base) {
                    CompletionIdentityMatch::SameJob => {
                        verify_job_started(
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
                },
                JobMessage::Unknown(_) => {
                    if approved.scope == ScaleSetScope::PrivateRepository {
                        return Err(ScaleSetError::UpstreamUnavailable(
                            "unexpected Scale Set job message type while observing completion (messageType=unknown)"
                                .into(),
                        )
                        .into_job_error());
                    }
                }
            }
        }

        let _ = client
            .delete_message(scale_set_id, session, message.message_id)
            .await;

        if let Some(result) = completed_result {
            return Ok(result);
        }
    }
}

/// Verifies ownership and cleans up ONLY resources created by this proof run, confirming absence
/// of both the ephemeral runner (including on success) and Scale Set on GitHub. Fails closed
/// (never deletes foreign or unverifiable resources) on any mismatch or ownership lookup error.
async fn verified_hub_teardown(
    client: &ScaleSetClient,
    owned: &OwnedResources,
) -> Result<(), ScaleSetError> {
    // Ambiguous create_scale_set (intent persisted before POST, no returned ID): verify absent;
    // NEVER delete a Scale Set whose ID we did not persist as ours.
    let Some(scale_set_id) = owned.scale_set_id else {
        if !owned.create_scale_set_attempted {
            return Ok(());
        }
        return match client
            .find_scale_set_by_name(owned.runner_group_id, &owned.scale_set_name)
            .await?
        {
            None => Ok(()),
            Some(found) => Err(ScaleSetError::Quarantined(format!(
                "ambiguous Scale Set {} (id {}) exists after interrupted create without confirmed ownership; refusing to delete",
                found.name, found.id
            ))),
        };
    };

    let mut first_error: Option<ScaleSetError> = None;

    // Verify the target Scale Set still matches our exact persisted name and runner group before
    // deleting session or Scale Set. If ownership cannot be verified, refuse to delete anything.
    let scale_set_present = match client.get_scale_set_by_id(scale_set_id).await {
        Ok(None) => false,
        Ok(Some(ss)) => {
            if ss.id != scale_set_id
                || ss.name != owned.scale_set_name
                || ss.runner_group_id != owned.runner_group_id
            {
                return Err(ScaleSetError::Quarantined(format!(
                    "Scale Set id {scale_set_id} belongs to {:?} (group {}), expected {:?} (group {}); refusing to delete foreign resource",
                    ss.name, ss.runner_group_id, owned.scale_set_name, owned.runner_group_id
                )));
            }
            true
        }
        Err(err) => {
            return Err(err);
        }
    };

    // 1. Delete owned session if the owned Scale Set is present.
    if scale_set_present
        && let Some(session_id) = owned.session_id.as_deref()
        && let Err(err) = client.delete_session(scale_set_id, session_id).await
    {
        tracing::warn!(
            scale_set_id,
            session_id,
            code = err.code(),
            "failed to delete Scale Set session"
        );
        first_error.get_or_insert(err);
    }

    // 2. Always verify owned ephemeral runner absence (including after job success), removing it
    //    ONLY after verifying exact ID, name, and scale_set_id ownership.
    if let Some(runner_id) = owned.runner_id {
        if let Err(err) = verify_and_remove_runner_by_id(
            client,
            scale_set_id,
            runner_id,
            owned.runner_name.as_deref(),
        )
        .await
        {
            tracing::warn!(
                runner_id,
                code = err.code(),
                "owned ephemeral runner verification/removal failed"
            );
            first_error.get_or_insert(err);
        }
    } else if owned.generate_jit_attempted {
        if let Some(runner_name) = owned.runner_name.as_deref() {
            if let Err(err) =
                verify_and_remove_runner_by_name(client, scale_set_id, runner_name).await
            {
                tracing::warn!(
                    runner_name,
                    code = err.code(),
                    "interrupted ephemeral runner verification/removal failed"
                );
                first_error.get_or_insert(err);
            }
        } else {
            first_error.get_or_insert_with(|| {
                ScaleSetError::Quarantined(
                    "interrupted JIT generation missing persisted runner_name; cannot verify runner absence"
                        .into(),
                )
            });
        }
    }

    // 3. Delete owned Scale Set and verify it reads back absent.
    if scale_set_present {
        if let Err(err) = client.delete_scale_set(scale_set_id).await {
            tracing::warn!(
                scale_set_id,
                code = err.code(),
                "failed to delete Scale Set"
            );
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
        Some(err) => Err(err),
        None => Ok(()),
    }
}

pub(super) async fn verify_and_remove_runner_by_id(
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
    client.remove_runner(runner_id).await?;
    if client.get_runner(runner_id).await?.is_some() {
        return Err(ScaleSetError::Quarantined(format!(
            "owned runner {runner_id} still exists after removal"
        )));
    }
    Ok(())
}

pub(super) async fn verify_and_remove_runner_by_name(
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
    client.remove_runner(runner.id).await?;
    if client.get_runner(runner.id).await?.is_some() {
        return Err(ScaleSetError::Quarantined(format!(
            "owned runner {} still exists after removal",
            runner.id
        )));
    }
    Ok(())
}

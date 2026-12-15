//! Hub-side bounded single-job Scale Set proof orchestrator.
//!
//! Enforces:
//! - Hub-only GitHub App auth & restricted org runner token minting (`auth.rs`)
//! - One unique Scale Set (`maxCapacity = 1`, `disableUpdate = true`), refusing existing names
//! - Fail-closed correlation against both Scale Set messages and GitHub REST API (`correlate.rs`)
//! - Deduplication of duplicate job messages and refusal of any second/foreign job
//! - Sealed one-use `ci.scaleset_run` order dispatch via `orbit_gateway_core::operations::send_order`
//! - Bounded waits, Orbit cancellation handling (`cancel::wait`), and unconditional settling
//!   teardown (`cancel::settling`) of the session, failed ephemeral runner (if owned), and created
//!   Scale Set only.

use std::collections::HashSet;
use std::time::Duration;

use orbit_gateway_core::AppState;
use orbit_gateway_core::operations::{self, JobError, cancel};
use orbit_proto::action;
use orbit_proto::scaleset::{ResourceLimits, RunRequest, RunResult};
use serde::Serialize;
use tokio::time::Instant;
use uuid::Uuid;

use super::auth::{
    exchange_actions_admin_token, mint_org_runner_token, mint_repo_actions_read_token,
    verify_org_installation,
};
use super::client::{
    DEFAULT_RUNNER_GROUP_ID, JobMessage, JobMessageBase, ScaleSetClient, ScaleSetSession,
    remove_org_runner,
};
use super::correlate::{ApprovedJob, verify_github_run_and_job, verify_job_message};
use super::{RedactedSecret, ScaleSetError};
use crate::github::Credentials;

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
    pub runner_request_id: i64,
    pub job_id: i64,
    pub job_name: String,
    pub runner_id: i64,
    pub runner_name: String,
    pub job_result: Option<String>,
    pub runner: RunResult,
    pub teardown_verified: bool,
}

struct OwnedResources {
    scale_set_id: Option<i64>,
    session_id: Option<String>,
    runner_id: Option<i64>,
    job_completed: bool,
}

/// Executes one bounded single-job Scale Set proof inside a Hub Operation.
pub async fn run_proof(state: &AppState, cfg: ProofConfig) -> Result<ProofOutcome, JobError> {
    let api = state.github_api.as_ref();
    let credentials = Credentials::stored()
        .await
        .map_err(|_| ScaleSetError::AppMissing.into_job_error())?;

    let installation = verify_org_installation(
        api,
        &credentials,
        &cfg.approved_job.organization,
        cfg.approved_job.installation_id,
    )
    .await
    .map_err(ScaleSetError::into_job_error)?;

    let org_runner_token = mint_org_runner_token(api, &credentials, installation.id)
        .await
        .map_err(ScaleSetError::into_job_error)?;
    let actions_read_token = mint_repo_actions_read_token(
        api,
        &credentials,
        installation.id,
        &cfg.approved_job.repository_name,
    )
    .await
    .map_err(ScaleSetError::into_job_error)?;
    let admin_auth =
        exchange_actions_admin_token(api, &installation.organization, &org_runner_token)
            .await
            .map_err(ScaleSetError::into_job_error)?;
    let client = ScaleSetClient::new(api.to_owned(), admin_auth);

    // Protect existing runner resources: refuse if a Scale Set with this name already exists.
    if client
        .find_scale_set_by_name(&cfg.scale_set_name)
        .await
        .map_err(ScaleSetError::into_job_error)?
        .is_some()
    {
        return Err(ScaleSetError::ScaleSetExists(format!(
            "Scale Set {} already exists; refusing to hijack or modify it",
            cfg.scale_set_name
        ))
        .into_job_error());
    }

    let mut owned = OwnedResources {
        scale_set_id: None,
        session_id: None,
        runner_id: None,
        job_completed: false,
    };

    let outcome =
        execute_with_owned(state, api, &client, &actions_read_token, &cfg, &mut owned).await;

    // Unconditional bounded teardown inside `cancel::settling`, cleaning up ONLY resources created
    // by this proof run.
    let teardown_res = cancel::settling(tokio::time::timeout(
        cfg.teardown_timeout,
        teardown(
            api,
            &installation.organization,
            &org_runner_token,
            &client,
            &owned,
        ),
    ))
    .await;

    let teardown_ok = match teardown_res {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(err.into_job_error()),
        Err(_) => Err(JobError::coded(
            "scaleset.teardown_timeout",
            "Scale Set session/set teardown timed out",
        )),
    };

    match (outcome, teardown_ok) {
        (Ok(mut proof), Ok(())) => {
            proof.teardown_verified = true;
            Ok(proof)
        }
        (Ok(_), Err(teardown_err)) => Err(teardown_err),
        (Err(run_err), Ok(())) => Err(run_err),
        (Err(run_err), Err(teardown_err)) => {
            tracing::error!(
                run_id = %cfg.run_id,
                scale_set_id = ?owned.scale_set_id,
                teardown_code = %teardown_err.code(),
                "Scale Set teardown failed after proof error"
            );
            Err(run_err)
        }
    }
}

async fn execute_with_owned(
    state: &AppState,
    api: &str,
    client: &ScaleSetClient,
    actions_read_token: &RedactedSecret,
    cfg: &ProofConfig,
    owned: &mut OwnedResources,
) -> Result<ProofOutcome, JobError> {
    let scale_set = client
        .create_scale_set(&cfg.scale_set_name, DEFAULT_RUNNER_GROUP_ID)
        .await
        .map_err(ScaleSetError::into_job_error)?;
    owned.scale_set_id = Some(scale_set.id);

    let owner_name = format!("orbit-gateway-{}", cfg.run_id);
    let session = client
        .create_session(&scale_set, &owner_name)
        .await
        .map_err(ScaleSetError::into_job_error)?;
    owned.session_id = Some(session.session_id.clone());

    let mut last_message_id: i64 = 0;
    let mut seen_message_ids: HashSet<i64> = HashSet::new();
    let wait_deadline = Instant::now() + cfg.wait_timeout;

    // Wait bounded for the exact approved synthetic job.
    let (runner_request_id, needs_acquire) = wait_for_approved_job(
        client,
        &session,
        &cfg.approved_job,
        &mut last_message_id,
        &mut seen_message_ids,
        wait_deadline,
    )
    .await?;

    // Double-check against GitHub's REST API before acquiring or minting any JIT config.
    let verified_job = verify_github_run_and_job(api, actions_read_token, &cfg.approved_job)
        .await
        .map_err(ScaleSetError::into_job_error)?;

    if needs_acquire {
        client
            .acquire_job(scale_set.id, runner_request_id)
            .await
            .map_err(ScaleSetError::into_job_error)?;
    }

    let short_id = &Uuid::new_v4().simple().to_string()[..12];
    let runner_name = format!("orbit-ci-runner-{short_id}");
    let container_name = format!("orbit-ci-{short_id}");

    let generated = client
        .generate_jit_config(scale_set.id, &runner_name)
        .await
        .map_err(ScaleSetError::into_job_error)?;
    owned.runner_id = Some(generated.runner.id);

    let run_request = RunRequest {
        run_id: cfg.run_id.clone(),
        container_name,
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

    let order_params = serde_json::to_value(&run_request)
        .map_err(|err| JobError::from(format!("encode ci.scaleset_run: {err}")))?;
    drop(run_request);

    let order_id = operations::step_order_id(action::CI_SCALESET_RUN, "run");
    let receipt_value = operations::send_order(
        state,
        &cfg.node,
        action::CI_SCALESET_RUN,
        order_params,
        order_id,
    )
    .await?;
    let runner_result: RunResult = serde_json::from_value(receipt_value).map_err(|_| {
        JobError::coded(
            "ci.scaleset_receipt_invalid",
            "Technician returned an invalid ci.scaleset_run receipt",
        )
    })?;

    if runner_result.exit_code != 0 {
        return Err(JobError::coded(
            "ci.runner_nonzero_exit",
            format!(
                "disposable CI runner exited with code {} (cleanup_verified={})",
                runner_result.exit_code, runner_result.cleanup_verified
            ),
        ));
    }
    if !runner_result.cleanup_verified {
        return Err(JobError::coded(
            "ci.runner_cleanup_failed",
            "Technician did not verify disposable CI container cleanup",
        ));
    }

    // Wait bounded for JobCompleted on the Scale Set session, deduplicating repeated messages for
    // our dispatched request and failing closed if any foreign job appears.
    let completion_deadline = Instant::now() + cfg.teardown_timeout.min(Duration::from_secs(30));
    let job_result = observe_job_completion(
        client,
        &session,
        runner_request_id,
        &mut last_message_id,
        &mut seen_message_ids,
        completion_deadline,
    )
    .await?;
    if job_result.is_some() {
        owned.job_completed = true;
    }

    Ok(ProofOutcome {
        run_id: cfg.run_id.clone(),
        node: cfg.node.clone(),
        scale_set_id: scale_set.id,
        scale_set_name: scale_set.name,
        session_id: session.session_id,
        runner_request_id,
        job_id: verified_job.job_id,
        job_name: verified_job.job_name,
        runner_id: generated.runner.id,
        runner_name: generated.runner.name,
        job_result,
        runner: runner_result,
        teardown_verified: false,
    })
}

/// Long-polls the session queue (with `maxCapacity=1`) until the exact approved synthetic job
/// arrives, or fails closed on timeout, cancellation, mismatch, or unexpected extra work.
async fn wait_for_approved_job(
    client: &ScaleSetClient,
    session: &ScaleSetSession,
    approved: &ApprovedJob,
    last_message_id: &mut i64,
    seen_message_ids: &mut HashSet<i64>,
    deadline: Instant,
) -> Result<(i64, bool), JobError> {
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
                client.get_message(session, *last_message_id, 1, remaining),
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
        client
            .delete_message(session, message.message_id)
            .await
            .map_err(ScaleSetError::into_job_error)?;

        if !seen_message_ids.insert(message.message_id) {
            continue;
        }

        let mut matched: Option<(i64, bool)> = None;
        for job_msg in &message.jobs {
            match job_msg {
                JobMessage::Available(base) => {
                    select_or_reject(approved, base, true, &mut matched)?;
                }
                JobMessage::Assigned(base) => {
                    select_or_reject(approved, base, false, &mut matched)?;
                }
                JobMessage::Started(_) | JobMessage::Completed(_) | JobMessage::Unknown(_) => {}
            }
        }
        if let Some(found) = matched {
            return Ok(found);
        }
    }
}

fn select_or_reject(
    approved: &ApprovedJob,
    base: &JobMessageBase,
    needs_acquire: bool,
    matched: &mut Option<(i64, bool)>,
) -> Result<(), JobError> {
    verify_job_message(approved, base).map_err(ScaleSetError::into_job_error)?;
    match *matched {
        None => {
            *matched = Some((base.runner_request_id, needs_acquire));
            Ok(())
        }
        Some((existing_id, existing_acquire)) if existing_id == base.runner_request_id => {
            // Deduplicate repeated JobAvailable/JobAssigned for the exact same runnerRequestId.
            *matched = Some((existing_id, existing_acquire && needs_acquire));
            Ok(())
        }
        Some((existing_id, _)) => Err(ScaleSetError::UnexpectedJob(format!(
            "Max-1 Scale Set received multiple distinct jobs ({existing_id} and {})",
            base.runner_request_id
        ))
        .into_job_error()),
    }
}

/// Observes `JobCompleted` for our single dispatched `runner_request_id`, deduplicating repeated
/// deliveries for that request ID and refusing any foreign job.
async fn observe_job_completion(
    client: &ScaleSetClient,
    session: &ScaleSetSession,
    dispatched_request_id: i64,
    last_message_id: &mut i64,
    seen_message_ids: &mut HashSet<i64>,
    deadline: Instant,
) -> Result<Option<String>, JobError> {
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(None);
        };
        if remaining.is_zero() {
            return Ok(None);
        }
        let message = match cancel::wait(async {
            match tokio::time::timeout(
                remaining,
                client.get_message(session, *last_message_id, 1, remaining),
            )
            .await
            {
                Ok(res) => res.map_err(ScaleSetError::into_job_error),
                Err(_) => Ok(None),
            }
        })
        .await
        {
            Ok(msg) => msg,
            Err(err) if err.code() == orbit_proto::rpc::CANCELLED => return Err(err),
            Err(_) => return Ok(None),
        };
        let Some(message) = message else {
            return Ok(None);
        };
        *last_message_id = (*last_message_id).max(message.message_id);
        let _ = client.delete_message(session, message.message_id).await;
        if !seen_message_ids.insert(message.message_id) {
            continue;
        }
        for job_msg in &message.jobs {
            match job_msg {
                JobMessage::Completed(base) if base.runner_request_id == dispatched_request_id => {
                    return Ok(Some(
                        base.result
                            .clone()
                            .unwrap_or_else(|| "completed".to_owned()),
                    ));
                }
                JobMessage::Available(base) | JobMessage::Assigned(base)
                    if base.runner_request_id == dispatched_request_id =>
                {
                    // Deduplicated redelivery of the already-dispatched request: ignore.
                }
                JobMessage::Available(base) | JobMessage::Assigned(base) => {
                    return Err(ScaleSetError::UnexpectedJob(format!(
                        "unexpected foreign job {} arrived while observing completion of {}",
                        base.runner_request_id, dispatched_request_id
                    ))
                    .into_job_error());
                }
                JobMessage::Started(_) | JobMessage::Completed(_) | JobMessage::Unknown(_) => {}
            }
        }
    }
}

async fn teardown(
    api: &str,
    organization: &str,
    org_runner_token: &RedactedSecret,
    client: &ScaleSetClient,
    owned: &OwnedResources,
) -> Result<(), ScaleSetError> {
    let mut first_error: Option<ScaleSetError> = None;
    if let (Some(scale_set_id), Some(session_id)) =
        (owned.scale_set_id, owned.session_id.as_deref())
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
    if let Some(runner_id) = owned.runner_id
        && !owned.job_completed
        && let Err(err) = remove_org_runner(api, organization, org_runner_token, runner_id).await
    {
        tracing::warn!(
            runner_id,
            code = err.code(),
            "best-effort ephemeral runner cleanup failed"
        );
    }
    if let Some(scale_set_id) = owned.scale_set_id
        && let Err(err) = client.delete_scale_set(scale_set_id).await
    {
        tracing::warn!(
            scale_set_id,
            code = err.code(),
            "failed to delete Scale Set"
        );
        first_error.get_or_insert(err);
    }
    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

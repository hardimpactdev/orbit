//! Fail-closed job correlation for bounded single-job Scale Set proofs.
//!
//! Correlates BOTH the `actions/scaleset` v0.5.0 queue message AND GitHub's Actions REST API
//! (`GET /repos/{owner}/{repo}/actions/runs/{run_id}/attempts/{run_attempt}` and `.../jobs`) so
//! repository ID, workflow path, git ref, head SHA, run ID, run attempt, actor/event (for private
//! scope), and exact job identity are verified with zero ambiguity before any JIT configuration is
//! minted.

use std::time::Duration;

use laravel::http::client::reqwest::Method;
use orbit_gateway_core::operations::cancel;
use serde::Deserialize;
use tokio::time::Instant;

use super::client::JobMessageBase;
use super::{
    PRIVATE_PROOF_ACTOR, PRIVATE_PROOF_EVENT, PRIVATE_PROOF_GIT_REF, PRIVATE_PROOF_HEAD_SHA,
    PRIVATE_PROOF_JOB_NAME, PRIVATE_PROOF_ORGANIZATION, PRIVATE_PROOF_ORGANIZATION_ID,
    PRIVATE_PROOF_RUN_ATTEMPT, PRIVATE_PROOF_SCALE_SET_NAME, PRIVATE_PROOF_WORKFLOW_PATH,
    RedactedSecret, ScaleSetError, ScaleSetScope,
};
use crate::github::{request, send};

const COMPLETION_REST_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// The exact approved synthetic job tuple that the proof Scale Set is permitted to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedJob {
    pub scope: ScaleSetScope,
    pub organization: String,
    pub installation_id: i64,
    pub repository_owner: String,
    pub repository_name: String,
    pub repository_id: i64,
    pub workflow_path: String,
    pub git_ref: String,
    pub head_sha: String,
    pub run_id: i64,
    pub run_attempt: u32,
    pub job_name: String,
    pub job_id: Option<i64>,
    pub scale_set_label: String,
}

impl ApprovedJob {
    /// Expected `jobWorkflowRef` format from GitHub Actions Scale Set messages:
    /// `{owner}/{repo}/{workflow_path}@{git_ref}`.
    #[must_use]
    pub fn expected_workflow_ref(&self) -> String {
        format!(
            "{}/{}/{}@{}",
            self.repository_owner, self.repository_name, self.workflow_path, self.git_ref
        )
    }

    /// Expected `owner/name` repository slug.
    #[must_use]
    pub fn repository_full_name(&self) -> String {
        format!("{}/{}", self.repository_owner, self.repository_name)
    }
}

/// Verified GitHub Actions job identity returned after REST correlation succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedJob {
    pub job_id: i64,
    pub job_name: String,
}

/// Verifies a Scale Set `JobAvailable` / `JobAssigned` message against [`ApprovedJob`].
/// Fails closed on any field mismatch.
pub fn verify_job_message(
    approved: &ApprovedJob,
    message: &JobMessageBase,
) -> Result<(), ScaleSetError> {
    if message.runner_request_id <= 0 {
        return Err(ScaleSetError::CorrelationMismatch(
            "Scale Set job message has non-positive runnerRequestId".into(),
        ));
    }
    if !message
        .owner_name
        .eq_ignore_ascii_case(&approved.repository_owner)
        || !message
            .repository_name
            .eq_ignore_ascii_case(&approved.repository_name)
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set job repository {}/{} does not match approved {}",
            message.owner_name,
            message.repository_name,
            approved.repository_full_name()
        )));
    }
    if message.workflow_run_id != approved.run_id {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set workflowRunId {} does not match approved {}",
            message.workflow_run_id, approved.run_id
        )));
    }
    if !workflow_ref_matches(&message.job_workflow_ref, approved) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set jobWorkflowRef {:?} does not match approved {:?}",
            message.job_workflow_ref,
            approved.expected_workflow_ref()
        )));
    }
    if message.job_display_name != approved.job_name {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set jobDisplayName {:?} does not match approved {:?}",
            message.job_display_name, approved.job_name
        )));
    }
    if approved.scope == ScaleSetScope::PrivateRepository {
        verify_private_job_pins(approved)?;
        if message.event_name != PRIVATE_PROOF_EVENT {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "Scale Set job eventName {:?} does not match pinned {PRIVATE_PROOF_EVENT:?}",
                message.event_name
            )));
        }
        if message.job_id.trim().is_empty() {
            return Err(ScaleSetError::CorrelationMismatch(
                "Scale Set job message missing queue jobId".into(),
            ));
        }
        if message.request_labels.len() != 1
            || message.request_labels[0] != approved.scale_set_label
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "Scale Set job requestLabels {:?} must contain only the sole pinned label {:?}",
                message.request_labels, approved.scale_set_label
            )));
        }
    } else if !message
        .request_labels
        .iter()
        .any(|label| label == &approved.scale_set_label)
    {
        return Err(ScaleSetError::CorrelationMismatch(
            "Scale Set job requestLabels do not include this proof's unique Scale Set label".into(),
        ));
    }
    Ok(())
}

fn verify_private_job_pins(approved: &ApprovedJob) -> Result<(), ScaleSetError> {
    if approved.workflow_path != PRIVATE_PROOF_WORKFLOW_PATH
        || approved.git_ref != PRIVATE_PROOF_GIT_REF
        || !approved
            .head_sha
            .eq_ignore_ascii_case(PRIVATE_PROOF_HEAD_SHA)
        || approved.job_name != PRIVATE_PROOF_JOB_NAME
        || approved.scale_set_label != PRIVATE_PROOF_SCALE_SET_NAME
        || approved.run_attempt != PRIVATE_PROOF_RUN_ATTEMPT
        || approved.job_id.is_none_or(|id| id <= 0)
    {
        return Err(ScaleSetError::CorrelationMismatch(
            "approved private job tuple does not match pinned workflow/ref/SHA/job/label/attempt"
                .into(),
        ));
    }
    Ok(())
}

/// Verifies an authoritative `JobCompleted` Scale Set message for our dispatched
/// `runner_request_id`, queue `job_id`, and runner identity.
///
/// Runner exit `0` alone never certifies GitHub job success: the completion event MUST match the
/// dispatched `runner_request_id`, runner/job/repository identity fields, and carry an explicit
/// `"succeeded"` conclusion. Missing conclusion, non-successful conclusion, or identity mismatch
/// all fail closed.
pub fn verify_job_completed(
    approved: &ApprovedJob,
    dispatched_request_id: i64,
    dispatched_queue_job_id: Option<&str>,
    expected_runner_id: i64,
    expected_runner_name: &str,
    message: &JobMessageBase,
) -> Result<String, ScaleSetError> {
    if message.runner_request_id != dispatched_request_id {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "JobCompleted runnerRequestId {} does not match dispatched {}",
            message.runner_request_id, dispatched_request_id
        )));
    }
    if approved.scope == ScaleSetScope::PrivateRepository {
        verify_private_job_pins(approved)?;
        if message.runner_id != Some(expected_runner_id) {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted runnerId {:?} does not match dispatched runner {expected_runner_id}",
                message.runner_id
            )));
        }
        if message.runner_name.as_deref() != Some(expected_runner_name) {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted runnerName {:?} does not match dispatched runner {expected_runner_name:?}",
                message.runner_name
            )));
        }
        let Some(expected_queue_job_id) = dispatched_queue_job_id.filter(|s| !s.trim().is_empty())
        else {
            return Err(ScaleSetError::CorrelationMismatch(
                "missing dispatched queue jobId for private completion verification".into(),
            ));
        };
        if message.job_id.trim().is_empty() || message.job_id != expected_queue_job_id {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted jobId {:?} does not match dispatched queue jobId {:?}",
                message.job_id, expected_queue_job_id
            )));
        }
        if message.workflow_run_id != approved.run_id {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted workflowRunId {} does not match approved {}",
                message.workflow_run_id, approved.run_id
            )));
        }
        if !message
            .owner_name
            .eq_ignore_ascii_case(&approved.repository_owner)
            || !message
                .repository_name
                .eq_ignore_ascii_case(&approved.repository_name)
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted repository {}/{} does not match approved {}",
                message.owner_name,
                message.repository_name,
                approved.repository_full_name()
            )));
        }
        if message.job_display_name != approved.job_name {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted jobDisplayName {:?} does not match approved {:?}",
                message.job_display_name, approved.job_name
            )));
        }
        if !workflow_ref_matches(&message.job_workflow_ref, approved) {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted jobWorkflowRef {:?} does not match approved {:?}",
                message.job_workflow_ref,
                approved.expected_workflow_ref()
            )));
        }
        if message.event_name != PRIVATE_PROOF_EVENT {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted eventName {:?} does not match pinned {PRIVATE_PROOF_EVENT:?}",
                message.event_name
            )));
        }
    } else {
        if let Some(runner_id) = message.runner_id
            && runner_id != expected_runner_id
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted runnerId {runner_id} does not match dispatched runner {expected_runner_id}"
            )));
        }
        if let Some(runner_name) = message.runner_name.as_deref()
            && !runner_name.is_empty()
            && runner_name != expected_runner_name
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted runnerName {runner_name:?} does not match dispatched runner {expected_runner_name:?}"
            )));
        }
        if let Some(expected_queue_job_id) = dispatched_queue_job_id
            && !message.job_id.is_empty()
            && message.job_id != expected_queue_job_id
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted jobId {:?} does not match dispatched queue jobId {:?}",
                message.job_id, expected_queue_job_id
            )));
        }
        if message.workflow_run_id != 0 && message.workflow_run_id != approved.run_id {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted workflowRunId {} does not match approved {}",
                message.workflow_run_id, approved.run_id
            )));
        }
        if !message.owner_name.is_empty()
            && !message
                .owner_name
                .eq_ignore_ascii_case(&approved.repository_owner)
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted ownerName {:?} does not match approved {:?}",
                message.owner_name, approved.repository_owner
            )));
        }
        if !message.repository_name.is_empty()
            && !message
                .repository_name
                .eq_ignore_ascii_case(&approved.repository_name)
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted repositoryName {:?} does not match approved {:?}",
                message.repository_name, approved.repository_name
            )));
        }
        if !message.job_display_name.is_empty() && message.job_display_name != approved.job_name {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted jobDisplayName {:?} does not match approved {:?}",
                message.job_display_name, approved.job_name
            )));
        }
        if !message.job_workflow_ref.is_empty()
            && !workflow_ref_matches(&message.job_workflow_ref, approved)
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted jobWorkflowRef {:?} does not match approved {:?}",
                message.job_workflow_ref,
                approved.expected_workflow_ref()
            )));
        }
    }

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

fn workflow_ref_matches(actual: &str, approved: &ApprovedJob) -> bool {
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
    owner.eq_ignore_ascii_case(&approved.repository_owner)
        && repo.eq_ignore_ascii_case(&approved.repository_name)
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

/// Correlates the approved synthetic job against GitHub's Actions REST API using a strictly
/// repo-scoped `actions: read` token. Fails closed on any mismatch, redirect, or ambiguity.
pub async fn verify_github_run_and_job(
    api: &str,
    actions_read_token: &RedactedSecret,
    approved: &ApprovedJob,
) -> Result<VerifiedJob, ScaleSetError> {
    if approved.scope == ScaleSetScope::PrivateRepository {
        verify_private_job_pins(approved)?;
    }
    let repo_path = format!(
        "/repos/{}/{}",
        approved.repository_owner, approved.repository_name
    );
    let attempt_path = format!(
        "{repo_path}/actions/runs/{}/attempts/{}",
        approved.run_id, approved.run_attempt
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
    verify_run_attempt(approved, &run)?;

    let page = fetch_workflow_jobs_page(api, actions_read_token, &attempt_path).await?;
    select_single_job(approved, &page)
}

/// Verifies authoritative job completion in GitHub's Actions REST API for a private repository
/// proof (`status == "completed"`, `conclusion == "success"`, exact single job, runner ID/name,
/// SHA, sole label, and run/attempt). Polls bounded until `deadline` to absorb brief eventual
/// consistency between the Actions message queue and GitHub REST API.
pub async fn verify_github_job_completed(
    api: &str,
    actions_read_token: &RedactedSecret,
    approved: &ApprovedJob,
    expected_job_id: i64,
    expected_runner_id: i64,
    expected_runner_name: &str,
    deadline: Instant,
) -> Result<(), ScaleSetError> {
    verify_private_job_pins(approved)?;
    let attempt_path = format!(
        "/repos/{}/{}/actions/runs/{}/attempts/{}",
        approved.repository_owner, approved.repository_name, approved.run_id, approved.run_attempt
    );
    loop {
        let page = fetch_workflow_jobs_page(api, actions_read_token, &attempt_path).await?;
        match check_private_rest_job_completed(
            approved,
            &page,
            expected_job_id,
            expected_runner_id,
            expected_runner_name,
        )? {
            RestJobCompletion::Succeeded => return Ok(()),
            RestJobCompletion::Pending => {}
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

enum RestJobCompletion {
    Pending,
    Succeeded,
}

async fn fetch_workflow_jobs_page(
    api: &str,
    actions_read_token: &RedactedSecret,
    attempt_path: &str,
) -> Result<WorkflowJobsPage, ScaleSetError> {
    let jobs_path = format!("{attempt_path}/jobs?per_page=100");
    let jobs_resp = send(request(Method::GET, api, &jobs_path).token(actions_read_token.expose()))
        .await
        .map_err(|_| {
            ScaleSetError::UpstreamUnavailable("could not fetch GitHub workflow run jobs".into())
        })?;
    let status = jobs_resp.status().as_u16();
    if (300..400).contains(&status) {
        return Err(ScaleSetError::NotAuthorized(
            "GitHub redirected workflow run jobs lookup; failing closed".into(),
        ));
    }
    if !jobs_resp.successful() {
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "workflow run jobs read failed (HTTP {status})"
        )));
    }
    let page: WorkflowJobsPage = jobs_resp.json().map_err(|_| {
        ScaleSetError::UpstreamUnavailable("malformed workflow run jobs response".into())
    })?;
    if page.total_count > page.jobs.len() {
        return Err(ScaleSetError::AmbiguousJob(
            "workflow run attempt has more than 100 jobs; refusing ambiguous correlation".into(),
        ));
    }
    Ok(page)
}

fn verify_run_attempt(
    approved: &ApprovedJob,
    run: &WorkflowRunAttempt,
) -> Result<(), ScaleSetError> {
    if run.id != approved.run_id || run.run_attempt != approved.run_attempt {
        return Err(ScaleSetError::CorrelationMismatch(
            "GitHub workflow run ID or attempt does not match approved tuple".into(),
        ));
    }
    if run.repository.id != approved.repository_id
        || !run
            .repository
            .full_name
            .eq_ignore_ascii_case(&approved.repository_full_name())
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow run repository {} ({}) does not match approved {} ({})",
            run.repository.full_name,
            run.repository.id,
            approved.repository_full_name(),
            approved.repository_id
        )));
    }
    let Some(head_repo) = &run.head_repository else {
        return Err(ScaleSetError::CorrelationMismatch(
            "workflow run missing head_repository identity".into(),
        ));
    };
    if head_repo.id != approved.repository_id
        || !head_repo
            .full_name
            .eq_ignore_ascii_case(&approved.repository_full_name())
    {
        return Err(ScaleSetError::CorrelationMismatch(
            "workflow run head_repository does not match approved repository (refusing fork)"
                .into(),
        ));
    }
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

    if approved.scope == ScaleSetScope::PrivateRepository {
        verify_private_job_pins(approved)?;
        if run.event.as_deref() != Some(PRIVATE_PROOF_EVENT) {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "workflow run event {:?} does not match pinned {PRIVATE_PROOF_EVENT:?}",
                run.event
            )));
        }
        let actor_ok = run
            .actor
            .as_ref()
            .and_then(|a| a.login.as_deref())
            .is_some_and(|login| login.eq_ignore_ascii_case(PRIVATE_PROOF_ACTOR));
        if !actor_ok {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "workflow run actor does not match pinned actor {PRIVATE_PROOF_ACTOR:?}"
            )));
        }
        if let Some(triggering) = &run.triggering_actor
            && !triggering
                .login
                .as_deref()
                .is_some_and(|login| login.eq_ignore_ascii_case(PRIVATE_PROOF_ACTOR))
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "workflow run triggering_actor does not match pinned actor {PRIVATE_PROOF_ACTOR:?}"
            )));
        }
        verify_private_run_repository(&run.repository, "repository")?;
        verify_private_run_repository(head_repo, "head_repository")?;
    }
    Ok(())
}

fn verify_private_run_repository(repo: &RunRepository, field: &str) -> Result<(), ScaleSetError> {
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
    let Some(owner) = &repo.owner else {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow run {field} missing owner identity"
        )));
    };
    if owner.id != Some(PRIVATE_PROOF_ORGANIZATION_ID)
        || !owner
            .login
            .as_deref()
            .is_some_and(|login| login.eq_ignore_ascii_case(PRIVATE_PROOF_ORGANIZATION))
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow run {field} owner does not match pinned organization identity"
        )));
    }
    Ok(())
}

fn select_single_job(
    approved: &ApprovedJob,
    page: &WorkflowJobsPage,
) -> Result<VerifiedJob, ScaleSetError> {
    if approved.scope == ScaleSetScope::PrivateRepository {
        verify_private_job_pins(approved)?;
        if page.total_count != 1 || page.jobs.len() != 1 {
            return Err(ScaleSetError::AmbiguousJob(format!(
                "private proof workflow run attempt must contain exactly 1 job (got total_count={}, jobs={})",
                page.total_count,
                page.jobs.len()
            )));
        }
    }
    let matches: Vec<&WorkflowJob> = page
        .jobs
        .iter()
        .filter(|job| {
            job.name == approved.job_name && approved.job_id.is_none_or(|wanted| job.id == wanted)
        })
        .collect();
    match matches.as_slice() {
        [] => Err(ScaleSetError::CorrelationMismatch(
            "no job in the approved workflow run attempt matched the approved job selector".into(),
        )),
        [job] => {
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
            if approved.scope == ScaleSetScope::PrivateRepository {
                if job.labels.len() != 1 || job.labels[0] != approved.scale_set_label {
                    return Err(ScaleSetError::CorrelationMismatch(format!(
                        "matched private workflow job labels {:?} must contain only the sole pinned label {:?}",
                        job.labels, approved.scale_set_label
                    )));
                }
            } else if !job
                .labels
                .iter()
                .any(|label| label == &approved.scale_set_label)
            {
                return Err(ScaleSetError::CorrelationMismatch(
                    "matched workflow job labels do not target this proof's unique Scale Set"
                        .into(),
                ));
            }
            Ok(VerifiedJob {
                job_id: job.id,
                job_name: job.name.clone(),
            })
        }
        _ => Err(ScaleSetError::AmbiguousJob(format!(
            "{} jobs matched selector {:?}; failing closed on ambiguity",
            matches.len(),
            approved.job_name
        ))),
    }
}

fn check_private_rest_job_completed(
    approved: &ApprovedJob,
    page: &WorkflowJobsPage,
    expected_job_id: i64,
    expected_runner_id: i64,
    expected_runner_name: &str,
) -> Result<RestJobCompletion, ScaleSetError> {
    if page.total_count != 1 || page.jobs.len() != 1 {
        return Err(ScaleSetError::AmbiguousJob(format!(
            "private proof workflow run attempt must contain exactly 1 job on completion (got total_count={}, jobs={})",
            page.total_count,
            page.jobs.len()
        )));
    }
    let job = &page.jobs[0];
    if job.id != expected_job_id
        || job.run_id != approved.run_id
        || job.run_attempt != approved.run_attempt
        || !job.head_sha.eq_ignore_ascii_case(&approved.head_sha)
        || job.name != approved.job_name
        || job.labels.len() != 1
        || job.labels[0] != approved.scale_set_label
    {
        return Err(ScaleSetError::CorrelationMismatch(
            "REST workflow job identity diverged during completion verification".into(),
        ));
    }
    match job.status.as_str() {
        "queued" | "in_progress" => Ok(RestJobCompletion::Pending),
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
                        "GitHub REST completed job omitted a conclusion".into(),
                    )
                })?;
            if !conclusion.eq_ignore_ascii_case("success") {
                return Err(ScaleSetError::JobNotSucceeded(format!(
                    "GitHub REST workflow job reported non-successful conclusion {conclusion:?}"
                )));
            }
            Ok(RestJobCompletion::Succeeded)
        }
        other => Err(ScaleSetError::CompletionUnverified(format!(
            "GitHub REST workflow job reported unexpected status {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use orbit_proto::scaleset::{
        APPROVED_INSTALLATION_ID, APPROVED_ORGANIZATION, APPROVED_REPOSITORY_ID,
    };

    use super::*;

    fn approved() -> ApprovedJob {
        ApprovedJob {
            scope: ScaleSetScope::PublicOrganization,
            organization: APPROVED_ORGANIZATION.into(),
            installation_id: APPROVED_INSTALLATION_ID,
            repository_owner: "hardimpactdev".into(),
            repository_name: "orbit".into(),
            repository_id: APPROVED_REPOSITORY_ID,
            workflow_path: ".github/workflows/ci-scaleset-proof.yml".into(),
            git_ref: "refs/heads/ci-scaleset-sabre".into(),
            head_sha: "9f633bb01234567890abcdef1234567890abcdef".into(),
            run_id: 777_001,
            run_attempt: 1,
            job_name: "synthetic-proof-job".into(),
            job_id: Some(888_001),
            scale_set_label: "orbit-ci-proof-abc".into(),
        }
    }

    fn private_approved() -> ApprovedJob {
        ApprovedJob {
            scope: ScaleSetScope::PrivateRepository,
            organization: PRIVATE_PROOF_ORGANIZATION.into(),
            installation_id: super::super::PRIVATE_PROOF_INSTALLATION_ID,
            repository_owner: PRIVATE_PROOF_ORGANIZATION.into(),
            repository_name: super::super::PRIVATE_PROOF_REPOSITORY_NAME.into(),
            repository_id: super::super::PRIVATE_PROOF_REPOSITORY_ID,
            workflow_path: PRIVATE_PROOF_WORKFLOW_PATH.into(),
            git_ref: PRIVATE_PROOF_GIT_REF.into(),
            head_sha: PRIVATE_PROOF_HEAD_SHA.into(),
            run_id: 777_001,
            run_attempt: PRIVATE_PROOF_RUN_ATTEMPT,
            job_name: PRIVATE_PROOF_JOB_NAME.into(),
            job_id: Some(888_001),
            scale_set_label: PRIVATE_PROOF_SCALE_SET_NAME.into(),
        }
    }

    fn good_msg() -> JobMessageBase {
        JobMessageBase {
            message_type: "JobAvailable".into(),
            runner_request_id: 501,
            repository_name: "orbit".into(),
            owner_name: "hardimpactdev".into(),
            job_id: "job-guid-1".into(),
            job_display_name: "synthetic-proof-job".into(),
            workflow_run_id: 777_001,
            job_workflow_ref:
                "hardimpactdev/orbit/.github/workflows/ci-scaleset-proof.yml@refs/heads/ci-scaleset-sabre"
                    .into(),
            event_name: "workflow_dispatch".into(),
            request_labels: vec!["orbit-ci-proof-abc".into()],
            runner_id: None,
            runner_name: None,
            result: None,
            acquire_job_url: None,
        }
    }

    #[test]
    fn message_correlation_rejects_any_mismatched_field() {
        let a = approved();
        assert!(verify_job_message(&a, &good_msg()).is_ok());

        let mut wrong_repo = good_msg();
        wrong_repo.repository_name = "other".into();
        assert!(matches!(
            verify_job_message(&a, &wrong_repo),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        let mut wrong_run = good_msg();
        wrong_run.workflow_run_id = 777_002;
        assert!(matches!(
            verify_job_message(&a, &wrong_run),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        let mut wrong_ref = good_msg();
        wrong_ref.job_workflow_ref =
            "hardimpactdev/orbit/.github/workflows/ci-scaleset-proof.yml@refs/heads/main".into();
        assert!(matches!(
            verify_job_message(&a, &wrong_ref),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        let mut wrong_wf = good_msg();
        wrong_wf.job_workflow_ref =
            "hardimpactdev/orbit/.github/workflows/other.yml@refs/heads/ci-scaleset-sabre".into();
        assert!(matches!(
            verify_job_message(&a, &wrong_wf),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        let mut wrong_job = good_msg();
        wrong_job.job_display_name = "other-job".into();
        assert!(matches!(
            verify_job_message(&a, &wrong_job),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        let mut wrong_label = good_msg();
        wrong_label.request_labels = vec!["different-label".into()];
        assert!(matches!(
            verify_job_message(&a, &wrong_label),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));
    }

    #[test]
    fn rest_job_selection_fails_closed_on_ambiguity_or_fork_or_wrong_repo_id() {
        let mut a = approved();
        a.job_id = None;
        let mk_job = |id: i64| WorkflowJob {
            id,
            run_id: a.run_id,
            run_attempt: a.run_attempt,
            head_sha: a.head_sha.clone(),
            name: a.job_name.clone(),
            status: "queued".into(),
            conclusion: None,
            runner_id: None,
            runner_name: None,
            labels: vec![a.scale_set_label.clone()],
        };
        let one_page = WorkflowJobsPage {
            total_count: 1,
            jobs: vec![mk_job(10)],
        };
        assert_eq!(select_single_job(&a, &one_page).unwrap().job_id, 10);
        let two_page = WorkflowJobsPage {
            total_count: 2,
            jobs: vec![mk_job(10), mk_job(11)],
        };
        assert!(matches!(
            select_single_job(&a, &two_page),
            Err(ScaleSetError::AmbiguousJob(_))
        ));

        let good_run = WorkflowRunAttempt {
            id: a.run_id,
            run_attempt: a.run_attempt,
            event: None,
            actor: None,
            triggering_actor: None,
            path: a.workflow_path.clone(),
            head_branch: Some("ci-scaleset-sabre".into()),
            head_sha: a.head_sha.clone(),
            repository: RunRepository {
                id: APPROVED_REPOSITORY_ID,
                full_name: "hardimpactdev/orbit".into(),
                private: None,
                visibility: None,
                owner: None,
            },
            head_repository: Some(RunRepository {
                id: APPROVED_REPOSITORY_ID,
                full_name: "hardimpactdev/orbit".into(),
                private: None,
                visibility: None,
                owner: None,
            }),
        };
        assert!(verify_run_attempt(&a, &good_run).is_ok());

        let fork_run = WorkflowRunAttempt {
            head_repository: Some(RunRepository {
                id: 999_999,
                full_name: "attacker/orbit".into(),
                private: None,
                visibility: None,
                owner: None,
            }),
            ..good_run
        };
        assert!(matches!(
            verify_run_attempt(&a, &fork_run),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));
    }

    #[test]
    fn private_correlation_enforces_sole_label_event_actor_single_job_and_queue_identity() {
        let a = private_approved();
        let good_private_msg = || JobMessageBase {
            message_type: "JobAvailable".into(),
            runner_request_id: 601,
            repository_name: super::super::PRIVATE_PROOF_REPOSITORY_NAME.into(),
            owner_name: PRIVATE_PROOF_ORGANIZATION.into(),
            job_id: "queue-job-guid-1".into(),
            job_display_name: PRIVATE_PROOF_JOB_NAME.into(),
            workflow_run_id: a.run_id,
            job_workflow_ref: a.expected_workflow_ref(),
            event_name: PRIVATE_PROOF_EVENT.into(),
            request_labels: vec![PRIVATE_PROOF_SCALE_SET_NAME.into()],
            runner_id: None,
            runner_name: None,
            result: None,
            acquire_job_url: None,
        };
        assert!(verify_job_message(&a, &good_private_msg()).is_ok());

        // Non-sole labels rejected for private scope.
        let mut extra_label = good_private_msg();
        extra_label.request_labels.push("self-hosted".into());
        assert!(matches!(
            verify_job_message(&a, &extra_label),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        // Non-workflow_dispatch event rejected.
        let mut push_event = good_private_msg();
        push_event.event_name = "push".into();
        assert!(matches!(
            verify_job_message(&a, &push_event),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        // Missing queue jobId rejected.
        let mut missing_qid = good_private_msg();
        missing_qid.job_id.clear();
        assert!(matches!(
            verify_job_message(&a, &missing_qid),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        // Wrong actor rejected on REST workflow run attempt.
        let good_private_run = || WorkflowRunAttempt {
            id: a.run_id,
            run_attempt: 1,
            event: Some(PRIVATE_PROOF_EVENT.into()),
            actor: Some(RunActor {
                login: Some(PRIVATE_PROOF_ACTOR.into()),
            }),
            triggering_actor: Some(RunActor {
                login: Some(PRIVATE_PROOF_ACTOR.into()),
            }),
            path: PRIVATE_PROOF_WORKFLOW_PATH.into(),
            head_branch: Some("main".into()),
            head_sha: PRIVATE_PROOF_HEAD_SHA.into(),
            repository: RunRepository {
                id: a.repository_id,
                full_name: a.repository_full_name(),
                private: Some(true),
                visibility: Some("private".into()),
                owner: Some(RunRepositoryOwner {
                    id: Some(PRIVATE_PROOF_ORGANIZATION_ID),
                    login: Some(PRIVATE_PROOF_ORGANIZATION.into()),
                }),
            },
            head_repository: Some(RunRepository {
                id: a.repository_id,
                full_name: a.repository_full_name(),
                private: Some(true),
                visibility: Some("private".into()),
                owner: Some(RunRepositoryOwner {
                    id: Some(PRIVATE_PROOF_ORGANIZATION_ID),
                    login: Some(PRIVATE_PROOF_ORGANIZATION.into()),
                }),
            }),
        };
        assert!(verify_run_attempt(&a, &good_private_run()).is_ok());

        let mut wrong_actor = good_private_run();
        wrong_actor.actor = Some(RunActor {
            login: Some("other-writer".into()),
        });
        assert!(matches!(
            verify_run_attempt(&a, &wrong_actor),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        let mut public_repo = good_private_run();
        public_repo.repository.private = Some(false);
        assert!(matches!(
            verify_run_attempt(&a, &public_repo),
            Err(ScaleSetError::NotAuthorized(_))
        ));

        // Multi-job workflow run attempt rejected even when only one job matches name/id.
        let matching_job = WorkflowJob {
            id: 888_001,
            run_id: a.run_id,
            run_attempt: 1,
            head_sha: PRIVATE_PROOF_HEAD_SHA.into(),
            name: PRIVATE_PROOF_JOB_NAME.into(),
            status: "queued".into(),
            conclusion: None,
            runner_id: None,
            runner_name: None,
            labels: vec![PRIVATE_PROOF_SCALE_SET_NAME.into()],
        };
        let extra_job = WorkflowJob {
            id: 888_002,
            name: "other-job".into(),
            ..matching_job.clone()
        };
        assert!(matches!(
            select_single_job(
                &a,
                &WorkflowJobsPage {
                    total_count: 2,
                    jobs: vec![matching_job.clone(), extra_job],
                }
            ),
            Err(ScaleSetError::AmbiguousJob(_))
        ));

        // Strict private JobCompleted requires matching queue jobId + runnerId + runnerName.
        let mut completed = good_private_msg();
        completed.message_type = "JobCompleted".into();
        completed.runner_id = Some(500);
        completed.runner_name = Some("orbit-ci-runner-abc".into());
        completed.result = Some("succeeded".into());
        assert!(
            verify_job_completed(
                &a,
                601,
                Some("queue-job-guid-1"),
                500,
                "orbit-ci-runner-abc",
                &completed
            )
            .is_ok()
        );
        let mut wrong_qid = completed.clone();
        wrong_qid.job_id = "different-guid".into();
        assert!(matches!(
            verify_job_completed(
                &a,
                601,
                Some("queue-job-guid-1"),
                500,
                "orbit-ci-runner-abc",
                &wrong_qid
            ),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));
    }
}

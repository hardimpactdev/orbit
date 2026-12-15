//! Fail-closed job correlation for the bounded single-job Scale Set proof.
//!
//! Correlates BOTH the `actions/scaleset` v0.5.0 queue message AND GitHub's Actions REST API
//! (`GET /repos/{owner}/{repo}/actions/runs/{run_id}/attempts/{run_attempt}` and `.../jobs`) so
//! repository ID (`1486801149`), workflow path, git ref, head SHA, run ID, run attempt, and exact
//! job identity are verified with zero ambiguity before any JIT configuration is minted.

use laravel::http::client::reqwest::Method;
use serde::Deserialize;

use super::client::JobMessageBase;
use super::{RedactedSecret, ScaleSetError};
use crate::github::{request, send};

/// The exact approved synthetic job tuple that the proof Scale Set is permitted to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedJob {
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
    if !message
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

/// Verifies an authoritative `JobCompleted` Scale Set message for our dispatched
/// `runner_request_id` and runner identity.
///
/// Runner exit `0` alone never certifies GitHub job success: the completion event MUST match the
/// dispatched `runner_request_id`, every populated runner/job/repository identity field, and carry
/// an explicit `"succeeded"` conclusion. Missing conclusion, non-successful conclusion, or identity
/// mismatch all fail closed.
pub fn verify_job_completed(
    approved: &ApprovedJob,
    dispatched_request_id: i64,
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
    path: String,
    head_branch: Option<String>,
    head_sha: String,
    repository: RunRepository,
    head_repository: Option<RunRepository>,
}

#[derive(Deserialize)]
struct RunRepository {
    id: i64,
    full_name: String,
}

#[derive(Deserialize)]
struct WorkflowJobsPage {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    jobs: Vec<WorkflowJob>,
}

#[derive(Deserialize)]
struct WorkflowJob {
    id: i64,
    run_id: i64,
    run_attempt: u32,
    head_sha: String,
    name: String,
    status: String,
    #[serde(default)]
    labels: Vec<String>,
}

/// Correlates the approved synthetic job against GitHub's Actions REST API using a strictly
/// repo-scoped `actions: read` token. Fails closed on any mismatch or ambiguity.
pub async fn verify_github_run_and_job(
    api: &str,
    actions_read_token: &RedactedSecret,
    approved: &ApprovedJob,
) -> Result<VerifiedJob, ScaleSetError> {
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
    if run_resp.status().as_u16() == 404 {
        return Err(ScaleSetError::CorrelationMismatch(
            "approved workflow run attempt does not exist on GitHub".into(),
        ));
    }
    if !run_resp.successful() {
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "workflow run attempt read failed (HTTP {})",
            run_resp.status().as_u16()
        )));
    }
    let run: WorkflowRunAttempt = run_resp.json().map_err(|_| {
        ScaleSetError::UpstreamUnavailable("malformed workflow run attempt response".into())
    })?;
    verify_run_attempt(approved, &run)?;

    let jobs_path = format!("{attempt_path}/jobs?per_page=100");
    let jobs_resp = send(request(Method::GET, api, &jobs_path).token(actions_read_token.expose()))
        .await
        .map_err(|_| {
            ScaleSetError::UpstreamUnavailable("could not fetch GitHub workflow run jobs".into())
        })?;
    if !jobs_resp.successful() {
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "workflow run jobs read failed (HTTP {})",
            jobs_resp.status().as_u16()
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
    select_single_job(approved, &page.jobs)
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
    Ok(())
}

fn select_single_job(
    approved: &ApprovedJob,
    jobs: &[WorkflowJob],
) -> Result<VerifiedJob, ScaleSetError> {
    let matches: Vec<&WorkflowJob> = jobs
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
            if !job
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

#[cfg(test)]
mod tests {
    use orbit_proto::scaleset::{
        APPROVED_INSTALLATION_ID, APPROVED_ORGANIZATION, APPROVED_REPOSITORY_ID,
    };

    use super::*;

    fn approved() -> ApprovedJob {
        ApprovedJob {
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
            labels: vec![a.scale_set_label.clone()],
        };
        assert_eq!(select_single_job(&a, &[mk_job(10)]).unwrap().job_id, 10);
        assert!(matches!(
            select_single_job(&a, &[mk_job(10), mk_job(11)]),
            Err(ScaleSetError::AmbiguousJob(_))
        ));

        let good_run = WorkflowRunAttempt {
            id: a.run_id,
            run_attempt: a.run_attempt,
            path: a.workflow_path.clone(),
            head_branch: Some("ci-scaleset-sabre".into()),
            head_sha: a.head_sha.clone(),
            repository: RunRepository {
                id: APPROVED_REPOSITORY_ID,
                full_name: "hardimpactdev/orbit".into(),
            },
            head_repository: Some(RunRepository {
                id: APPROVED_REPOSITORY_ID,
                full_name: "hardimpactdev/orbit".into(),
            }),
        };
        assert!(verify_run_attempt(&a, &good_run).is_ok());

        let fork_run = WorkflowRunAttempt {
            head_repository: Some(RunRepository {
                id: 999_999,
                full_name: "attacker/orbit".into(),
            }),
            ..good_run
        };
        assert!(matches!(
            verify_run_attempt(&a, &fork_run),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));
    }
}

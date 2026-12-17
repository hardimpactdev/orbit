//! Fail-closed GitHub CI provenance verification for automated Conn iOS Polar delivery.
//!
//! Aligns strictly with `.github/workflows/ci.yml` and `tools/ci-plan/apple_signing_plan.py`:
//! - Only a completed, successful latest run and latest attempt of `.github/workflows/ci.yml`
//!   triggered by a `push` to protected `refs/heads/main` on `hardimpactdev/orbit`.
//! - Only commits on the current first-parent `refs/heads/main` ancestry.
//! - Independent positive verification of hosted `Checks verdict` and hosted `Required checks`
//!   in the SAME exact `(run_id, run_attempt)`, with `Required checks` containing a unique
//!   successful `'Authorize verified Polar build'` step strictly after a unique successful
//!   `'Verify every stage'` step.
//! - Non-affected commits (where `'Authorize verified Polar build'` is absent or `skipped`) are
//!   ignored without error so unrelated pushes never trigger or reject Polar delivery.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use laravel::http::client::reqwest::Method;
use orbit_proto::polar_release::APPROVED_REPOSITORY;
use serde::Deserialize;
use zeroize::Zeroizing;

use super::super::checks::{RequiredCheckState, check_runs, valid_sha};
use super::super::repository::{CANDIDATES, Commit};
use super::super::{GitHubError, PAGE_SIZE, PAGES, Result, ok_json, request, send};
use super::{BRANCH, Settings, token};

/// Canonical workflow path permitted to authorize automated Polar iOS delivery.
pub const POLAR_WORKFLOW_PATH: &str = ".github/workflows/ci.yml";

/// Workflow filename segment used for GitHub's `/actions/workflows/{id}/runs` API.
const POLAR_WORKFLOW_FILE: &str = "ci.yml";

/// Job name for the complete check verdict gate in `.github/workflows/ci.yml`.
pub const CHECKS_VERDICT_JOB_NAME: &str = "Checks verdict";

/// Job name for the required checks gate in `.github/workflows/ci.yml`.
pub const REQUIRED_CHECKS_JOB_NAME: &str = "Required checks";

/// Step inside `Required checks` that enforces every CI stage succeeded.
pub const VERIFY_EVERY_STAGE_STEP_NAME: &str = "Verify every stage";

/// Positive authorization marker step inside `Required checks` for affected `commander-ios-arm64`.
pub const AUTHORIZE_POLAR_STEP_NAME: &str = "Authorize verified Polar build";

/// Allowed GitHub-hosted runner labels for `Checks verdict` and `Required checks`.
const HOSTED_LINUX_LABELS: &[&str] = &["ubuntu-24.04"];

/// Verified canonical CI authorization for one Polar iOS release candidate on `main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedPolarRelease {
    pub repository: String,
    pub repository_id: i64,
    pub source_commit: String,
    pub workflow_path: String,
    pub run_id: u64,
    pub run_number: u64,
    pub run_attempt: u32,
    pub checks_verdict_job_id: i64,
    pub required_checks_job_id: i64,
}

/// Truthful fail-closed verification refusal for a detected Polar CI authorization candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolarVerificationError {
    pub code: &'static str,
    pub source_commit: Option<String>,
    pub run_id: Option<u64>,
    pub run_attempt: Option<u32>,
    pub message: String,
}

impl std::fmt::Display for PolarVerificationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for PolarVerificationError {}

/// Outcome of inspecting current first-parent `refs/heads/main` history for Polar delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolarDiscovery {
    /// No commit in the bounded `main` history window positively authorized Polar delivery.
    None,
    /// Latest verified canonical CI authorization for Polar delivery.
    Candidate(VerifiedPolarRelease),
    /// A Polar-authorized commit failed run, attempt, hosted runner, or step-order verification.
    Rejected(PolarVerificationError),
}

/// Snapshot of one `refs/heads/main` inspection pass for Polar delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolarInspection {
    pub branch_head: String,
    /// Ordered first-parent commits on `refs/heads/main`, newest first (`[0] == branch_head`).
    pub main_commits: Vec<String>,
    pub discovery: PolarDiscovery,
}

impl PolarInspection {
    /// Returns `true` when `commit` appears on the inspected first-parent `refs/heads/main`.
    #[must_use]
    pub fn contains_on_main(&self, commit: &str) -> bool {
        self.main_commits.iter().any(|sha| sha == commit)
    }

    /// Returns `true` when `newer` is proven on `main_commits` to equal or descend from `older`
    /// (i.e. appears at an equal or newer first-parent index).
    #[must_use]
    pub fn is_same_or_descendant_on_main(&self, newer: &str, older: &str) -> bool {
        let newer_pos = self.main_commits.iter().position(|sha| sha == newer);
        let older_pos = self.main_commits.iter().position(|sha| sha == older);
        matches!((newer_pos, older_pos), (Some(n), Some(o)) if n <= o)
    }

    /// Returns `true` when `candidate` is strictly newer than `reference` on `main_commits`.
    #[must_use]
    pub fn is_strictly_newer_on_main(&self, candidate: &str, reference: &str) -> bool {
        let cand_pos = self.main_commits.iter().position(|sha| sha == candidate);
        let ref_pos = self.main_commits.iter().position(|sha| sha == reference);
        matches!((cand_pos, ref_pos), (Some(c), Some(r)) if c < r)
    }
}

/// Result of revalidating one prepared Polar candidate before dispatch or delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolarRevalidation {
    /// Exact `(source_commit, ci_run_id, ci_run_attempt)` remains the latest verified Polar build
    /// on current first-parent `refs/heads/main`.
    Eligible(PolarInspection),
    /// A strictly newer verified Polar commit superseded `source_commit` on `refs/heads/main`.
    Superseded {
        newer_commit: String,
        inspection: PolarInspection,
    },
    /// The candidate is no longer eligible (off `main`, run/attempt changed, or check failed).
    Ineligible { code: &'static str, message: String },
}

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
    #[serde(default)]
    number: u32,
    #[serde(default)]
    started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    completed_at: Option<DateTime<Utc>>,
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

impl Settings {
    /// Inspects current protected `refs/heads/main` first-parent history on `hardimpactdev/orbit`
    /// for the latest verified Polar iOS (`commander-ios-arm64`) authorization marker.
    ///
    /// Uses narrowly scoped repository read tokens (`contents` + `checks`, and `actions`).
    pub async fn inspect_polar_release(&self, api: &str) -> Result<PolarInspection> {
        if !self.matches_repository(APPROVED_REPOSITORY) {
            return Err(GitHubError::Invalid("polar repository"));
        }
        let contents_checks_token =
            Zeroizing::new(token(self, api, &["contents", "checks"]).await?);
        let actions_token = Zeroizing::new(token(self, api, &["actions"]).await?);
        let source = PolarSource {
            settings: self,
            api,
            contents_checks_token: &contents_checks_token,
            actions_token: &actions_token,
        };
        source.inspect().await
    }

    /// Revalidates that `(source_commit, ci_run_id, ci_run_attempt)` is still the latest verified
    /// Polar build on current first-parent `refs/heads/main`, refusing stale or superseded runs.
    pub async fn revalidate_polar_release(
        &self,
        api: &str,
        source_commit: &str,
        ci_run_id: u64,
        ci_run_attempt: u32,
    ) -> Result<PolarRevalidation> {
        let inspection = self.inspect_polar_release(api).await?;
        Ok(evaluate_revalidation(
            inspection,
            source_commit,
            ci_run_id,
            ci_run_attempt,
        ))
    }
}

/// Evaluates a fresh [`PolarInspection`] against a previously prepared Polar candidate.
#[must_use]
pub fn evaluate_revalidation(
    inspection: PolarInspection,
    source_commit: &str,
    ci_run_id: u64,
    ci_run_attempt: u32,
) -> PolarRevalidation {
    if !inspection.contains_on_main(source_commit) {
        return PolarRevalidation::Ineligible {
            code: "polar.policy_violation",
            message: format!(
                "commit {source_commit} is no longer on current first-parent refs/heads/main"
            ),
        };
    }

    match &inspection.discovery {
        PolarDiscovery::Candidate(latest) => {
            if latest.source_commit == source_commit {
                if latest.run_id == ci_run_id && latest.run_attempt == ci_run_attempt {
                    PolarRevalidation::Eligible(inspection)
                } else {
                    PolarRevalidation::Ineligible {
                        code: "polar.policy_violation",
                        message: format!(
                            "commit {source_commit} latest verified run/attempt ({}/{}) no longer matches prepared run/attempt ({ci_run_id}/{ci_run_attempt})",
                            latest.run_id, latest.run_attempt
                        ),
                    }
                }
            } else if inspection.is_strictly_newer_on_main(&latest.source_commit, source_commit) {
                PolarRevalidation::Superseded {
                    newer_commit: latest.source_commit.clone(),
                    inspection,
                }
            } else {
                PolarRevalidation::Ineligible {
                    code: "polar.policy_violation",
                    message: format!(
                        "commit {source_commit} is no longer verified for Polar delivery (latest verified is {})",
                        latest.source_commit
                    ),
                }
            }
        }
        PolarDiscovery::Rejected(err) => PolarRevalidation::Ineligible {
            code: err.code,
            message: err.message.clone(),
        },
        PolarDiscovery::None => PolarRevalidation::Ineligible {
            code: "polar.policy_violation",
            message: format!(
                "commit {source_commit} no longer has a verified Polar authorization on refs/heads/main"
            ),
        },
    }
}

struct PolarSource<'a> {
    settings: &'a Settings,
    api: &'a str,
    contents_checks_token: &'a str,
    actions_token: &'a str,
}

impl PolarSource<'_> {
    async fn inspect(&self) -> Result<PolarInspection> {
        let commits = self.first_parent_main_commits().await?;
        let branch_head = commits.first().ok_or(GitHubError::Unavailable)?.clone();

        // Bulk-list recent ci.yml main pushes so unbuilt commits incur zero per-commit calls.
        let recent_runs = self.list_main_push_runs().await?;
        let mut commits_with_runs: HashSet<String> = HashSet::new();
        for run in &recent_runs {
            let sha = run.head_sha.to_ascii_lowercase();
            if valid_sha(&sha) {
                commits_with_runs.insert(sha);
            }
        }

        let mut discovery = PolarDiscovery::None;

        for sha in &commits {
            if !commits_with_runs.contains(sha) {
                continue;
            }
            let runs_for_commit = self.list_commit_main_push_runs(sha).await?;
            let valid_runs: Vec<WorkflowRun> = runs_for_commit
                .into_iter()
                .filter(|run| is_canonical_ci_main_push(run, sha))
                .collect();
            if valid_runs.is_empty() {
                continue;
            }

            let latest_run = match select_latest_run(&valid_runs, sha) {
                Ok(run) => run,
                Err(err) => {
                    // Fail closed if any run on this commit showed non-skipped Polar marker activity.
                    if self.runs_polar_activity(&valid_runs).await? {
                        discovery = PolarDiscovery::Rejected(err);
                        break;
                    }
                    continue;
                }
            };

            let latest_attempt = match self
                .fetch_authoritative_latest_attempt(latest_run, sha)
                .await
            {
                Ok(run) => run,
                Err(AuthoritativeAttemptError::Transport(err)) => return Err(err),
                Err(AuthoritativeAttemptError::Rejected(err)) => {
                    if self
                        .run_polar_activity(latest_run.id, latest_run.run_attempt)
                        .await?
                    {
                        discovery = PolarDiscovery::Rejected(err);
                        break;
                    }
                    continue;
                }
            };

            let jobs = self
                .list_attempt_jobs(latest_attempt.id, latest_attempt.run_attempt)
                .await?;

            match detect_polar_intent(&jobs) {
                PolarIntent::None => continue,
                PolarIntent::Active => {}
            }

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

            discovery = verify_polar_in_run(&latest_attempt, sha, required_check_passed, &jobs);
            break;
        }

        Ok(PolarInspection {
            branch_head,
            main_commits: commits,
            discovery,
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
            "{}/actions/workflows/{POLAR_WORKFLOW_FILE}/runs",
            self.settings.repository.path()
        );
        let reply = send(
            request(Method::GET, self.api, &path)
                .token(self.actions_token)
                .query([("event", "push"), ("branch", BRANCH)])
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

    async fn list_commit_main_push_runs(&self, sha: &str) -> Result<Vec<WorkflowRun>> {
        let path = format!(
            "{}/actions/workflows/{POLAR_WORKFLOW_FILE}/runs",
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

        let listed_run_id = u64::try_from(listed.id).ok();
        if current.id != listed.id
            || current.run_number != listed.run_number
            || !is_canonical_ci_main_push(&current, sha)
        {
            return Err(AuthoritativeAttemptError::Rejected(
                PolarVerificationError {
                    code: "polar.ci_provenance_mismatch",
                    source_commit: Some(sha.to_owned()),
                    run_id: listed_run_id,
                    run_attempt: Some(listed.run_attempt),
                    message:
                        "authoritative workflow run metadata disagreed with listed ci.yml main push"
                            .into(),
                },
            ));
        }
        let current_run_id = u64::try_from(current.id).ok();
        if current.run_attempt == 0 || current.run_attempt < listed.run_attempt {
            return Err(AuthoritativeAttemptError::Rejected(
                PolarVerificationError {
                    code: "polar.ci_stale_attempt",
                    source_commit: Some(sha.to_owned()),
                    run_id: current_run_id,
                    run_attempt: Some(current.run_attempt),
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
            || !is_canonical_ci_main_push(&attempt, sha)
        {
            return Err(AuthoritativeAttemptError::Rejected(
                PolarVerificationError {
                    code: "polar.ci_provenance_mismatch",
                    source_commit: Some(sha.to_owned()),
                    run_id: current_run_id,
                    run_attempt: Some(current.run_attempt),
                    message:
                        "workflow run attempt metadata disagreed with authoritative ci.yml main push"
                            .into(),
                },
            ));
        }
        if attempt.status != "completed" || attempt.conclusion.as_deref() != Some("success") {
            return Err(AuthoritativeAttemptError::Rejected(
                PolarVerificationError {
                    code: "polar.ci_run_unsuccessful",
                    source_commit: Some(sha.to_owned()),
                    run_id: u64::try_from(attempt.id).ok(),
                    run_attempt: Some(attempt.run_attempt),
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

    async fn runs_polar_activity(&self, runs: &[WorkflowRun]) -> Result<bool> {
        for run in runs {
            // In-progress or queued runs have not settled yet; never treat them as failed Polar
            // authorizations or fetch their unfinished step list.
            if run.status != "completed" {
                continue;
            }
            if self.run_polar_activity(run.id, run.run_attempt).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn run_polar_activity(&self, run_id: i64, run_attempt: u32) -> Result<bool> {
        if run_attempt == 0 {
            return Ok(false);
        }
        let jobs = self.list_attempt_jobs(run_id, run_attempt).await?;
        Ok(matches!(detect_polar_intent(&jobs), PolarIntent::Active))
    }
}

enum AuthoritativeAttemptError {
    Transport(GitHubError),
    Rejected(PolarVerificationError),
}

enum PolarIntent {
    None,
    Active,
}

/// Returns [`PolarIntent::Active`] when any `Required checks` job contains a completed,
/// non-skipped `'Authorize verified Polar build'` step (whether succeeded, failed, cancelled,
/// or duplicated).
///
/// Queued or in-progress steps (`status != "completed"` or `conclusion == None`) have not
/// evaluated their `if:` condition yet and must not be mistaken for Polar authorization intent.
fn detect_polar_intent(jobs: &[WorkflowJob]) -> PolarIntent {
    for job in jobs {
        if job.name != REQUIRED_CHECKS_JOB_NAME {
            continue;
        }
        for step in &job.steps {
            if step.name == AUTHORIZE_POLAR_STEP_NAME
                && step.status == "completed"
                && step
                    .conclusion
                    .as_deref()
                    .is_some_and(|conclusion| conclusion != "skipped")
            {
                return PolarIntent::Active;
            }
        }
    }
    PolarIntent::None
}

fn is_canonical_ci_main_push(run: &WorkflowRun, expected_sha: &str) -> bool {
    if run.id <= 0 || run.run_number <= 0 || run.run_attempt == 0 {
        return false;
    }
    if run.path != POLAR_WORKFLOW_PATH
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
            .eq_ignore_ascii_case(APPROVED_REPOSITORY)
    {
        return false;
    }
    let Some(head_repo) = &run.head_repository else {
        return false;
    };
    head_repo.id == run.repository.id
        && head_repo
            .full_name
            .eq_ignore_ascii_case(APPROVED_REPOSITORY)
}

fn select_latest_run<'a>(
    runs: &'a [WorkflowRun],
    sha: &str,
) -> std::result::Result<&'a WorkflowRun, PolarVerificationError> {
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
    let latest = best.ok_or_else(|| PolarVerificationError {
        code: "polar.ci_run_missing",
        source_commit: Some(sha.to_owned()),
        run_id: None,
        run_attempt: None,
        message: "no canonical ci.yml main push run found for commit".into(),
    })?;

    let latest_id = u64::try_from(latest.id).ok();
    if runs
        .iter()
        .any(|other| other.id != latest.id && other.created_at > latest.created_at)
    {
        return Err(PolarVerificationError {
            code: "polar.ci_run_ambiguous",
            source_commit: Some(sha.to_owned()),
            run_id: latest_id,
            run_attempt: Some(latest.run_attempt),
            message:
                "multiple ci.yml main push runs have inconsistent ordering; refusing ambiguity"
                    .into(),
        });
    }
    if latest.status != "completed" || latest.conclusion.as_deref() != Some("success") {
        return Err(PolarVerificationError {
            code: "polar.ci_run_unsuccessful",
            source_commit: Some(sha.to_owned()),
            run_id: latest_id,
            run_attempt: Some(latest.run_attempt),
            message: format!(
                "latest ci.yml main push run {} attempt {} is not completed/success (status={:?}, conclusion={:?})",
                latest.id, latest.run_attempt, latest.status, latest.conclusion
            ),
        });
    }
    Ok(latest)
}

fn verify_polar_in_run(
    run: &WorkflowRun,
    sha: &str,
    required_check_passed: bool,
    jobs: &[WorkflowJob],
) -> PolarDiscovery {
    let Ok(run_id) = u64::try_from(run.id) else {
        return PolarDiscovery::Rejected(PolarVerificationError {
            code: "polar.ci_provenance_mismatch",
            source_commit: Some(sha.to_owned()),
            run_id: None,
            run_attempt: Some(run.run_attempt),
            message: "ci.yml run ID must be positive".into(),
        });
    };
    let Ok(run_number) = u64::try_from(run.run_number) else {
        return PolarDiscovery::Rejected(PolarVerificationError {
            code: "polar.ci_provenance_mismatch",
            source_commit: Some(sha.to_owned()),
            run_id: Some(run_id),
            run_attempt: Some(run.run_attempt),
            message: "ci.yml run number must be positive".into(),
        });
    };
    let reject = |code: &'static str, message: String| {
        PolarDiscovery::Rejected(PolarVerificationError {
            code,
            source_commit: Some(sha.to_owned()),
            run_id: Some(run_id),
            run_attempt: Some(run.run_attempt),
            message,
        })
    };

    if !required_check_passed {
        return reject(
            "polar.ci_checks_unverified",
            format!(
                "GitHub Actions check run {REQUIRED_CHECKS_JOB_NAME:?} did not pass cleanly on commit {sha}"
            ),
        );
    }

    let checks_verdict = match verify_unique_hosted_job(jobs, run, sha, CHECKS_VERDICT_JOB_NAME) {
        Ok(job) => job,
        Err(err) => return PolarDiscovery::Rejected(err),
    };
    let required_checks = match verify_unique_hosted_job(jobs, run, sha, REQUIRED_CHECKS_JOB_NAME) {
        Ok(job) => job,
        Err(err) => return PolarDiscovery::Rejected(err),
    };

    if required_checks.completed_at < checks_verdict.completed_at {
        return reject(
            "polar.ci_job_order_invalid",
            format!(
                "gate job {REQUIRED_CHECKS_JOB_NAME:?} completed before {CHECKS_VERDICT_JOB_NAME:?} finished"
            ),
        );
    }

    if let Err(err) =
        verify_required_checks_polar_steps(required_checks.job, run_id, run.run_attempt, sha)
    {
        return PolarDiscovery::Rejected(err);
    }

    PolarDiscovery::Candidate(VerifiedPolarRelease {
        repository: APPROVED_REPOSITORY.to_owned(),
        repository_id: run.repository.id,
        source_commit: sha.to_owned(),
        workflow_path: POLAR_WORKFLOW_PATH.to_owned(),
        run_id,
        run_number,
        run_attempt: run.run_attempt,
        checks_verdict_job_id: checks_verdict.id,
        required_checks_job_id: required_checks.id,
    })
}

struct VerifiedJob<'a> {
    id: i64,
    completed_at: DateTime<Utc>,
    job: &'a WorkflowJob,
}

fn verify_unique_hosted_job<'a>(
    jobs: &'a [WorkflowJob],
    run: &WorkflowRun,
    sha: &str,
    expected_name: &str,
) -> std::result::Result<VerifiedJob<'a>, PolarVerificationError> {
    let run_id = u64::try_from(run.id).ok();
    let err = |code: &'static str, message: String| PolarVerificationError {
        code,
        source_commit: Some(sha.to_owned()),
        run_id,
        run_attempt: Some(run.run_attempt),
        message,
    };

    let matches: Vec<&WorkflowJob> = jobs
        .iter()
        .filter(|job| job.name == expected_name)
        .collect();
    let job = match matches.as_slice() {
        [] => {
            return Err(err(
                "polar.ci_job_missing",
                format!(
                    "required job {expected_name:?} missing from ci.yml run {} attempt {}",
                    run.id, run.run_attempt
                ),
            ));
        }
        [single] => *single,
        _ => {
            return Err(err(
                "polar.ci_job_ambiguous",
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
            "polar.ci_job_provenance_mismatch",
            format!(
                "job {expected_name:?} metadata disagrees with run {} attempt {} commit {sha}",
                run.id, run.run_attempt
            ),
        ));
    }
    if job.status != "completed" || job.conclusion.as_deref() != Some("success") {
        return Err(err(
            "polar.ci_job_unsuccessful",
            format!(
                "required job {expected_name:?} did not succeed (status={:?}, conclusion={:?})",
                job.status, job.conclusion
            ),
        ));
    }
    let (Some(started_at), Some(completed_at)) = (job.started_at, job.completed_at) else {
        return Err(err(
            "polar.ci_job_timestamps_missing",
            format!("required job {expected_name:?} omitted started_at or completed_at"),
        ));
    };
    if completed_at < started_at {
        return Err(err(
            "polar.ci_job_order_invalid",
            format!("required job {expected_name:?} completed_at precedes started_at"),
        ));
    }
    if !is_trusted_hosted_runner(job) {
        return Err(err(
            "polar.ci_runner_untrusted",
            format!(
                "required job {expected_name:?} did not run on an approved GitHub-hosted runner (labels={:?})",
                job.labels
            ),
        ));
    }

    Ok(VerifiedJob {
        id: job.id,
        completed_at,
        job,
    })
}

fn verify_required_checks_polar_steps(
    job: &WorkflowJob,
    run_id: u64,
    run_attempt: u32,
    sha: &str,
) -> std::result::Result<(), PolarVerificationError> {
    let err = |code: &'static str, message: String| PolarVerificationError {
        code,
        source_commit: Some(sha.to_owned()),
        run_id: Some(run_id),
        run_attempt: Some(run_attempt),
        message,
    };

    let verify_matches: Vec<(usize, &WorkflowStep)> = job
        .steps
        .iter()
        .enumerate()
        .filter(|(_, step)| step.name == VERIFY_EVERY_STAGE_STEP_NAME)
        .collect();
    let (verify_idx, verify_step) = match verify_matches.as_slice() {
        [(idx, step)] => (*idx, *step),
        [] => {
            return Err(err(
                "polar.ci_step_missing",
                format!(
                    "required step {VERIFY_EVERY_STAGE_STEP_NAME:?} missing from {REQUIRED_CHECKS_JOB_NAME:?}"
                ),
            ));
        }
        _ => {
            return Err(err(
                "polar.ci_step_ambiguous",
                format!(
                    "duplicate step {VERIFY_EVERY_STAGE_STEP_NAME:?} in {REQUIRED_CHECKS_JOB_NAME:?}"
                ),
            ));
        }
    };
    if verify_step.status != "completed" || verify_step.conclusion.as_deref() != Some("success") {
        return Err(err(
            "polar.ci_step_unsuccessful",
            format!(
                "required step {VERIFY_EVERY_STAGE_STEP_NAME:?} did not succeed (status={:?}, conclusion={:?})",
                verify_step.status, verify_step.conclusion
            ),
        ));
    }

    let auth_matches: Vec<(usize, &WorkflowStep)> = job
        .steps
        .iter()
        .enumerate()
        .filter(|(_, step)| step.name == AUTHORIZE_POLAR_STEP_NAME)
        .collect();
    let (auth_idx, auth_step) = match auth_matches.as_slice() {
        [(idx, step)] => (*idx, *step),
        [] => {
            return Err(err(
                "polar.ci_step_missing",
                format!(
                    "required step {AUTHORIZE_POLAR_STEP_NAME:?} missing from {REQUIRED_CHECKS_JOB_NAME:?}"
                ),
            ));
        }
        _ => {
            return Err(err(
                "polar.ci_step_ambiguous",
                format!(
                    "duplicate step {AUTHORIZE_POLAR_STEP_NAME:?} in {REQUIRED_CHECKS_JOB_NAME:?}"
                ),
            ));
        }
    };
    if auth_step.status != "completed" || auth_step.conclusion.as_deref() != Some("success") {
        return Err(err(
            "polar.ci_step_unsuccessful",
            format!(
                "step {AUTHORIZE_POLAR_STEP_NAME:?} did not succeed (status={:?}, conclusion={:?})",
                auth_step.status, auth_step.conclusion
            ),
        ));
    }

    if auth_idx <= verify_idx {
        return Err(err(
            "polar.ci_step_order_invalid",
            format!(
                "step {AUTHORIZE_POLAR_STEP_NAME:?} must appear after {VERIFY_EVERY_STAGE_STEP_NAME:?}"
            ),
        ));
    }
    if verify_step.number > 0 && auth_step.number > 0 && auth_step.number <= verify_step.number {
        return Err(err(
            "polar.ci_step_order_invalid",
            format!(
                "step {AUTHORIZE_POLAR_STEP_NAME:?} number {} must exceed {VERIFY_EVERY_STAGE_STEP_NAME:?} number {}",
                auth_step.number, verify_step.number
            ),
        ));
    }
    if let (Some(verify_done), Some(auth_start)) = (verify_step.completed_at, auth_step.started_at)
        && auth_start < verify_done
    {
        return Err(err(
            "polar.ci_step_order_invalid",
            format!(
                "step {AUTHORIZE_POLAR_STEP_NAME:?} started before {VERIFY_EVERY_STAGE_STEP_NAME:?} completed"
            ),
        ));
    }

    Ok(())
}

fn is_trusted_hosted_runner(job: &WorkflowJob) -> bool {
    if job.labels.is_empty() {
        return false;
    }
    if job
        .labels
        .iter()
        .any(|label| !HOSTED_LINUX_LABELS.contains(&label.as_str()))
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

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use laravel::http::client;
    use serde_json::{Value, json};

    use super::*;
    use crate::github::release::DEFAULT_CHECK;

    const SHA_NEW: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_OLD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SHA_SIDE: &str = "cccccccccccccccccccccccccccccccccccccccc";

    fn t0() -> DateTime<Utc> {
        "2026-12-15T12:00:00Z".parse().expect("valid timestamp")
    }

    fn run_json(id: i64, run_number: i64, attempt: u32, sha: &str) -> Value {
        json!({
            "id": id,
            "run_number": run_number,
            "run_attempt": attempt,
            "path": POLAR_WORKFLOW_PATH,
            "event": "push",
            "head_branch": "main",
            "head_sha": sha,
            "status": "completed",
            "conclusion": "success",
            "created_at": t0(),
            "repository": {"id": 42, "full_name": APPROVED_REPOSITORY},
            "head_repository": {"id": 42, "full_name": APPROVED_REPOSITORY}
        })
    }

    fn verdict_job_json(run_id: i64, attempt: u32, sha: &str) -> Value {
        json!({
            "id": 2001,
            "run_id": run_id,
            "run_attempt": attempt,
            "head_sha": sha,
            "name": CHECKS_VERDICT_JOB_NAME,
            "status": "completed",
            "conclusion": "success",
            "started_at": t0(),
            "completed_at": t0() + TimeDelta::seconds(30),
            "labels": ["ubuntu-24.04"],
            "runner_group_name": "GitHub Actions",
            "steps": []
        })
    }

    fn required_job_json(run_id: i64, attempt: u32, sha: &str, steps: Value) -> Value {
        json!({
            "id": 2002,
            "run_id": run_id,
            "run_attempt": attempt,
            "head_sha": sha,
            "name": REQUIRED_CHECKS_JOB_NAME,
            "status": "completed",
            "conclusion": "success",
            "started_at": t0() + TimeDelta::seconds(31),
            "completed_at": t0() + TimeDelta::seconds(60),
            "labels": ["ubuntu-24.04"],
            "runner_group_name": "GitHub Actions",
            "steps": steps
        })
    }

    fn valid_polar_steps() -> Value {
        json!([
            {
                "name": VERIFY_EVERY_STAGE_STEP_NAME,
                "status": "completed",
                "conclusion": "success",
                "number": 2,
                "started_at": t0() + TimeDelta::seconds(35),
                "completed_at": t0() + TimeDelta::seconds(45)
            },
            {
                "name": AUTHORIZE_POLAR_STEP_NAME,
                "status": "completed",
                "conclusion": "success",
                "number": 3,
                "started_at": t0() + TimeDelta::seconds(46),
                "completed_at": t0() + TimeDelta::seconds(50)
            }
        ])
    }

    fn skipped_polar_steps() -> Value {
        json!([
            {
                "name": VERIFY_EVERY_STAGE_STEP_NAME,
                "status": "completed",
                "conclusion": "success",
                "number": 2,
                "started_at": t0() + TimeDelta::seconds(35),
                "completed_at": t0() + TimeDelta::seconds(45)
            },
            {
                "name": AUTHORIZE_POLAR_STEP_NAME,
                "status": "completed",
                "conclusion": "skipped",
                "number": 3
            }
        ])
    }

    fn settings() -> Settings {
        Settings::new(APPROVED_REPOSITORY, DEFAULT_CHECK.into()).expect("settings")
    }

    fn source<'a>(settings: &'a Settings) -> PolarSource<'a> {
        PolarSource {
            settings,
            api: "https://api.github.test",
            contents_checks_token: "tok-cc",
            actions_token: "tok-act",
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn verifies_canonical_first_parent_main_push_and_skips_unaffected_head() {
        let run_new = run_json(901, 51, 1, SHA_NEW);
        let run_old = run_json(900, 50, 2, SHA_OLD);
        let run_side = run_json(902, 52, 1, SHA_SIDE);

        let _http = client::fake()
            .with(
                "*/repos/hardimpactdev/orbit/commits?*",
                json!([
                    {"sha": SHA_NEW, "parents": [{"sha": SHA_OLD}, {"sha": SHA_SIDE}]},
                    {"sha": SHA_SIDE, "parents": [{"sha": SHA_OLD}]},
                    {"sha": SHA_OLD, "parents": []}
                ]),
            )
            .with(
                "*/actions/workflows/ci.yml/runs?event=push&branch=main&per_page=100",
                json!({"total_count": 3, "workflow_runs": [run_side, run_new, run_old]}),
            )
            .with(
                &format!("*/actions/workflows/ci.yml/runs?head_sha={SHA_NEW}*"),
                json!({"total_count": 1, "workflow_runs": [run_new]}),
            )
            .with("*/actions/runs/901", run_new.clone())
            .with("*/actions/runs/901/attempts/1", run_new.clone())
            .with(
                "*/actions/runs/901/attempts/1/jobs?*",
                json!({
                    "total_count": 2,
                    "jobs": [
                        verdict_job_json(901, 1, SHA_NEW),
                        required_job_json(901, 1, SHA_NEW, skipped_polar_steps())
                    ]
                }),
            )
            .with(
                &format!("*/actions/workflows/ci.yml/runs?head_sha={SHA_OLD}*"),
                json!({"total_count": 1, "workflow_runs": [run_old]}),
            )
            .with("*/actions/runs/900", run_old.clone())
            .with("*/actions/runs/900/attempts/2", run_old.clone())
            .with(
                "*/actions/runs/900/attempts/2/jobs?*",
                json!({
                    "total_count": 2,
                    "jobs": [
                        verdict_job_json(900, 2, SHA_OLD),
                        required_job_json(900, 2, SHA_OLD, valid_polar_steps())
                    ]
                }),
            )
            .with(
                &format!("*/commits/{SHA_OLD}/check-runs?*"),
                json!({
                    "total_count": 1,
                    "check_runs": [{
                        "name": DEFAULT_CHECK,
                        "app": {"slug": "github-actions"},
                        "head_sha": SHA_OLD,
                        "status": "completed",
                        "conclusion": "success"
                    }]
                }),
            )
            .prevent_stray_requests();

        let s = settings();
        let inspection = source(&s).inspect().await.expect("inspect");
        assert_eq!(inspection.branch_head, SHA_NEW);
        // Side-branch commit is excluded from first-parent main ancestry.
        assert_eq!(inspection.main_commits, vec![SHA_NEW, SHA_OLD]);
        assert!(!inspection.contains_on_main(SHA_SIDE));
        assert_eq!(
            inspection.discovery,
            PolarDiscovery::Candidate(VerifiedPolarRelease {
                repository: APPROVED_REPOSITORY.into(),
                repository_id: 42,
                source_commit: SHA_OLD.into(),
                workflow_path: POLAR_WORKFLOW_PATH.into(),
                run_id: 900,
                run_number: 50,
                run_attempt: 2,
                checks_verdict_job_id: 2001,
                required_checks_job_id: 2002,
            })
        );
    }

    #[test]
    fn rejects_step_before_verify_untrusted_runner_and_missing_check_run() {
        let run: WorkflowRun = serde_json::from_value(run_json(910, 60, 1, SHA_NEW)).expect("run");

        // 1. Authorize step before Verify every stage is refused.
        let reversed_steps = json!([
            {
                "name": AUTHORIZE_POLAR_STEP_NAME,
                "status": "completed",
                "conclusion": "success",
                "number": 2
            },
            {
                "name": VERIFY_EVERY_STAGE_STEP_NAME,
                "status": "completed",
                "conclusion": "success",
                "number": 3
            }
        ]);
        let jobs: Vec<WorkflowJob> = serde_json::from_value(json!([
            verdict_job_json(910, 1, SHA_NEW),
            required_job_json(910, 1, SHA_NEW, reversed_steps)
        ]))
        .expect("jobs");
        match verify_polar_in_run(&run, SHA_NEW, true, &jobs) {
            PolarDiscovery::Rejected(err) => assert_eq!(err.code, "polar.ci_step_order_invalid"),
            other => panic!("expected step order rejection, got {other:?}"),
        }

        // 2. Self-hosted runner label on Required checks is refused.
        let mut self_hosted = required_job_json(910, 1, SHA_NEW, valid_polar_steps());
        self_hosted["labels"] = json!(["self-hosted", "linux"]);
        let jobs: Vec<WorkflowJob> =
            serde_json::from_value(json!([verdict_job_json(910, 1, SHA_NEW), self_hosted]))
                .expect("jobs");
        match verify_polar_in_run(&run, SHA_NEW, true, &jobs) {
            PolarDiscovery::Rejected(err) => assert_eq!(err.code, "polar.ci_runner_untrusted"),
            other => panic!("expected runner rejection, got {other:?}"),
        }

        // 3. Missing Required checks check-run is refused.
        let jobs: Vec<WorkflowJob> = serde_json::from_value(json!([
            verdict_job_json(910, 1, SHA_NEW),
            required_job_json(910, 1, SHA_NEW, valid_polar_steps())
        ]))
        .expect("jobs");
        match verify_polar_in_run(&run, SHA_NEW, false, &jobs) {
            PolarDiscovery::Rejected(err) => assert_eq!(err.code, "polar.ci_checks_unverified"),
            other => panic!("expected checks rejection, got {other:?}"),
        }
    }

    #[test]
    fn revalidation_distinguishes_eligible_superseded_and_ineligible() {
        let candidate_old = VerifiedPolarRelease {
            repository: APPROVED_REPOSITORY.into(),
            repository_id: 42,
            source_commit: SHA_OLD.into(),
            workflow_path: POLAR_WORKFLOW_PATH.into(),
            run_id: 900,
            run_number: 50,
            run_attempt: 1,
            checks_verdict_job_id: 2001,
            required_checks_job_id: 2002,
        };
        let eligible = PolarInspection {
            branch_head: SHA_OLD.into(),
            main_commits: vec![SHA_OLD.into()],
            discovery: PolarDiscovery::Candidate(candidate_old.clone()),
        };
        assert!(matches!(
            evaluate_revalidation(eligible.clone(), SHA_OLD, 900, 1),
            PolarRevalidation::Eligible(_)
        ));
        assert!(matches!(
            evaluate_revalidation(eligible, SHA_OLD, 900, 2),
            PolarRevalidation::Ineligible {
                code: "polar.policy_violation",
                ..
            }
        ));

        let superseded = PolarInspection {
            branch_head: SHA_NEW.into(),
            main_commits: vec![SHA_NEW.into(), SHA_OLD.into()],
            discovery: PolarDiscovery::Candidate(VerifiedPolarRelease {
                source_commit: SHA_NEW.into(),
                run_id: 901,
                run_number: 51,
                ..candidate_old
            }),
        };
        assert!(matches!(
            evaluate_revalidation(superseded, SHA_OLD, 900, 1),
            PolarRevalidation::Superseded { newer_commit, .. } if newer_commit == SHA_NEW
        ));
    }

    #[test]
    fn detect_polar_intent_ignores_queued_in_progress_and_skipped_steps() {
        let make_jobs = |status: &str, conclusion: Value| -> Vec<WorkflowJob> {
            let steps = json!([
                {
                    "name": VERIFY_EVERY_STAGE_STEP_NAME,
                    "status": "completed",
                    "conclusion": "success",
                    "number": 2
                },
                {
                    "name": AUTHORIZE_POLAR_STEP_NAME,
                    "status": status,
                    "conclusion": conclusion,
                    "number": 3
                }
            ]);
            serde_json::from_value(json!([required_job_json(910, 1, SHA_NEW, steps)]))
                .expect("jobs")
        };

        // Unrelated queued/in-progress main runs have conclusion: null and status != completed.
        assert!(matches!(
            detect_polar_intent(&make_jobs("queued", Value::Null)),
            PolarIntent::None
        ));
        assert!(matches!(
            detect_polar_intent(&make_jobs("in_progress", Value::Null)),
            PolarIntent::None
        ));
        assert!(matches!(
            detect_polar_intent(&make_jobs("completed", Value::Null)),
            PolarIntent::None
        ));
        assert!(matches!(
            detect_polar_intent(&make_jobs("completed", json!("skipped"))),
            PolarIntent::None
        ));
        // Completed non-skipped Polar steps still signal active Polar intent.
        assert!(matches!(
            detect_polar_intent(&make_jobs("completed", json!("success"))),
            PolarIntent::Active
        ));
        assert!(matches!(
            detect_polar_intent(&make_jobs("completed", json!("failure"))),
            PolarIntent::Active
        ));
        assert!(matches!(
            detect_polar_intent(&make_jobs("completed", json!("cancelled"))),
            PolarIntent::Active
        ));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn in_progress_unrelated_main_run_does_not_reject_active_polar_candidate() {
        let mut run_new_in_progress = run_json(901, 51, 1, SHA_NEW);
        run_new_in_progress["status"] = json!("in_progress");
        run_new_in_progress["conclusion"] = Value::Null;
        let run_old = run_json(900, 50, 1, SHA_OLD);

        // Note: prevent_stray_requests also proves we do NOT even fetch jobs for the in-progress run.
        let _http = client::fake()
            .with(
                "*/repos/hardimpactdev/orbit/commits?*",
                json!([
                    {"sha": SHA_NEW, "parents": [{"sha": SHA_OLD}]},
                    {"sha": SHA_OLD, "parents": []}
                ]),
            )
            .with(
                "*/actions/workflows/ci.yml/runs?event=push&branch=main&per_page=100",
                json!({"total_count": 2, "workflow_runs": [run_new_in_progress, run_old]}),
            )
            .with(
                &format!("*/actions/workflows/ci.yml/runs?head_sha={SHA_NEW}*"),
                json!({"total_count": 1, "workflow_runs": [run_new_in_progress]}),
            )
            .with(
                &format!("*/actions/workflows/ci.yml/runs?head_sha={SHA_OLD}*"),
                json!({"total_count": 1, "workflow_runs": [run_old]}),
            )
            .with("*/actions/runs/900", run_old.clone())
            .with("*/actions/runs/900/attempts/1", run_old.clone())
            .with(
                "*/actions/runs/900/attempts/1/jobs?*",
                json!({
                    "total_count": 2,
                    "jobs": [
                        verdict_job_json(900, 1, SHA_OLD),
                        required_job_json(900, 1, SHA_OLD, valid_polar_steps())
                    ]
                }),
            )
            .with(
                &format!("*/commits/{SHA_OLD}/check-runs?*"),
                json!({
                    "total_count": 1,
                    "check_runs": [{
                        "name": DEFAULT_CHECK,
                        "app": {"slug": "github-actions"},
                        "head_sha": SHA_OLD,
                        "status": "completed",
                        "conclusion": "success"
                    }]
                }),
            )
            .prevent_stray_requests();

        let s = settings();
        let inspection = source(&s).inspect().await.expect("inspect");
        assert_eq!(inspection.branch_head, SHA_NEW);
        assert!(matches!(
            evaluate_revalidation(inspection, SHA_OLD, 900, 1),
            PolarRevalidation::Eligible(_)
        ));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn completed_unsuccessful_run_with_active_polar_step_still_fails_closed() {
        let mut failed_polar_run = run_json(901, 51, 1, SHA_NEW);
        failed_polar_run["status"] = json!("completed");
        failed_polar_run["conclusion"] = json!("failure");
        let run_old = run_json(900, 50, 1, SHA_OLD);

        let failed_steps = json!([
            {
                "name": VERIFY_EVERY_STAGE_STEP_NAME,
                "status": "completed",
                "conclusion": "success",
                "number": 2
            },
            {
                "name": AUTHORIZE_POLAR_STEP_NAME,
                "status": "completed",
                "conclusion": "failure",
                "number": 3
            }
        ]);

        let _http = client::fake()
            .with(
                "*/repos/hardimpactdev/orbit/commits?*",
                json!([
                    {"sha": SHA_NEW, "parents": [{"sha": SHA_OLD}]},
                    {"sha": SHA_OLD, "parents": []}
                ]),
            )
            .with(
                "*/actions/workflows/ci.yml/runs?event=push&branch=main&per_page=100",
                json!({"total_count": 2, "workflow_runs": [failed_polar_run, run_old]}),
            )
            .with(
                &format!("*/actions/workflows/ci.yml/runs?head_sha={SHA_NEW}*"),
                json!({"total_count": 1, "workflow_runs": [failed_polar_run]}),
            )
            .with(
                "*/actions/runs/901/attempts/1/jobs?*",
                json!({
                    "total_count": 2,
                    "jobs": [
                        verdict_job_json(901, 1, SHA_NEW),
                        required_job_json(901, 1, SHA_NEW, failed_steps)
                    ]
                }),
            )
            .prevent_stray_requests();

        let s = settings();
        let inspection = source(&s).inspect().await.expect("inspect");
        match &inspection.discovery {
            PolarDiscovery::Rejected(err) => {
                assert_eq!(err.code, "polar.ci_run_unsuccessful");
                assert_eq!(err.source_commit.as_deref(), Some(SHA_NEW));
            }
            other => panic!("expected fail-closed rejection, got {other:?}"),
        }
        assert!(matches!(
            evaluate_revalidation(inspection, SHA_OLD, 900, 1),
            PolarRevalidation::Ineligible {
                code: "polar.ci_run_unsuccessful",
                ..
            }
        ));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn rerun_in_progress_on_prepared_commit_fails_revalidation_closed() {
        let mut rerun_in_progress = run_json(900, 50, 2, SHA_OLD);
        rerun_in_progress["status"] = json!("in_progress");
        rerun_in_progress["conclusion"] = Value::Null;

        let _http = client::fake()
            .with(
                "*/repos/hardimpactdev/orbit/commits?*",
                json!([{"sha": SHA_OLD, "parents": []}]),
            )
            .with(
                "*/actions/workflows/ci.yml/runs?event=push&branch=main&per_page=100",
                json!({"total_count": 1, "workflow_runs": [rerun_in_progress]}),
            )
            .with(
                &format!("*/actions/workflows/ci.yml/runs?head_sha={SHA_OLD}*"),
                json!({"total_count": 1, "workflow_runs": [rerun_in_progress]}),
            )
            .prevent_stray_requests();

        let s = settings();
        let inspection = source(&s).inspect().await.expect("inspect");
        assert_eq!(inspection.discovery, PolarDiscovery::None);
        assert!(matches!(
            evaluate_revalidation(inspection, SHA_OLD, 900, 1),
            PolarRevalidation::Ineligible {
                code: "polar.policy_violation",
                ..
            }
        ));
    }
}

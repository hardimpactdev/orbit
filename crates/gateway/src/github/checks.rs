//! The Required check on a commit, read through the Gateway's GitHub App: the call the auto-deploy merge check and
//! `instance:deployment-source:checks` make.
//!
//! Ported from Orbit's `HttpGitHubApi::checkRuns` and `checkRun`, `RequiredCheckState` and `GitHubCheckRun::passedOn`
//! (ADR 0203): every run of the required name must come from GitHub Actions and pass on exactly that commit, and at
//! least one must exist. Check runs are read with a token that holds only `checks: read` on that one repository.

use serde::Serialize;
use serde_json::Value;

use super::cache;
use super::{
    Credentials, GitHubError, PAGE_SIZE, PAGES, Repository, Result, ok_json, request, send,
};

/// The only App whose check runs count. A run of the required name from any other App disqualifies the commit.
pub const CHECK_APP: &str = "github-actions";

/// One check run on a commit, as the checks API reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckRun {
    pub name: String,
    /// `queued`, `in_progress`, `completed`, or another state GitHub reports.
    pub status: Option<String>,
    /// None until the run completes.
    pub conclusion: Option<String>,
    /// The commit the run checked.
    pub head_sha: Option<String>,
    /// The slug of the GitHub App that created the run.
    pub app_slug: Option<String>,
    /// The run's page.
    pub url: Option<String>,
}

impl CheckRun {
    /// Whether the run completed with conclusion `success` for exactly this commit.
    pub fn passed_on(&self, sha: &str) -> bool {
        self.head_sha.as_deref() == Some(sha)
            && self.status.as_deref() == Some("completed")
            && self.conclusion.as_deref() == Some("success")
    }

    fn from_row(row: &Value) -> Option<Self> {
        let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        Some(Self {
            name: text(&row["name"])?,
            status: text(&row["status"]),
            conclusion: text(&row["conclusion"]),
            head_sha: text(&row["head_sha"]),
            app_slug: text(&row["app"]["slug"]),
            url: text(&row["html_url"]).or_else(|| text(&row["details_url"])),
        })
    }
}

/// The state of one Required check on one commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequiredCheckState {
    Passed,
    Pending,
    Missing,
    Failed,
}

impl RequiredCheckState {
    /// The state of check `name` on commit `sha` from its `runs`.
    pub fn of(runs: &[CheckRun], sha: &str, name: &str) -> Self {
        let required: Vec<&CheckRun> = runs.iter().filter(|run| run.name == name).collect();
        if required.is_empty() {
            return Self::Missing;
        }
        if !required.iter().all(|run| {
            run.app_slug.as_deref() == Some(CHECK_APP) && run.head_sha.as_deref() == Some(sha)
        }) {
            return Self::Failed;
        }
        if required
            .iter()
            .any(|run| run.status.as_deref() != Some("completed"))
        {
            return Self::Pending;
        }
        if required.iter().all(|run| run.passed_on(sha)) {
            Self::Passed
        } else {
            Self::Failed
        }
    }
}

/// What the Gateway read about one Required check on one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RequiredCheck {
    pub name: String,
    pub commit: String,
    pub state: RequiredCheckState,
    pub runs: Vec<CheckRun>,
}

/// A full commit SHA: 40 lowercase hexadecimal characters.
pub fn valid_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A check name as a Project's merge check holds it: trimmed, not empty, at most 255 bytes.
pub fn valid_check_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && name.trim() == name
}

/// A cached `checks: read` token for `repository`, reused across every candidate in a walk.
///
/// # Errors
///
/// [`GitHubError::Missing`] without an App, [`GitHubError::NotInstalled`] when the App is not on the repository,
/// [`GitHubError::Key`] for an unusable stored key, and [`GitHubError::Unavailable`] when GitHub fails to mint one.
pub async fn checks_token(api: &str, repository: &Repository) -> Result<String> {
    let credentials = Credentials::stored().await?;
    cache::cached_read_token(api, &credentials, repository, "checks").await
}

/// Reads Required check `check_name` on commit `sha` of `repository` using an already-minted `checks: read` `token`.
/// Drops the repository's cached credentials on failure so the next read mints fresh ones.
///
/// # Errors
///
/// [`GitHubError::Invalid`] for a malformed SHA or check name, and [`GitHubError::Unavailable`] for anything GitHub did
/// not answer as expected.
pub async fn required_check_with_token(
    api: &str,
    token: &str,
    repository: &Repository,
    sha: &str,
    check_name: &str,
) -> Result<RequiredCheck> {
    if !valid_sha(sha) {
        return Err(GitHubError::Invalid("commit"));
    }
    if !valid_check_name(check_name) {
        return Err(GitHubError::Invalid("check name"));
    }
    let runs = match check_runs(api, token, repository, sha, check_name).await {
        Ok(runs) => runs,
        Err(err) => {
            cache::forget_current(api, repository).await;
            return Err(err);
        }
    };
    Ok(RequiredCheck {
        name: check_name.to_owned(),
        commit: sha.to_owned(),
        state: RequiredCheckState::of(&runs, sha, check_name),
        runs,
    })
}

/// Reads Required check `check_name` on commit `sha` of `repository` (a Project's repository identity,
/// `github.com/owner/name`) through the stored App: the App's installation on the repository, a token that holds
/// only `checks: read` there (both cached via [`cache::TokenCache`]), then every run of that name on the commit.
///
/// # Errors
///
/// [`GitHubError::Missing`] without an App, [`GitHubError::NotInstalled`] when the App is not on the repository,
/// [`GitHubError::Invalid`] for a malformed SHA, name or repository, [`GitHubError::Key`] for an unusable stored key,
/// and [`GitHubError::Unavailable`] for anything GitHub did not answer as expected.
pub async fn required_check(
    api: &str,
    repository: &str,
    sha: &str,
    check_name: &str,
) -> Result<RequiredCheck> {
    if !valid_sha(sha) {
        return Err(GitHubError::Invalid("commit"));
    }
    if !valid_check_name(check_name) {
        return Err(GitHubError::Invalid("check name"));
    }
    let repository = Repository::parse(repository)?;
    let token = checks_token(api, &repository).await?;
    required_check_with_token(api, &token, &repository, sha, check_name).await
}

/// Every run of `check_name` on commit `sha` (`GET /repos/{owner}/{name}/commits/{sha}/check-runs`), across pages until
/// GitHub's `total_count` is read. A count that changes between pages, or pages that run out early, fail the read.
pub async fn check_runs(
    api: &str,
    token: &str,
    repository: &Repository,
    sha: &str,
    check_name: &str,
) -> Result<Vec<CheckRun>> {
    let path = format!("{}/commits/{sha}/check-runs", repository.path());
    let mut runs = Vec::new();
    let mut read = 0;
    let mut total = None;
    for page in 1..=PAGES {
        let response = send(
            request(client_get(), api, &path)
                .token(token)
                .query([("check_name", check_name)])
                .query([("per_page", PAGE_SIZE), ("page", page)]),
        )
        .await?;
        let data = ok_json(&response)?;
        let rows = data["check_runs"]
            .as_array()
            .ok_or(GitHubError::Unavailable)?;
        let count = data["total_count"]
            .as_u64()
            .and_then(|c| usize::try_from(c).ok())
            .ok_or(GitHubError::Unavailable)?;
        if total.is_some_and(|t| t != count) {
            return Err(GitHubError::Unavailable);
        }
        total = Some(count);
        read += rows.len();
        runs.extend(
            rows.iter()
                .filter_map(CheckRun::from_row)
                .filter(|run| run.name == check_name),
        );
        if read > count {
            return Err(GitHubError::Unavailable);
        }
        if read == count {
            return Ok(runs);
        }
        if rows.is_empty() {
            return Err(GitHubError::Unavailable);
        }
    }
    Err(GitHubError::Unavailable)
}

fn client_get() -> laravel::http::client::reqwest::Method {
    laravel::http::client::reqwest::Method::GET
}

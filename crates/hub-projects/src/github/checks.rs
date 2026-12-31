//! The Required check on a commit, read through the Hub's GitHub App: the call the auto-deploy merge check and
//! `instance:deployment-source:checks` make.
//!
//! Ported from Orbit's `HttpGitHubApi::checkRuns` and `checkRun`, `RequiredCheckState` and `GitHubCheckRun::passedOn`
//! (ADR 0203): every run of the required name must come from GitHub Actions and pass on exactly that commit, and at
//! least one must exist. Check runs are read with a token that holds only `checks: read` on that one repository.

use serde::Serialize;
use serde_json::Value;

use super::read_cache::Permission;
use super::{GitHubError, PAGE_SIZE, PAGES, Repository, Result, ok_json, request};
use crate::AppState;

/// The only App whose check runs count. A run of the required name from any other App disqualifies the commit.
pub const CHECK_APP: &str = "github-actions";

/// One check run on a commit, as the checks API reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckRun {
    /// GitHub's ID of the run, which its annotations are read by.
    #[serde(skip)]
    pub id: Option<u64>,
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
            id: row["id"].as_u64(),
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

/// What the Hub read about one Required check on one commit.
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

/// Reads Required check `check_name` on commit `sha` using a cached, repository-scoped `checks: read` token.
///
/// # Errors
///
/// [`GitHubError::Missing`] without an App, [`GitHubError::NotInstalled`] when the App is not on the repository,
/// [`GitHubError::Invalid`] for a malformed SHA or name, [`GitHubError::Key`] for an unusable stored key,
/// and [`GitHubError::Unavailable`] for anything GitHub did not answer as expected.
pub async fn required_check(
    app_state: &AppState,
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
    let api = &app_state.github_api;
    let cache = super::read_cache::resolve().await?;
    let token = cache.token(api, repository, Permission::Checks).await?;
    let runs = match check_runs_inner(api, &token, repository, sha, check_name).await {
        Ok(runs) => runs,
        Err(CheckRunsFailure::RateLimited) => return Err(GitHubError::Unavailable),
        Err(CheckRunsFailure::Unauthorized) => {
            cache.forget(repository);
            return Err(GitHubError::Unavailable);
        }
        Err(CheckRunsFailure::Other(error)) => return Err(error),
    };
    Ok(RequiredCheck {
        name: check_name.to_owned(),
        commit: sha.to_owned(),
        state: RequiredCheckState::of(&runs, sha, check_name),
        runs,
    })
}

enum CheckRunsFailure {
    Unauthorized,
    RateLimited,
    Other(GitHubError),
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
    match check_runs_inner(api, token, repository, sha, check_name).await {
        Ok(runs) => Ok(runs),
        Err(CheckRunsFailure::RateLimited) => Err(GitHubError::Unavailable),
        Err(CheckRunsFailure::Unauthorized) => {
            if let Ok(cache) = super::read_cache::resolve().await {
                cache.forget(repository);
            }
            Err(GitHubError::Unavailable)
        }
        Err(CheckRunsFailure::Other(err)) => Err(err),
    }
}

async fn check_runs_inner(
    api: &str,
    token: &str,
    repository: &Repository,
    sha: &str,
    check_name: &str,
) -> std::result::Result<Vec<CheckRun>, CheckRunsFailure> {
    let path = format!("{}/commits/{sha}/check-runs", repository.path());
    let mut runs = Vec::new();
    let mut pages = PageTally::default();
    for page in 1..=PAGES {
        let response = super::send_checked(
            request(client_get(), api, &path)
                .token(token)
                .query([("check_name", check_name)])
                .query([("per_page", PAGE_SIZE), ("page", page)]),
            super::BODY_LIMIT,
        )
        .await
        .map_err(|err| match err {
            orbit_github_api::ApiError::RateLimited(_) => CheckRunsFailure::RateLimited,
            _ => CheckRunsFailure::Other(GitHubError::Unavailable),
        })?;
        if response.rate_limit().is_some() {
            return Err(CheckRunsFailure::RateLimited);
        }
        if matches!(response.status().as_u16(), 401 | 403) {
            return Err(CheckRunsFailure::Unauthorized);
        }
        let data = ok_json(&response).map_err(CheckRunsFailure::Other)?;
        let rows = data["check_runs"]
            .as_array()
            .ok_or(CheckRunsFailure::Other(GitHubError::Unavailable))?;
        let count = data["total_count"]
            .as_u64()
            .and_then(|c| usize::try_from(c).ok())
            .ok_or(CheckRunsFailure::Other(GitHubError::Unavailable))?;
        let progress = pages
            .add(count, rows.len())
            .map_err(|_| CheckRunsFailure::Other(GitHubError::Unavailable))?;
        for row in rows {
            let run =
                CheckRun::from_row(row).ok_or(CheckRunsFailure::Other(GitHubError::Unavailable))?;
            if run.name == check_name {
                runs.push(run);
            }
        }
        if progress == PageProgress::Complete {
            return Ok(runs);
        }
    }
    Err(CheckRunsFailure::Other(GitHubError::Unavailable))
}

/// Where a paged read stands after one more page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PageProgress {
    /// Fewer rows than GitHub's `total_count` were read so far: read the next page.
    More,
    /// Exactly `total_count` rows were read.
    Complete,
}

/// Why a page set is not the full answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PageFault {
    /// A page held more than [`PAGE_SIZE`] rows.
    Oversized,
    /// GitHub's `total_count` changed between pages.
    CountChanged,
    /// More rows were read than `total_count`.
    Overrun,
    /// A page came back empty before `total_count` was reached.
    RanOut,
}

/// GitHub's page-completeness rule for a list read page by page until its `total_count`: a page over
/// [`PAGE_SIZE`] rows, a count that changes between pages, more rows than the count, or an empty page before the
/// count is reached make the page set inconsistent, and the read is not the full answer.
#[derive(Debug, Default)]
pub(super) struct PageTally {
    read: usize,
    total: Option<usize>,
}

impl PageTally {
    /// Counts one page of `rows` rows that reported `total`.
    pub(super) fn add(
        &mut self,
        total: usize,
        rows: usize,
    ) -> std::result::Result<PageProgress, PageFault> {
        if rows > PAGE_SIZE {
            return Err(PageFault::Oversized);
        }
        if self.total.is_some_and(|t| t != total) {
            return Err(PageFault::CountChanged);
        }
        self.total = Some(total);
        self.read += rows;
        if self.read > total {
            Err(PageFault::Overrun)
        } else if self.read == total {
            Ok(PageProgress::Complete)
        } else if rows == 0 {
            Err(PageFault::RanOut)
        } else {
            Ok(PageProgress::More)
        }
    }
}

fn client_get() -> laravel::http::client::reqwest::Method {
    laravel::http::client::reqwest::Method::GET
}

//! The Hub's read-only view of GitHub Actions on one source: recent and active workflow runs, one run or run
//! attempt, and every job of an attempt, read through the installed GitHub App (chart `docs/flows/ci/actions-observe.mmd`,
//! the REST reads of step 1.2).
//!
//! A source is one repository of one installation, both by ID, so a rename changes nothing. Every read uses an
//! installation token minted for that one repository ID with only `actions: read` (GitHub adds `metadata: read`),
//! kept in the Hub's read cache and never logged or returned. Each read ends in one [`ReadError`] or a complete
//! answer: a page set that runs out early, changes while it is read or passes the page bound is
//! [`ReadError::Incomplete`], never a shorter full answer.

pub(super) mod classify;
mod failure_log;
pub mod failures;
pub mod model;
pub mod observe;
pub mod preflight;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashSet};
use std::sync::{Mutex, PoisonError};

use chrono::{DateTime, SecondsFormat, Utc};
use laravel::http::client::reqwest::{Method, header::HeaderMap};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

pub use model::{Conclusion, Job, Run, Runner, Status};
use model::{JobPage, JobRow, RunPage, RunRow};

use super::checks::{PageFault, PageProgress, PageTally};
use super::read_cache::{Permission, ReadCache};
use super::token::{Token, checked};
use super::{Credentials, GitHubError, PAGE_SIZE, PAGES, Repository, request, send};

/// Pages of a run listing read before discovery reports itself incomplete.
const RUN_PAGES: usize = PAGES;

/// Pages of an attempt's jobs read before the read reports itself incomplete.
const JOB_PAGES: usize = PAGES;

/// The most of a job log searched for the last Actions error.
const LOG_DOWNLOAD_LIMIT: usize = 8 * 1024 * 1024;

/// The longest log tail [`ActionsClient::job_log_tail`] returns.
pub const MAX_LOG_TAIL: usize = 16 * 1024;

/// The most of a refused log answer read to classify it.
const LOG_REFUSAL_LIMIT: usize = 64 * 1024;

/// One repository the Hub observes through its GitHub App installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Source {
    pub installation_id: i64,
    pub repository_id: i64,
}

/// Why a read did not give the full answer. None of them carries a token or GitHub's own text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadError {
    /// The page set was not read in full; nothing from it is the whole answer.
    Incomplete(Incomplete),
    /// GitHub refused the App, the installation, or this repository.
    NotAuthorized(Denial),
    /// GitHub's primary or secondary rate limit; retry no sooner than its time.
    RateLimited(RateLimit),
    /// GitHub could not be reached, timed out, failed (5xx) or answered something the Hub does not accept.
    Unavailable,
}

/// Why a page set is incomplete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Incomplete {
    /// The pages ran out before GitHub's `total_count`.
    Truncated,
    /// The set changed while it was read: the count moved, a row repeated, or more rows came than counted.
    Changed,
    /// The page bound was reached before `total_count`.
    PageLimit,
}

/// What GitHub refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    /// The Hub has no GitHub App, or its stored key cannot sign.
    NoApp,
    /// `401`: the App JWT or the token was not accepted.
    Unauthenticated,
    /// `403` without a rate limit: the installation is suspended or lacks the permission.
    Forbidden,
    /// `404`: the installation, the repository or the run is gone or not visible to the App.
    NotFound,
    /// `422` on the token request: the installation does not cover the repository.
    NotGranted,
}

/// A rate limit and when GitHub says the Hub may try again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimit {
    pub kind: RateLimitKind,
    pub retry_at: DateTime<Utc>,
    /// Whether GitHub named the time (`retry-after` or a future `x-ratelimit-reset`); when it did not,
    /// `retry_at` is GitHub's documented minimum of a minute and a caller may wait longer.
    pub stated: bool,
}

/// Which of GitHub's limits applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitKind {
    /// The hourly request budget is spent until `x-ratelimit-reset`.
    Primary,
    /// A secondary (abuse) limit, with `retry-after` or a minute.
    Secondary,
}

impl From<GitHubError> for ReadError {
    fn from(error: GitHubError) -> Self {
        match error {
            GitHubError::Missing | GitHubError::Key => Self::NotAuthorized(Denial::NoApp),
            GitHubError::NotInstalled => Self::NotAuthorized(Denial::NotGranted),
            GitHubError::Invalid(_) | GitHubError::Unavailable => Self::Unavailable,
        }
    }
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Incomplete(reason) => {
                write!(f, "the GitHub Actions read was incomplete ({reason:?})")
            }
            Self::NotAuthorized(denial) => {
                write!(f, "GitHub did not authorize the Actions read ({denial:?})")
            }
            Self::RateLimited(limit) => write!(
                f,
                "GitHub's {:?} rate limit applies until {}",
                limit.kind, limit.retry_at
            ),
            Self::Unavailable => f.write_str("GitHub did not give a usable Actions answer"),
        }
    }
}

impl std::error::Error for ReadError {}

pub type Result<T> = std::result::Result<T, ReadError>;

/// GitHub's rate-limit headers on an answer: the hourly budget, what is left and used of it, and when it resets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub limit: u64,
    pub remaining: u64,
    pub used: u64,
    /// Unix seconds.
    pub reset: i64,
}

impl Budget {
    /// The budget `x-ratelimit-limit`, `-remaining`, `-used` and `-reset` name, when all four are numbers.
    fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let number = |name: &str| headers.get(name)?.to_str().ok()?.trim().parse().ok();
        Some(Self {
            limit: number("x-ratelimit-limit")?,
            remaining: number("x-ratelimit-remaining")?,
            used: number("x-ratelimit-used")?,
            reset: i64::try_from(number("x-ratelimit-reset")?).ok()?,
        })
    }
}

/// A read-only Actions client for one source, holding a short-lived `actions: read` token.
pub struct ActionsClient {
    api: String,
    source: Source,
    token: String,
    cache: ReadCache,
    budget: Mutex<Option<Budget>>,
}

impl std::fmt::Debug for ActionsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActionsClient")
            .field("api", &self.api)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

impl ActionsClient {
    /// A client for `source` with a reused or freshly minted token that holds only `actions: read` on its one
    /// repository.
    ///
    /// # Errors
    ///
    /// [`ReadError::NotAuthorized`] when there is no App or GitHub refuses the token, [`ReadError::RateLimited`]
    /// and [`ReadError::Unavailable`] as for any read.
    pub async fn connect(api: &str, source: Source) -> Result<Self> {
        Self::connect_with(api, source, Permission::Actions).await
    }

    /// [`Self::connect`] with a token that holds only `permission`. Only [`failures::rerun`] asks for a write.
    async fn connect_with(api: &str, source: Source, permission: Permission) -> Result<Self> {
        let cache = ReadCache::clone(&*super::read_cache::resolve().await?);
        let credentials = Credentials::stored().await?;
        let token = cache
            .source_token(
                credentials.app_id,
                source.installation_id,
                source.repository_id,
                permission,
                |grant| async move {
                    let jwt = credentials.jwt()?;
                    mint(api, &jwt, source, grant).await
                },
            )
            .await?;
        Ok(Self {
            api: api.to_owned(),
            source,
            token,
            cache,
            budget: Mutex::new(None),
        })
    }

    /// The rate-limit budget of the last answer that carried one.
    pub fn budget(&self) -> Option<Budget> {
        *self.budget.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Recent discovery: every run created at or after `since`, newest first, across at most [`RUN_PAGES`] pages.
    ///
    /// # Errors
    ///
    /// [`ReadError::Incomplete`] when the listing does not reach GitHub's count within the bound, and any refusal.
    pub async fn recent_runs(&self, since: DateTime<Utc>) -> Result<Vec<Run>> {
        let created = format!(">={}", since.to_rfc3339_opts(SecondsFormat::Secs, true));
        self.runs(vec![("created", created)]).await
    }

    /// One page of recent discovery: GitHub's count of runs created at or after `since`, and that page's runs, newest
    /// first. The page must hold exactly the rows the count leaves for it.
    ///
    /// # Errors
    ///
    /// [`ReadError::Incomplete`] for a page shorter ([`Incomplete::Truncated`]) or longer ([`Incomplete::Changed`])
    /// than the count gives it, or a run it lists twice, and any refusal.
    pub async fn recent_runs_page(&self, since: DateTime<Utc>, page: usize) -> Result<RunsPage> {
        let created = format!(">={}", since.to_rfc3339_opts(SecondsFormat::Secs, true));
        let query = vec![
            ("created", created),
            ("per_page", PAGE_SIZE.to_string()),
            ("page", page.to_string()),
        ];
        let (total, rows) = self
            .get::<RunPage>(&self.runs_path(), &query)
            .await?
            .split();
        let before = PAGE_SIZE.saturating_mul(page.saturating_sub(1));
        let expected = usize::try_from(total)
            .map_err(|_| ReadError::Unavailable)?
            .saturating_sub(before)
            .min(PAGE_SIZE);
        if rows.len() < expected {
            return Err(ReadError::Incomplete(Incomplete::Truncated));
        }
        if rows.len() > expected {
            return Err(ReadError::Incomplete(Incomplete::Changed));
        }
        Ok(RunsPage {
            total,
            runs: self.decode_runs(rows)?,
        })
    }

    /// Every run GitHub lists for one head commit, across pages until its count, at most [`RUN_PAGES`] pages.
    ///
    /// # Errors
    ///
    /// As [`Self::recent_runs`].
    pub async fn head_runs(&self, head_sha: &str) -> Result<Vec<Run>> {
        self.runs(vec![("head_sha", head_sha.to_owned())]).await
    }

    /// Active-status discovery: every run GitHub lists as requested, pending, waiting, queued or in progress. A run
    /// that moves between statuses while they are read appears once, as its latest answer.
    ///
    /// # Errors
    ///
    /// As [`Self::recent_runs`], for any of the status listings.
    pub async fn active_runs(&self) -> Result<Vec<Run>> {
        let mut runs: BTreeMap<i64, Run> = BTreeMap::new();
        for status in Status::ACTIVE {
            for run in self
                .runs(vec![("status", status.as_str().to_owned())])
                .await?
            {
                match runs.get(&run.id) {
                    Some(seen) if seen.updated_at > run.updated_at => {}
                    _ => {
                        runs.insert(run.id, run);
                    }
                }
            }
        }
        Ok(runs.into_values().collect())
    }

    /// A known run as it is now, with its latest attempt (`GET /repositories/{id}/actions/runs/{run_id}`).
    ///
    /// # Errors
    ///
    /// [`ReadError::NotAuthorized`] with [`Denial::NotFound`] when the run is gone, and any refusal.
    pub async fn run(&self, run_id: i64) -> Result<Run> {
        let row: RunRow = self
            .get(&format!("{}/{run_id}", self.runs_path()), &[])
            .await?;
        row.into_run(self.source.repository_id)
            .filter(|run| run.id == run_id)
            .ok_or(ReadError::Unavailable)
    }

    /// One attempt of a known run (`GET /repositories/{id}/actions/runs/{run_id}/attempts/{attempt}`).
    ///
    /// # Errors
    ///
    /// As [`Self::run`].
    pub async fn attempt(&self, run_id: i64, attempt: u32) -> Result<Run> {
        let path = format!("{}/{run_id}/attempts/{attempt}", self.runs_path());
        let row: RunRow = self.get(&path, &[]).await?;
        row.into_run(self.source.repository_id)
            .filter(|run| run.id == run_id && run.attempt == attempt)
            .ok_or(ReadError::Unavailable)
    }

    /// Every job of one run attempt, across pages until GitHub's `total_count`, at most [`JOB_PAGES`] pages.
    ///
    /// # Errors
    ///
    /// [`ReadError::Incomplete`] for a short, changing or over-long page set, and any refusal.
    pub async fn jobs(&self, run_id: i64, attempt: u32) -> Result<Vec<Job>> {
        let path = format!("{}/{run_id}/attempts/{attempt}/jobs", self.runs_path());
        let rows = self.paged::<JobPage>(&path, &[], JOB_PAGES).await?;
        let mut seen = HashSet::new();
        let mut jobs = Vec::with_capacity(rows.len());
        for row in rows {
            let job = row
                .into_job(run_id, attempt)
                .ok_or(ReadError::Unavailable)?;
            if !seen.insert(job.id) {
                return Err(ReadError::Incomplete(Incomplete::Changed));
            }
            jobs.push(job);
        }
        Ok(jobs)
    }

    /// A redacted excerpt of one job's log ending at the last `##[error]` line or, without one, the end of the download.
    /// The excerpt is at most `max_bytes`, itself at most [`MAX_LOG_TAIL`]. GitHub redirects
    /// `GET /repositories/{id}/actions/jobs/{job_id}/logs` to its log storage, dropping the token on the way.
    /// The download stops after 8 MiB.
    ///
    /// # Errors
    ///
    /// [`ReadError::Unavailable`] for a job ID that is not positive or a log that cannot be read, and any refusal.
    pub async fn job_log_tail(&self, job_id: i64, max_bytes: usize) -> Result<String> {
        if job_id <= 0 {
            return Err(ReadError::Unavailable);
        }
        let path = format!(
            "/repositories/{}/actions/jobs/{job_id}/logs",
            self.source.repository_id
        );
        let spec =
            orbit_github_api::RequestSpec::path("actions.job_log", Method::GET, &self.api, &path)
                .bearer_token(&self.token)
                .installation_id(self.source.installation_id)
                .priority(orbit_github_api::Priority::Interactive)
                .follow_https_redirects(3)
                .body_limit(LOG_DOWNLOAD_LIMIT)
                .truncate_at_limit()
                .timeout(std::time::Duration::from_secs(30));
        let answer = match orbit_github_api::GitHubApi::resolve_current()
            .await
            .send(spec)
            .await
        {
            Ok(answer) => answer,
            Err(orbit_github_api::ApiError::RateLimited(rl)) => {
                return Err(ReadError::RateLimited(map_api_rate_limit(rl)));
            }
            Err(_) => return Err(ReadError::Unavailable),
        };
        let status = answer.status();
        let headers = answer.headers().clone();
        if let Some(budget) = Budget::from_headers(&headers) {
            *self.budget.lock().unwrap_or_else(PoisonError::into_inner) = Some(budget);
        }
        if status.as_u16() == 410 {
            return Err(ReadError::NotAuthorized(Denial::NotFound));
        }
        if !status.is_success() {
            let body_slice = &answer.body()[..answer.body().len().min(LOG_REFUSAL_LIMIT)];
            let body = serde_json::from_slice(body_slice).unwrap_or(Value::Null);
            let refusal = classify::refusal(status, &headers, &body, Utc::now())
                .unwrap_or(ReadError::Unavailable);
            if matches!(
                refusal,
                ReadError::NotAuthorized(Denial::Unauthenticated | Denial::Forbidden)
            ) {
                self.cache
                    .forget_source(self.source.installation_id, self.source.repository_id);
            }
            return Err(refusal);
        }
        let mut tail = JobLogTail::new(max_bytes);
        tail.push(answer.body());
        Ok(tail.finish())
    }

    async fn runs(&self, filter: Vec<(&'static str, String)>) -> Result<Vec<Run>> {
        let rows = self
            .paged::<RunPage>(&self.runs_path(), &filter, RUN_PAGES)
            .await?;
        self.decode_runs(rows)
    }

    fn decode_runs(&self, rows: Vec<RunRow>) -> Result<Vec<Run>> {
        let mut seen = HashSet::new();
        let mut runs = Vec::with_capacity(rows.len());
        for row in rows {
            let run = row
                .into_run(self.source.repository_id)
                .ok_or(ReadError::Unavailable)?;
            if !seen.insert(run.id) {
                return Err(ReadError::Incomplete(Incomplete::Changed));
            }
            runs.push(run);
        }
        Ok(runs)
    }

    fn runs_path(&self) -> String {
        format!("/repositories/{}/actions/runs", self.source.repository_id)
    }

    /// Every row of a listing, read with GitHub's page-completeness rule.
    async fn paged<P: Page>(
        &self,
        path: &str,
        filter: &[(&'static str, String)],
        pages: usize,
    ) -> Result<Vec<P::Row>> {
        let mut tally = PageTally::default();
        let mut rows = Vec::new();
        for page in 1..=pages {
            let mut query = filter.to_vec();
            query.push(("per_page", PAGE_SIZE.to_string()));
            query.push(("page", page.to_string()));
            let (total, page_rows) = self.get::<P>(path, &query).await?.split();
            let total = usize::try_from(total).map_err(|_| ReadError::Unavailable)?;
            let progress = tally.add(total, page_rows.len()).map_err(|fault| {
                ReadError::Incomplete(match fault {
                    PageFault::RanOut => Incomplete::Truncated,
                    PageFault::Oversized | PageFault::CountChanged | PageFault::Overrun => {
                        Incomplete::Changed
                    }
                })
            })?;
            rows.extend(page_rows);
            if progress == PageProgress::Complete {
                return Ok(rows);
            }
        }
        Err(ReadError::Incomplete(Incomplete::PageLimit))
    }

    /// A GET with the source's token. A refusal that ends the token's use drops it from the cache.
    async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&'static str, String)],
    ) -> Result<T> {
        let spec =
            orbit_github_api::RequestSpec::path("actions_observer", Method::GET, &self.api, path)
                .bearer_token(&self.token)
                .installation_id(self.source.installation_id)
                .priority(orbit_github_api::Priority::Background)
                .cache(orbit_github_api::CachePolicy::Conditional)
                .query(query.iter().map(|(k, v)| ((*k).to_owned(), v.clone())));
        let answer = match orbit_github_api::GitHubApi::resolve_current()
            .await
            .send(spec)
            .await
        {
            Ok(answer) => answer,
            Err(orbit_github_api::ApiError::RateLimited(rl)) => {
                return Err(ReadError::RateLimited(map_api_rate_limit(rl)));
            }
            Err(_) => return Err(ReadError::Unavailable),
        };
        if let Some(budget) = Budget::from_headers(answer.headers()) {
            *self.budget.lock().unwrap_or_else(PoisonError::into_inner) = Some(budget);
        }
        if let Some(refusal) = classify::refusal(
            answer.status(),
            answer.headers(),
            &answer.json().unwrap_or(Value::Null),
            Utc::now(),
        ) {
            if matches!(
                refusal,
                ReadError::NotAuthorized(Denial::Unauthenticated | Denial::Forbidden)
            ) {
                self.cache
                    .forget_source(self.source.installation_id, self.source.repository_id);
            }
            return Err(refusal);
        }
        answer.json().map_err(|_| ReadError::Unavailable)
    }
}

fn map_api_rate_limit(limit: orbit_github_api::RateLimit) -> RateLimit {
    RateLimit {
        kind: match limit.kind {
            orbit_github_api::RateLimitKind::Primary => RateLimitKind::Primary,
            orbit_github_api::RateLimitKind::Secondary => RateLimitKind::Secondary,
            _ => RateLimitKind::Secondary,
        },
        retry_at: limit.retry_at,
        stated: limit.stated,
    }
}

/// Context kept before `##[error]` when looking for a panic/assertion head buried above a long backtrace
/// or above the output of test targets that ran after the failed one.
const ERROR_CONTEXT_WINDOW: usize = 128 * 1024;

/// Keep a rolling tail and one snapshot so post-job cleanup cannot displace the failure.
struct JobLogTail {
    max: usize,
    read: usize,
    kept: Vec<u8>,
    last_error: Option<ErrorExcerpt>,
}

impl JobLogTail {
    fn new(max_bytes: usize) -> Self {
        Self {
            max: max_bytes.min(MAX_LOG_TAIL),
            read: 0,
            kept: Vec::new(),
            last_error: None,
        }
    }

    fn context_window(&self) -> usize {
        if self.max >= 512 {
            (2 * self.max).max(ERROR_CONTEXT_WINDOW)
        } else {
            2 * self.max
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        const ERROR: &[u8] = b"##[error]";
        let take = chunk.len().min(LOG_DOWNLOAD_LIMIT - self.read);
        self.read += take;
        let context = self.context_window();
        let window = (context + 1).max(ERROR.len());
        for block in chunk[..take].chunks(window) {
            let previous = self.kept.len();
            self.kept.extend_from_slice(block);
            // Include just enough of the previous block to find a marker split across reads.
            let from = previous.saturating_sub(ERROR.len() - 1);
            let marker = self.kept[from..]
                .windows(ERROR.len())
                .rposition(|bytes| bytes == ERROR);
            if let Some(offset) = marker {
                let end = from + offset + ERROR.len();
                let start = whole_line_start(&self.kept[..end], context);
                let error = self.last_error.get_or_insert_default();
                error.reset(&self.kept[start..end]);
                error.extend(&block[end - previous..], self.max);
            } else if let Some(error) = &mut self.last_error {
                error.extend(block, self.max);
            }
            if self.kept.len() > 2 * window {
                self.kept.drain(..self.kept.len() - window);
            }
        }
    }

    fn finish(self) -> String {
        let Some(error) = self.last_error else {
            return log_tail(&self.kept, self.max, self.read);
        };
        let text = redact_error(&error.bytes);
        excerpt_with_diagnostic_head(&text, self.max)
    }
}

/// Context through the marker followed by the rest of its line. An empty
/// excerpt means the line could not fit, so cleanup must still be excluded.
#[derive(Default)]
struct ErrorExcerpt {
    bytes: Vec<u8>,
    context_len: usize,
    alphanumeric_run: usize,
}

impl ErrorExcerpt {
    fn reset(&mut self, context: &[u8]) {
        self.bytes.clear();
        self.bytes.extend_from_slice(context);
        self.context_len = self.bytes.len();
        self.alphanumeric_run = 0;
    }

    fn extend(&mut self, block: &[u8], max: usize) {
        if self.bytes.is_empty() || self.bytes.ends_with(b"\n") {
            return;
        }
        // Only shorten uninterrupted ASCII words. Preserve every punctuation
        // boundary, including JWT dots, URL userinfo and adjacent assignments.
        // Leave the word too long to fit unredacted or become a 64-digit digest.
        let keep = (max + 1).max(65);
        for &byte in block {
            if byte.is_ascii_alphanumeric() {
                if self.alphanumeric_run == keep {
                    continue;
                }
                self.alphanumeric_run += 1;
            } else {
                self.alphanumeric_run = 0;
            }
            // One window of diagnostics and two for a long value after the `##[error]` marker.
            if self.bytes.len() - self.context_len >= 3 * keep && !self.compact_assignment(keep) {
                // An ambiguous cut could unmask a credential. Omit the line.
                self.bytes.clear();
                break;
            }
            self.bytes.push(byte);
            if byte == b'\n' {
                break;
            }
        }
    }

    /// A long assigned value can itself contain punctuation or quoted spaces.
    /// Only fold its interior if the shared redactor masks the entire value.
    fn compact_assignment(&mut self, keep: usize) -> bool {
        let search_end = self.bytes.len().saturating_sub(2 * keep);
        let search_start = self.context_len.min(search_end);
        let Some(rel) = self.bytes[search_start..search_end]
            .iter()
            .rposition(|&b| b == b'=')
        else {
            return false;
        };
        let equal = search_start + rel;
        let value = &self.bytes[equal + 1..];
        let length = match value[0] {
            quote @ (b'\'' | b'"') => value[1..]
                .iter()
                .position(|&b| b == quote)
                .map(|index| index + 1),
            _ => value
                .iter()
                .position(|b| b.is_ascii_whitespace() || b"&#".contains(b)),
        };
        let length = length.unwrap_or(value.len());
        if length < 2 * keep {
            return false;
        }
        // Check the assignment itself. A bare credential in an unrelated
        // field can also end in a redaction marker and needs its own syntax.
        let mut probe = String::from_utf8_lossy(&self.bytes[..=equal]).into_owned();
        probe.push('x');
        let masked = orbit_redact::redact_credentials(&probe);
        let end = equal + 1 + length;
        if !masked.ends_with("=[REDACTED]") || masked != redact_error(&self.bytes[..end]) {
            return false;
        }
        self.bytes.drain(equal + 1 + keep / 2..end - keep);
        true
    }
}

/// A quoted credential may close on a later line or beyond the download limit.
/// Supply both possible closing quotes across the cut so the redactor masks the
/// whole value without needing to keep any of the post-job output.
fn redact_error(bytes: &[u8]) -> String {
    let mut raw = String::from_utf8_lossy(bytes).into_owned();
    let newline = if raw.ends_with("\r\n") {
        "\r\n"
    } else if raw.ends_with('\n') {
        "\n"
    } else {
        ""
    };
    raw.truncate(raw.len() - newline.len());
    raw.push_str("\n\"\n'");
    let mut text = orbit_redact::redact_credentials(&raw);
    for suffix in ["\n'", "\n\""] {
        if text.ends_with(suffix) {
            text.truncate(text.len() - suffix.len());
        }
    }
    text.push_str(newline);
    text
}

/// Include a line that fits exactly. If even the error line is too long, omit it instead of exposing a fragment.
fn whole_line_start(bytes: &[u8], max: usize) -> usize {
    if bytes.len() <= max {
        return 0;
    }
    let before = bytes.len() - max - 1;
    bytes[before..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(bytes.len(), |offset| before + offset + 1)
}

/// Keep the redacted tail up to `max` bytes, or — when later output pushed the actual panic,
/// assertion, or compiler error above the tail cut — pair that diagnostic head with the tail.
/// Failures the tail already holds whole are never cut to make room for the head.
fn excerpt_with_diagnostic_head(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let tail_start = whole_line_start(text.as_bytes(), max);
    let tail = &text[tail_start..];
    if max < 512 || tail_start == 0 {
        return tail.to_owned();
    }
    let Some(anchor) = diagnostic_line_start(&text[..tail_start]) else {
        return tail.to_owned();
    };
    const OMITTED: &str = "\n... [backtrace omitted] ...\n";
    let avail = max - OMITTED.len();
    let tail_needs = first_failure_start(text, tail_start).map_or(0, |start| text.len() - start);
    let head_budget = ((avail * 3) / 5).min(avail.saturating_sub(tail_needs));
    let Some((head_start, head)) = diagnostic_head(text, anchor, head_budget) else {
        return tail.to_owned();
    };
    let end_start = whole_line_start(text.as_bytes(), avail - head.len());
    if end_start <= head_start + head.len() || end_start >= text.len() {
        return tail.to_owned();
    }
    format!("{head}{OMITTED}{}", &text[end_start..])
}

/// The start and text of the whole lines, at most `max` bytes, that say most about the failure whose diagnostic line
/// starts at `anchor`. The lines above the cause are kept only when they push out neither the cause nor its message.
fn diagnostic_head(text: &str, anchor: usize, max: usize) -> Option<(usize, &str)> {
    let cause = cause_start(text, anchor);
    let context = failure_start(text, cause);
    let end_of_lines = |start: usize, count: usize| {
        let lines = text[start..].split_inclusive('\n').take(count);
        start + lines.map(str::len).sum::<usize>()
    };
    let with_message = end_of_lines(cause, 2);
    let cause_alone = end_of_lines(cause, 1);
    [
        (context, with_message),
        (cause, with_message),
        (context, cause_alone),
        (cause, cause_alone),
        (anchor, end_of_lines(anchor, 1)),
    ]
    .into_iter()
    .find_map(|(start, needed)| {
        let head = whole_lines_prefix(&text[start..], max);
        let needed = text[start..needed].trim_end_matches('\n').len();
        (!head.is_empty() && head.len() >= needed).then_some((start, head))
    })
}

/// Lines that state a failure's cause.
const CAUSES: &[&str] = &[
    "panicked at ",
    "assertion ",
    "error[E",
    "Traceback (most recent call last):",
];

/// The last diagnostic line of the most specific kind in `prefix`: a cause, else the name of a failed test, else a
/// summary. Test runners print summaries last, so the kind decides before the position does.
fn diagnostic_line_start(prefix: &str) -> Option<usize> {
    const KINDS: [&[&str]; 4] = [
        CAUSES,
        &["FAIL ["],
        &["FAILURES:", "failures:"],
        &["test result: FAILED"],
    ];
    let mut found = [None; KINDS.len()];
    for (offset, line) in lines_with_offsets(prefix) {
        if let Some(kind) = KINDS.iter().position(|needles| contains_any(line, needles)) {
            found[kind] = Some(offset);
        }
    }
    found.into_iter().flatten().next()
}

/// Where the first failure whose cause lies at or after `from` starts, with the lines above it that are there too: its
/// header or context, and the one that names its target.
fn first_failure_start(text: &str, from: usize) -> Option<usize> {
    lines_with_offsets(&text[from..])
        .filter(|(_, line)| contains_any(line, CAUSES))
        .map(|(offset, _)| cause_start(text, from + offset))
        .find(|cause| *cause >= from)
        .map(|cause| {
            let start = failure_start(text, cause);
            if start >= from { start } else { cause }
        })
        .map(|start| {
            previous_line(text, start)
                .filter(|(above, line)| *above >= from && !is_blank(line))
                .map_or(start, |(above, _)| above)
        })
}

/// The panic line when the diagnostic line at `anchor` is the message under it, else `anchor`.
fn cause_start(text: &str, anchor: usize) -> usize {
    const PANIC: &str = "panicked at ";
    let line = text[anchor..].lines().next().unwrap_or_default();
    match previous_line(text, anchor) {
        Some((above, panic)) if panic.contains(PANIC) && !line.contains(PANIC) => above,
        _ => anchor,
    }
}

/// Where the failure whose cause starts at `cause` begins: the `---- <test> stdout ----` header above it, or else the
/// non-empty line directly above.
fn failure_start(text: &str, cause: usize) -> usize {
    // Newer Rust versions print an empty line between the header and the panic.
    let mut below = cause;
    while let Some((above, line)) = previous_line(text, below) {
        if !is_blank(line) {
            let header = line.contains("---- ") && line.trim_end().ends_with(" stdout ----");
            return if header || below == cause {
                above
            } else {
                cause
            };
        }
        below = above;
    }
    cause
}

fn contains_any(line: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| line.contains(needle))
}

fn lines_with_offsets(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut next = 0;
    text.split_inclusive('\n').map(move |line| {
        let offset = next;
        next += line.len();
        (offset, line)
    })
}

/// The line above the one that starts at `line_start`, with its own start.
fn previous_line(text: &str, line_start: usize) -> Option<(usize, &str)> {
    let before = text.get(..line_start)?.strip_suffix('\n')?;
    let start = before.rfind('\n').map_or(0, |idx| idx + 1);
    Some((start, &before[start..]))
}

/// Whether a log line is empty but for the timestamp GitHub puts before every line.
fn is_blank(line: &str) -> bool {
    let line = line.trim();
    line.is_empty()
        || (!line.contains(char::is_whitespace)
            && line.ends_with('Z')
            && chrono::DateTime::parse_from_rfc3339(line).is_ok())
}

fn whole_lines_prefix(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text.trim_end_matches('\n');
    }
    let limit = text.floor_char_boundary(max);
    if text.as_bytes().get(limit) == Some(&b'\n') {
        return text[..limit].trim_end_matches('\n');
    }
    let cut = text[..limit].rfind('\n');
    match cut {
        Some(idx) if idx > 0 => text[..idx].trim_end_matches('\n'),
        _ => "",
    }
}

fn redact_log(bytes: &[u8]) -> String {
    orbit_redact::redact_credentials(&String::from_utf8_lossy(bytes))
}

/// The notice that opens a tail of a log the read stopped at [`LOG_DOWNLOAD_LIMIT`].
const LOG_LIMIT_NOTICE: &str = "[The log passed 8 MiB: this is the end of its first 8 MiB.]\n";

/// The redacted end of a log of which `kept` is the last part of the `read` bytes read: at most `max` bytes once
/// redacted, from the first whole line when the log was cut.
fn log_tail(kept: &[u8], max: usize, read: usize) -> String {
    // Redact the full kept window before cutting to `max` so credentials spanning the slice boundary are scrubbed.
    let text = redact_log(kept);
    let notice = if read >= LOG_DOWNLOAD_LIMIT && LOG_LIMIT_NOTICE.len() <= max {
        LOG_LIMIT_NOTICE
    } else {
        ""
    };
    let budget = max.saturating_sub(notice.len());
    let tail = if text.len() > budget {
        text_end(&text, budget)
    } else if read > kept.len() {
        match text.find('\n') {
            Some(newline) if newline + 1 < text.len() => &text[newline + 1..],
            _ => text.as_str(),
        }
    } else {
        text.as_str()
    };
    format!("{notice}{tail}")
}

/// The last `max` bytes of `text` on a character boundary, from its first whole line when there is one to start on.
fn text_end(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let start = (text.len() - max..=text.len())
        .find(|index| text.is_char_boundary(*index))
        .unwrap_or(text.len());
    let end = &text[start..];
    match end.find('\n') {
        Some(newline) if newline + 1 < end.len() => &end[newline + 1..],
        _ => end,
    }
}

/// The redacted excerpt of job `job_id`'s log on `repository`, whose GitHub repository ID is `repository_id`, read with an
/// `actions: read` token of the App's installation on it. The ID must name that repository.
///
/// # Errors
///
/// [`ReadError::Unavailable`] when the ID names another repository, and as [`ActionsClient::job_log_tail`].
pub async fn repository_job_log_tail(
    api: &str,
    repository: &Repository,
    repository_id: i64,
    job_id: i64,
    max_bytes: usize,
) -> Result<String> {
    repository_client(api, repository, repository_id)
        .await?
        .job_log_tail(job_id, max_bytes)
        .await
}

async fn repository_client(
    api: &str,
    repository: &Repository,
    repository_id: i64,
) -> Result<ActionsClient> {
    #[derive(serde::Deserialize)]
    struct Named {
        id: i64,
        full_name: String,
    }

    let jwt = Credentials::stored().await?.jwt()?;
    let (installation_id, _) = super::token::installation(api, repository, &jwt).await?;
    let client = ActionsClient::connect(
        api,
        Source {
            installation_id,
            repository_id,
        },
    )
    .await?;
    let named: Named = client
        .get(&format!("/repositories/{repository_id}"), &[])
        .await?;
    if named.id != repository_id
        || !named
            .full_name
            .eq_ignore_ascii_case(&format!("{}/{}", repository.owner, repository.name))
    {
        return Err(ReadError::Unavailable);
    }
    Ok(client)
}

/// Bind every Actions check to a terminal job of its latest attempt. Never
/// pass installation credentials, log URLs or raw transport errors to guests.
///
/// # Errors
/// A missing job, changed attempt or incomplete read leaves review pending.
pub async fn review_evidence(
    api: &str,
    repository: &Repository,
    repository_id: i64,
    head: &str,
    checks: Vec<orbit_extension::ActionCheck>,
) -> Result<String> {
    use std::fmt::Write as _;
    if checks.is_empty() {
        return Err(ReadError::Unavailable);
    }
    let client = repository_client(api, repository, repository_id).await?;
    let mut runs = BTreeMap::new();
    for check in checks {
        runs.entry(check.run).or_insert_with(Vec::new).push(check);
    }
    let mut report = String::new();
    let mut tails = Vec::new();
    let mut observed = Vec::new();
    for (id, checks) in runs {
        let run = client
            .run(i64::try_from(id).map_err(|_| ReadError::Unavailable)?)
            .await?;
        let whole_run = checks.iter().any(|check| !check.required);
        if run.head_sha != head
            || (whole_run
                && (!run.completed() || matches!(run.conclusion, None | Some(Conclusion::Unknown))))
        {
            return Err(ReadError::Unavailable);
        }
        let jobs = client.jobs(run.id, run.attempt).await?;
        if whole_run && jobs.len() != checks.len() {
            return Err(ReadError::Unavailable);
        }
        let mut seen = HashSet::new();
        for check in checks {
            if !seen.insert(check.job) {
                return Err(ReadError::Unavailable);
            }
            let job = jobs
                .iter()
                .find(|j| u64::try_from(j.id) == Ok(check.job))
                .ok_or(ReadError::Unavailable)?;
            let conclusion = serde_json::from_value::<Conclusion>(Value::String(check.conclusion))
                .map_err(|_| ReadError::Unavailable)?;
            if job.head_sha != head
                || job.status != Status::Completed
                || conclusion == Conclusion::Unknown
                || job.conclusion != Some(conclusion)
            {
                return Err(ReadError::Unavailable);
            }
            let name = orbit_redact::redact_tail_bytes(&job.name, 160).replace(['\n', '\r'], " ");
            let _ = writeln!(
                report,
                "| {name} (run {id}, attempt {}, job {}): {conclusion:?}",
                run.attempt, job.id
            );
            if report.len() > 16_384 {
                return Err(ReadError::Unavailable);
            }
            if !matches!(conclusion, Conclusion::Neutral | Conclusion::Skipped) {
                tails.push((conclusion == Conclusion::Success, job.id));
            }
        }
        observed.push(run);
    }
    tails.sort_unstable();
    for (_, id) in tails.into_iter().take(3) {
        let tail = match client.job_log_tail(id, 3072).await {
            Ok(tail) => tail,
            Err(ReadError::NotAuthorized(Denial::NotFound)) => {
                let _ = writeln!(report, "| Job {id} log unavailable");
                continue;
            }
            Err(error) => return Err(error),
        };
        let _ = writeln!(report, "| Job {id} log tail");
        for line in tail.lines() {
            let _ = writeln!(report, "| {line}");
        }
    }
    // A rerun during the jobs or log reads invalidates the entire report.
    for run in observed {
        if client.run(run.id).await? != run {
            return Err(ReadError::Unavailable);
        }
    }
    Ok(report)
}

/// One page of a run listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunsPage {
    /// GitHub's `total_count` for the whole listing.
    pub total: u64,
    pub runs: Vec<Run>,
}

/// A page of a listing: GitHub's count and the page's rows.
trait Page: DeserializeOwned {
    type Row;
    fn split(self) -> (u64, Vec<Self::Row>);
}

impl Page for RunPage {
    type Row = RunRow;
    fn split(self) -> (u64, Vec<RunRow>) {
        (self.total_count, self.workflow_runs)
    }
}

impl Page for JobPage {
    type Row = JobRow;
    fn split(self) -> (u64, Vec<JobRow>) {
        (self.total_count, self.jobs)
    }
}

/// Asks GitHub for a token on `source`'s one repository ID with exactly `grant`, and accepts it only when the
/// answer grants exactly that (and `metadata: read`) for at most an hour, on that repository alone.
async fn mint(
    api: &str,
    jwt: &str,
    source: Source,
    grant: BTreeMap<String, String>,
) -> Result<Token> {
    let answer = send(
        request(
            Method::POST,
            api,
            &format!(
                "/app/installations/{}/access_tokens",
                source.installation_id
            ),
        )
        .token(jwt)
        .json(json!({"repository_ids": [source.repository_id], "permissions": grant})),
    )
    .await?;
    if answer.status().as_u16() == 422 {
        return Err(ReadError::NotAuthorized(Denial::NotGranted));
    }
    let body: Value = answer.json().unwrap_or(Value::Null);
    if let Some(refusal) = classify::refusal(answer.status(), answer.headers(), &body, Utc::now()) {
        return Err(refusal);
    }
    let one_repository = match &body["repositories"] {
        Value::Null => true,
        Value::Array(repositories) => {
            matches!(repositories.as_slice(), [only] if only["id"].as_i64() == Some(source.repository_id))
        }
        _ => false,
    };
    let (token, expires_at) = checked(&body, &grant, Utc::now())
        .filter(|_| one_repository)
        .ok_or(ReadError::Unavailable)?;
    Ok(Token {
        token,
        expires_at,
        repository: source.repository_id.to_string(),
        permissions: grant,
    })
}

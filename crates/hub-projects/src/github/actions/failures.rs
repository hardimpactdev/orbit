//! What failed in one run attempt, where else it failed lately, and one rerun of it (chart
//! `docs/flows/task/publish-and-merge.mmd`). Every read binds the repository ID, run, attempt, job and head, so
//! evidence of another attempt never answers for this one. The scope and the logs come from a pull request's own run:
//! this module only reads them as bounded data and never runs or trusts what they say.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Read as _;

use chrono::{DateTime, Utc};
use laravel::http::client::reqwest::Method;
use orbit_extension::ci::{
    CiScope, FailedAttempt, FailedCheckRun, FailedJob, FailedJobsRerun, FailureHistory,
    FailureHistoryQuery, FailurePeer, FailureSignature, JobFailure, RerunOutcome,
};
use serde::Deserialize;
use serde_json::Value;

use super::{
    ActionsClient, Conclusion, Denial, JOB_PAGES, Job, MAX_LOG_TAIL, Page, Permission, ReadError,
    Repository, Result, Run, Status, failure_log, repository_client,
};

/// The scope schema this Hub reads (`tools/ci-plan/surfaces.py`, `SCOPE_VERSION`).
const SCOPE_VERSION: u32 = 1;
const SCOPE_ARTIFACT: &str = "ci-scope-v1-attempt-";
const SCOPE_FILE: &str = "scope.json";
/// The largest scope, packed or unpacked (`SCOPE_BYTES`).
const SCOPE_BYTES: usize = 256 * 1024;
/// The most job listings and job logs one history read costs.
const MAX_ATTEMPTS: usize = 60;
const MAX_LOGS: usize = 40;
/// Pages of the recent runs read; GitHub lists no more than these thousand.
const HISTORY_PAGES: usize = 10;
/// Maximum non-empty tail lines kept in [`FailedJob::excerpt`] when no structured failure is identified.
const MAX_EXCERPT_LINES: usize = 40;
/// Maximum UTF-8 bytes kept in [`FailedJob::excerpt`].
const MAX_EXCERPT_BYTES: usize = 4096;

/// The jobs `checks` names, each with everything its log says failed.
///
/// # Errors
///
/// [`ReadError::Unavailable`] when a job is not this attempt's, its head or conclusion differs, or the run moved on
/// while it was read, and any refusal.
pub async fn attempt(
    api: &str,
    repository: &Repository,
    repository_id: i64,
    head: &str,
    run_id: u64,
    checks: &[FailedCheckRun],
) -> Result<FailedAttempt> {
    let client = repository_client(api, repository, repository_id).await?;
    let id = i64::try_from(run_id).map_err(|_| ReadError::Unavailable)?;
    let run = client.run(id).await?;
    if run.head_sha != head || checks.is_empty() {
        return Err(ReadError::Unavailable);
    }
    let jobs = client.jobs(run.id, run.attempt).await?;
    let mut seen = HashSet::new();
    let mut failed = Vec::with_capacity(checks.len());
    for check in checks {
        let conclusion =
            serde_json::from_value::<Conclusion>(Value::String(check.conclusion.clone()))
                .map_err(|_| ReadError::Unavailable)?;
        let job = jobs
            .iter()
            .find(|job| u64::try_from(job.id) == Ok(check.job))
            .filter(|job| {
                job.name == check.name
                    && job.head_sha == head
                    && red(job)
                    && job.conclusion == Some(conclusion)
                    && conclusion != Conclusion::Unknown
            })
            .ok_or(ReadError::Unavailable)?;
        if !seen.insert(job.id) {
            return Err(ReadError::Unavailable);
        }
        failed.push(failed_job(&client, run.workflow_id, job).await?);
    }
    let scope = scope(&client, repository, &run).await.unwrap_or_default();
    // A rerun during the reads would mix two attempts.
    let now = client.run(run.id).await?;
    if now.attempt != run.attempt
        || now.head_sha != run.head_sha
        || (run.completed() && !now.completed())
    {
        return Err(ReadError::Unavailable);
    }
    Ok(FailedAttempt {
        run: run_id,
        attempt: run.attempt,
        workflow: run.workflow_id,
        completed: run.completed(),
        jobs: failed,
        scope,
    })
}

/// Whether a job finished anything but green or skipped, as the Checks API calls a failed run.
fn red(job: &Job) -> bool {
    job.status == Status::Completed
        && !matches!(
            job.conclusion,
            None | Some(Conclusion::Success | Conclusion::Neutral | Conclusion::Skipped)
        )
}

async fn failed_job(client: &ActionsClient, workflow: i64, job: &Job) -> Result<FailedJob> {
    let id = u64::try_from(job.id).map_err(|_| ReadError::Unavailable)?;
    // A log GitHub does not give leaves the job without an identity, which the caller must not guess.
    let log = client
        .job_log_tail(job.id, MAX_LOG_TAIL)
        .await
        .unwrap_or_default();
    let read = failure_log::read(&log);
    let excerpt = if !read.complete && read.found.is_empty() {
        diagnostic_excerpt(&log)
    } else {
        None
    };
    Ok(FailedJob {
        id,
        name: job.name.clone(),
        // The setup also fails on an action that does not exist and a checkout on a commit that is gone: only a named
        // outage is GitHub's.
        before_checkout: job.stopped_early && read.outage,
        complete: read.complete,
        failures: read
            .found
            .into_iter()
            .map(|failure| JobFailure {
                signature: signature(workflow, job, failure.suite, failure.identity),
                files: failure.files,
            })
            .collect(),
        excerpt,
    })
}

/// Bounded, redacted tail of an unidentified failure's log: up to [`MAX_EXCERPT_LINES`] non-empty
/// lines and [`MAX_EXCERPT_BYTES`] bytes. ANSI escapes, timestamps, and control characters are
/// stripped before credential redaction so no sensitive value can be reconstructed afterwards.
pub(super) fn diagnostic_excerpt(log: &str) -> Option<String> {
    let cleaned = strip_ansi(log)
        .lines()
        .map(clean_excerpt_line)
        .collect::<Vec<_>>()
        .join("\n");
    let redacted = orbit_redact::redact_credentials(&cleaned);
    let mut lines: Vec<&str> = redacted
        .lines()
        .filter(|line| !line.trim().is_empty())
        .rev()
        .take(MAX_EXCERPT_LINES)
        .collect();
    if lines.is_empty() {
        return None;
    }
    lines.reverse();
    let joined = lines.join("\n");
    if joined.len() <= MAX_EXCERPT_BYTES {
        return Some(joined);
    }
    let start = joined.ceil_char_boundary(joined.len() - MAX_EXCERPT_BYTES);
    let tail = &joined[start..];
    (!tail.trim().is_empty()).then(|| tail.to_owned())
}

/// Drops ANSI CSI and OSC escape sequences before control-character filtering and redaction.
fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            i += 1;
            continue;
        }
        out.push_str(&input[copied..i]);
        i += 1;
        if i >= bytes.len() {
            copied = i;
            break;
        }
        match bytes[i] {
            b'[' => {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            }
            b']' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            _ => {}
        }
        copied = i;
    }
    out.push_str(&input[copied..]);
    out
}

fn clean_excerpt_line(line: &str) -> String {
    let line = match line.split_once(' ') {
        Some((time, rest)) if chrono::DateTime::parse_from_rfc3339(time).is_ok() => rest,
        _ => line,
    };
    line.chars()
        .filter(|&c| !c.is_control() || c == '\t')
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn signature(workflow: i64, job: &Job, suite: String, identity: String) -> FailureSignature {
    FailureSignature {
        workflow,
        job: stable_job(&job.name),
        platform: platform(&job.labels).to_owned(),
        suite,
        identity,
    }
}

/// The job's name without the number of its shard: a test moves between `Rust tests (hub-1)` and `(hub-2)`.
fn stable_job(name: &str) -> String {
    if let Some(inner) = name.strip_suffix(')')
        && let Some((shard, number)) = inner.rsplit_once('-')
        && shard.contains('(')
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
    {
        return format!("{shard})");
    }
    name.to_owned()
}

/// The system a job ran on, whichever runner took it.
fn platform(labels: &[String]) -> &'static str {
    let named = |words: &[&str]| {
        labels.iter().any(|label| {
            let label = label.to_ascii_lowercase();
            words.iter().any(|word| label.contains(word))
        })
    };
    if named(&["macos", "xcode", "orbit-studio", "orbit-mini-vm"]) {
        "macos"
    } else if named(&["ubuntu", "linux"]) {
        "linux"
    } else {
        "unknown"
    }
}

#[derive(Deserialize)]
struct ArtifactPage {
    total_count: u64,
    artifacts: Vec<ArtifactRow>,
}

#[derive(Deserialize)]
struct ArtifactRow {
    id: i64,
    name: String,
    size_in_bytes: usize,
    expired: bool,
    workflow_run: Option<ArtifactRun>,
}

#[derive(Deserialize)]
struct ArtifactRun {
    id: i64,
    head_sha: String,
}

impl Page for ArtifactPage {
    type Row = ArtifactRow;
    fn split(self) -> (u64, Vec<ArtifactRow>) {
        (self.total_count, self.artifacts)
    }
}

/// The scope `run` published, or `None` for a run without one, such as one from before scopes, and for one that does
/// not name exactly this run. A rerun of failed jobs keeps the plan of the last attempt that planned.
///
/// # Errors
///
/// Any refusal of the listing or the download, which says nothing about whether the run has a scope.
async fn scope(
    client: &ActionsClient,
    repository: &Repository,
    run: &Run,
) -> Result<Option<CiScope>> {
    let path = format!("{}/{}/artifacts", client.runs_path(), run.id);
    let rows = client.paged::<ArtifactPage>(&path, &[], JOB_PAGES).await?;
    let mut named = BTreeMap::<u32, Vec<ArtifactRow>>::new();
    for row in rows {
        if let Some(attempt) = row
            .name
            .strip_prefix(SCOPE_ARTIFACT)
            .and_then(|attempt| attempt.parse().ok())
            .filter(|attempt| *attempt <= run.attempt)
        {
            named.entry(attempt).or_default().push(row);
        }
    }
    let Some((attempt, rows)) = named.pop_last() else {
        return Ok(None);
    };
    let [row] = rows.as_slice() else {
        return Ok(None);
    };
    let same_run = row
        .workflow_run
        .as_ref()
        .is_some_and(|named| named.id == run.id && named.head_sha == run.head_sha);
    if !same_run || row.expired || row.size_in_bytes > SCOPE_BYTES || row.id <= 0 {
        return Ok(None);
    }
    let packed = client.artifact(row.id).await?;
    let scope = unpack(&packed).and_then(|text| serde_json::from_slice::<CiScope>(&text).ok());
    let name = format!("{}/{}", repository.owner, repository.name);
    let workflow = run.path.as_deref().and_then(|path| path.split('@').next());
    Ok(scope.filter(|scope| {
        scope.version == SCOPE_VERSION
            && scope.repository.eq_ignore_ascii_case(&name)
            && workflow == Some(scope.workflow.as_str())
            && i64::try_from(scope.run) == Ok(run.id)
            && scope.attempt == attempt
            && scope.head == run.head_sha
    }))
}

/// The one expected file of a packed scope, within its bound.
fn unpack(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).ok()?;
    if archive.len() != 1 {
        return None;
    }
    let file = archive.by_index(0).ok()?;
    if file.name().ok()? != SCOPE_FILE {
        return None;
    }
    let mut text = Vec::new();
    file.take(SCOPE_BYTES as u64 + 1)
        .read_to_end(&mut text)
        .ok()?;
    (text.len() <= SCOPE_BYTES).then_some(text)
}

impl ActionsClient {
    async fn artifact(&self, id: i64) -> Result<Vec<u8>> {
        let path = format!(
            "/repositories/{}/actions/artifacts/{id}/zip",
            self.source.repository_id
        );
        let spec =
            orbit_github_api::RequestSpec::path("actions.scope", Method::GET, &self.api, &path)
                .bearer_token(&self.token)
                .installation_id(self.source.installation_id)
                .priority(orbit_github_api::Priority::Interactive)
                .follow_https_redirects(3)
                .body_limit(SCOPE_BYTES)
                .timeout(std::time::Duration::from_secs(15));
        let answer = orbit_github_api::GitHubApi::resolve_current()
            .await
            .send(spec)
            .await
            .map_err(|_| ReadError::Unavailable)?;
        if !answer.successful() {
            return Err(ReadError::Unavailable);
        }
        Ok(answer.body().to_vec())
    }
}

/// Finds `query`'s failures in the recent runs of the same workflow: pushes to the base branch and other pull
/// requests, failed attempts a rerun turned green included. It keeps nothing.
///
/// # Errors
///
/// As [`ActionsClient::recent_runs_page`] for the listing; a later refusal leaves the history incomplete.
pub async fn history(
    api: &str,
    repository: &Repository,
    repository_id: i64,
    query: &FailureHistoryQuery,
) -> Result<FailureHistory> {
    let client = repository_client(api, repository, repository_id).await?;
    let (runs, listed) = recent(&client, query.since).await?;
    let mut search = Search {
        client: &client,
        repository,
        query,
        attempts: 0,
        logs: 0,
        peers: Vec::new(),
        base_jobs: Vec::new(),
    };
    let mut complete = listed;
    for run in runs {
        let Some(pull_request) = independent(&run, query) else {
            continue;
        };
        if search.enough() {
            complete = false;
            break;
        }
        if search.run(&run, pull_request).await.is_none() {
            complete = false;
            if search.spent() {
                break;
            }
        }
    }
    Ok(FailureHistory {
        complete,
        peers: search.peers,
        base_jobs: search.base_jobs,
    })
}

/// Every run since `since`, newest first, and whether the listing ended within its bound.
async fn recent(client: &ActionsClient, since: DateTime<Utc>) -> Result<(Vec<Run>, bool)> {
    let mut runs = BTreeMap::new();
    for page in 1..=HISTORY_PAGES {
        let listed = client.recent_runs_page(since, page).await?;
        let total = usize::try_from(listed.total).map_err(|_| ReadError::Unavailable)?;
        let last = listed.runs.is_empty() || page * super::PAGE_SIZE >= total;
        runs.extend(listed.runs.into_iter().map(|run| (run.id, run)));
        if last {
            let mut runs: Vec<_> = runs.into_values().collect();
            runs.sort_by_key(|run| std::cmp::Reverse((run.created_at, run.id)));
            return Ok((runs, true));
        }
    }
    let mut runs: Vec<_> = runs.into_values().collect();
    runs.sort_by_key(|run| std::cmp::Reverse((run.created_at, run.id)));
    Ok((runs, false))
}

/// Whether `run` is other work's: `Some(None)` for a push to the base branch, `Some(Some(number))` for another pull
/// request. A run of the task itself, its reruns included, a merge group and a pull request GitHub does not name are
/// not independent.
fn independent(run: &Run, query: &FailureHistoryQuery) -> Option<Option<u64>> {
    if run.workflow_id != query.workflow
        || i64::try_from(query.run) == Ok(run.id)
        || run.head_sha == query.head.as_str()
        || run.head_branch.as_deref() == Some(query.head_branch.as_str())
        || run.created_at < query.since
    {
        return None;
    }
    match (run.event.as_str(), run.pull_requests.as_slice()) {
        ("push", _) if run.head_branch.as_deref() == Some(query.base_branch.as_str()) => Some(None),
        ("pull_request", [number]) if *number != query.pull_request => Some(Some(*number)),
        _ => None,
    }
}

struct Search<'a> {
    client: &'a ActionsClient,
    repository: &'a Repository,
    query: &'a FailureHistoryQuery,
    attempts: usize,
    logs: usize,
    peers: Vec<FailurePeer>,
    base_jobs: Vec<u64>,
}

impl Search<'_> {
    fn spent(&self) -> bool {
        self.attempts >= MAX_ATTEMPTS || self.logs >= MAX_LOGS
    }

    /// Whether the base branch's newest match of every failure is known, which settles each of them.
    fn enough(&self) -> bool {
        self.query.signatures.iter().all(|signature| {
            self.peers
                .iter()
                .any(|peer| peer.signature == *signature && peer.pull_request.is_none())
        })
    }

    /// Reads `run`'s failed attempts; `None` when one could not be read in full.
    async fn run(&mut self, run: &Run, pull_request: Option<u64>) -> Option<()> {
        let latest = run.completed()
            && !matches!(
                run.conclusion,
                Some(Conclusion::Success | Conclusion::Neutral | Conclusion::Skipped)
            );
        // An earlier attempt of a rerun is finished whatever the latest one does.
        let attempts = (1..run.attempt).chain(latest.then_some(run.attempt));
        for attempt in attempts.rev() {
            if self.spent() {
                return None;
            }
            self.attempts += 1;
            if attempt != run.attempt {
                let read = self.client.attempt(run.id, attempt).await.ok()?;
                if !read.completed() || read.head_sha != run.head_sha {
                    return None;
                }
            }
            let jobs = self.client.jobs(run.id, attempt).await.ok()?;
            for job in jobs.iter().filter(|job| red(job)) {
                self.job(run, job, pull_request).await?;
            }
        }
        Some(())
    }

    async fn job(&mut self, run: &Run, job: &Job, pull_request: Option<u64>) -> Option<()> {
        let (name, platform) = (stable_job(&job.name), platform(&job.labels));
        let wanted: BTreeSet<&FailureSignature> = self
            .query
            .signatures
            .iter()
            .filter(|signature| signature.job == name && signature.platform == platform)
            .collect();
        // The window counts from the failure, not from when its run was created.
        let Some(at) = job.completed_at.filter(|at| *at >= self.query.since) else {
            return Some(());
        };
        if wanted.is_empty() || job.head_sha != run.head_sha {
            return Some(());
        }
        if self.spent() {
            return None;
        }
        self.logs += 1;
        let read = failed_job(self.client, run.workflow_id, job).await.ok()?;
        // A log that shows only some of its failures proves neither a match nor the absence of one.
        if !read.complete {
            return None;
        }
        if pull_request.is_none() {
            self.base_jobs.push(read.id);
        }
        let found: Vec<_> = read
            .failures
            .into_iter()
            .filter(|failure| wanted.contains(&failure.signature))
            .collect();
        let mut read_scope = true;
        if !found.is_empty() {
            let scope = match pull_request {
                Some(_) => scope(self.client, self.repository, run)
                    .await
                    .unwrap_or_else(|_| {
                        read_scope = false;
                        None
                    }),
                None => None,
            };
            for failure in found {
                self.peers.push(FailurePeer {
                    signature: failure.signature,
                    files: failure.files,
                    run: u64::try_from(run.id).ok()?,
                    attempt: job.run_attempt,
                    job: read.id,
                    job_name: read.name.clone(),
                    head: run.head_sha.clone(),
                    at,
                    pull_request,
                    scope: scope.clone(),
                });
            }
        }
        // A scope that was not read may be an independent one.
        read_scope.then_some(())
    }
}

/// Runs the attributed failed jobs of one attempt again, once: the one job, or every failed job of the run when each is
/// attributed. The run is read again first; one that moved on, or whose other failed jobs would run too, sends
/// nothing. The request is never repeated here.
///
/// # Errors
///
/// Any refusal of the reads before the request, so nothing was sent.
pub async fn rerun(
    api: &str,
    repository: &Repository,
    repository_id: i64,
    rerun: &FailedJobsRerun,
) -> Result<RerunOutcome> {
    let client = repository_client(api, repository, repository_id).await?;
    let id = i64::try_from(rerun.run).map_err(|_| ReadError::Unavailable)?;
    let run = client.run(id).await?;
    let failed: BTreeSet<u64> = client
        .jobs(run.id, run.attempt)
        .await?
        .iter()
        .filter(|job| red(job))
        .filter_map(|job| u64::try_from(job.id).ok())
        .collect();
    let expected: BTreeSet<u64> = rerun.jobs.iter().chain(&rerun.summaries).copied().collect();
    if !run.completed()
        || run.attempt != rerun.attempt
        || run.head_sha != rerun.head.as_str()
        || rerun.jobs.is_empty()
        || !expected.is_subset(&failed)
    {
        return Ok(RerunOutcome::Changed);
    }
    // One job runs again alone, with the summaries that need it. More than one runs as every failed job of the run.
    if rerun.jobs.len() > 1 && failed != expected {
        return Ok(RerunOutcome::Broader);
    }
    let writer =
        match ActionsClient::connect_with(api, client.source, Permission::ActionsRerun).await {
            Ok(writer) => writer,
            Err(ReadError::NotAuthorized(_)) => return Ok(RerunOutcome::Denied),
            Err(error) => return Err(error),
        };
    let path = match rerun.jobs.as_slice() {
        [job] => format!("/repositories/{repository_id}/actions/jobs/{job}/rerun"),
        _ => format!("/repositories/{repository_id}/actions/runs/{id}/rerun-failed-jobs"),
    };
    Ok(writer.send_rerun(&path).await)
}

impl ActionsClient {
    async fn send_rerun(&self, path: &str) -> RerunOutcome {
        let spec =
            orbit_github_api::RequestSpec::path("actions.rerun", Method::POST, &self.api, path)
                .bearer_token(&self.token)
                .installation_id(self.source.installation_id)
                .priority(orbit_github_api::Priority::Critical)
                .timeout(std::time::Duration::from_secs(30));
        let answer = match orbit_github_api::GitHubApi::resolve_current()
            .await
            .send(spec)
            .await
        {
            Ok(answer) => answer,
            // Shed before it was sent, or refused by GitHub: nothing runs either way.
            Err(
                orbit_github_api::ApiError::RateLimited(_)
                | orbit_github_api::ApiError::InvalidRequest(_),
            ) => return RerunOutcome::Denied,
            Err(_) => return RerunOutcome::Unknown,
        };
        if answer.successful() {
            return RerunOutcome::Accepted;
        }
        let body: Value = answer.json().unwrap_or(Value::Null);
        match super::classify::refusal(answer.status(), answer.headers(), &body, Utc::now()) {
            Some(ReadError::NotAuthorized(denial)) => {
                let running = body["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("already running"));
                if denial == Denial::Forbidden && running {
                    return RerunOutcome::Changed;
                }
                self.cache
                    .forget_source(self.source.installation_id, self.source.repository_id);
                RerunOutcome::Denied
            }
            Some(ReadError::RateLimited(_)) => RerunOutcome::Denied,
            _ if answer.status().is_client_error() => RerunOutcome::Denied,
            _ => RerunOutcome::Unknown,
        }
    }
}

//! Observed GitHub Actions job attempts (`ci.actions_observe`, chart `docs/flows/ci/actions-observe.mmd`).
//!
//! A source is one repository the Hub observes through its GitHub App installation, keyed by
//! repository ID. Each run attempt (repository ID, run ID, run attempt) holds the run's facts, and
//! each of its jobs (plus job ID) the job's facts. Only allowlisted facts are kept: never logs,
//! step output, tokens or raw payloads.
//!
//! Facts can arrive twice, late or out of order, so every write merges by these rules:
//! - status only advances, queued then in progress then completed; a lower status is ignored as a whole,
//!   and a completed record (or any job of a completed run attempt) accepts no further change;
//! - at equal status a field an update lacks is kept, and a field both carry takes the value of the
//!   later GitHub read (`read_at`); a read no later than the stored one never replaces a set field.
//!
//! A rerun is a new run attempt with its own job IDs, so it never overwrites the earlier attempt.

use chrono::{DateTime, TimeDelta, Utc};
use laravel::db::Row;

use super::{Result, opt_time, sql, time, ts};

/// How long a finished run attempt, with its jobs, is kept after GitHub reported it `completed`.
pub const RETENTION: TimeDelta = TimeDelta::days(30);

/// GitHub's status of a run attempt or job, in the only order it may advance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
    Queued,
    InProgress,
    Completed,
}

impl Status {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "queued" => Self::Queued,
            "in_progress" => Self::InProgress,
            "completed" => Self::Completed,
            _ => return None,
        })
    }
}

/// Whether the Hub can currently read a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceState {
    /// The last read was a complete answer.
    Current,
    /// Authorization is lost or the source was never read: its records stay as last read and count as stale.
    Unknown,
    /// GitHub refused for a rate limit until `retry_after`.
    RateLimited,
}

impl SourceState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Unknown => "unknown",
            Self::RateLimited => "rate_limited",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "current" => Self::Current,
            "unknown" => Self::Unknown,
            "rate_limited" => Self::RateLimited,
            _ => return None,
        })
    }
}

/// The health and scan progress of one source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub repository_id: i64,
    pub installation_id: i64,
    pub state: SourceState,
    pub retry_after: Option<DateTime<Utc>>,
    pub last_reconciled_at: Option<DateTime<Utc>>,
    /// Recent discovery under way, as last committed with the data of the page before it.
    pub discovery: Option<Cursor>,
    /// The code of the last read GitHub refused.
    pub last_refusal_code: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// How far recent discovery got: its `created>=` bound, the next page to read, and the count and
/// newest run of the first page it began with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub since: DateTime<Utc>,
    pub page: i64,
    pub total: i64,
    pub newest_run: i64,
}

/// One source as `github:app:show` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub repository_id: i64,
    pub installation_id: i64,
    pub state: SourceState,
    pub last_reconciled_at: Option<DateTime<Utc>>,
    /// Stored run attempts GitHub has not reported `completed`.
    pub active_attempts: i64,
    pub last_refusal_code: Option<String>,
}

/// One run attempt's facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub repository_id: i64,
    pub run_id: i64,
    pub run_attempt: i64,
    pub workflow: String,
    pub head_sha: String,
    pub event: String,
    pub pull_request: Option<i64>,
    /// The run attempt's own status; `Completed` makes the attempt finished.
    pub status: Status,
    pub completed_at: Option<DateTime<Utc>>,
    /// When the Hub read these facts from GitHub.
    pub read_at: DateTime<Utc>,
}

/// One job's facts within its run attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub job_id: i64,
    pub labels: Vec<String>,
    pub status: Status,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub runner_id: Option<i64>,
    pub runner_name: Option<String>,
    pub conclusion: Option<String>,
    /// When the Hub read these facts from GitHub.
    pub read_at: DateTime<Utc>,
}

/// A run attempt and the jobs one complete read listed for it.
#[derive(Debug, Clone)]
pub struct Observed {
    pub attempt: Attempt,
    pub jobs: Vec<Job>,
}

/// Where recent discovery stands after a write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Discovery {
    #[default]
    Unchanged,
    /// Under way, with the cursor's page the next one to read.
    At(Cursor),
    /// Finished: no discovery is under way.
    Done,
}

/// What a complete read says about its source, written in the same transaction as the facts it read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    /// Set when this write ends a complete reconciliation of the source.
    pub reconciled_at: Option<DateTime<Utc>>,
    pub discovery: Discovery,
}

/// Starts observing a source, or updates its installation. A new source is `unknown` until its first complete read.
pub async fn add_source(
    repository_id: i64,
    installation_id: i64,
    now: DateTime<Utc>,
) -> Result<()> {
    sql(
        "INSERT INTO ci_actions_sources (repository_id, installation_id, state, updated_at)
         VALUES (?1, ?2, 'unknown', ?3)
         ON CONFLICT (repository_id) DO UPDATE SET installation_id = excluded.installation_id,
            updated_at = excluded.updated_at
         WHERE installation_id != excluded.installation_id",
    )?
    .bind(repository_id)
    .bind(installation_id)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Stops observing a source and removes its records, and only its records.
pub async fn remove_source(repository_id: i64) -> Result<()> {
    super::transaction(async |_| {
        sql("DELETE FROM ci_actions_jobs WHERE repository_id = ?1")?
            .bind(repository_id)
            .update()
            .await?;
        sql("DELETE FROM ci_actions_attempts WHERE repository_id = ?1")?
            .bind(repository_id)
            .update()
            .await?;
        sql("DELETE FROM ci_actions_sources WHERE repository_id = ?1")?
            .bind(repository_id)
            .update()
            .await?;
        Ok(())
    })
    .await
}

/// Marks a source `unknown` after authorization was lost, with the refusal's `code`; its facts stay
/// as last read.
pub async fn mark_unknown(repository_id: i64, code: &str, now: DateTime<Utc>) -> Result<()> {
    set_state(repository_id, SourceState::Unknown, None, code, now).await
}

/// Marks a source `rate_limited` until `retry_after`, with the refusal's `code`; no fact changes.
pub async fn mark_rate_limited(
    repository_id: i64,
    retry_after: DateTime<Utc>,
    code: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    set_state(
        repository_id,
        SourceState::RateLimited,
        Some(retry_after),
        code,
        now,
    )
    .await
}

async fn set_state(
    repository_id: i64,
    state: SourceState,
    retry_after: Option<DateTime<Utc>>,
    code: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let changed = sql(
        "UPDATE ci_actions_sources SET state = ?2, retry_after = ?3, last_refusal_code = ?4,
            updated_at = ?5
         WHERE repository_id = ?1",
    )?
    .bind(repository_id)
    .bind(state.as_str())
    .bind(retry_after.map(ts))
    .bind(code)
    .bind(ts(now))
    .update()
    .await?;
    if changed == 0 {
        return Err(unknown_source(repository_id));
    }
    Ok(())
}

fn unknown_source(repository_id: i64) -> laravel::Error {
    laravel::Error::msg(format!(
        "repository {repository_id} is not an Actions source"
    ))
}

/// Stores what one complete read of `repository_id` returned, marks the source `current` and
/// applies `progress`, all in one transaction: when any part fails, nothing changes.
pub async fn record(
    repository_id: i64,
    observed: &[Observed],
    progress: &Progress,
    now: DateTime<Utc>,
) -> Result<()> {
    let cursor = match progress.discovery {
        Discovery::At(cursor) => Some(cursor),
        _ => None,
    };
    super::transaction(async |_| {
        let changed = sql(
            "UPDATE ci_actions_sources SET state = 'current', retry_after = NULL,
                last_reconciled_at = COALESCE(?2, last_reconciled_at),
                discovery_since = CASE ?3 WHEN 0 THEN discovery_since ELSE ?4 END,
                discovery_page = CASE ?3 WHEN 0 THEN discovery_page ELSE ?5 END,
                discovery_total = CASE ?3 WHEN 0 THEN discovery_total ELSE ?6 END,
                discovery_newest = CASE ?3 WHEN 0 THEN discovery_newest ELSE ?7 END,
                updated_at = ?8
             WHERE repository_id = ?1",
        )?
        .bind(repository_id)
        .bind(progress.reconciled_at.map(ts))
        .bind(i64::from(progress.discovery != Discovery::Unchanged))
        .bind(cursor.map(|c| ts(c.since)))
        .bind(cursor.map(|c| c.page))
        .bind(cursor.map(|c| c.total))
        .bind(cursor.map(|c| c.newest_run))
        .bind(ts(now))
        .update()
        .await?;
        if changed == 0 {
            return Err(unknown_source(repository_id));
        }
        for Observed { attempt, jobs } in observed {
            if attempt.repository_id != repository_id {
                return Err(laravel::Error::msg(format!(
                    "run {} names repository {}, not source {repository_id}",
                    attempt.run_id, attempt.repository_id
                )));
            }
            store_attempt(attempt, jobs).await?;
        }
        Ok(())
    })
    .await
}

async fn store_attempt(incoming: &Attempt, jobs: &[Job]) -> Result<()> {
    let stored = attempt(
        incoming.repository_id,
        incoming.run_id,
        incoming.run_attempt,
    )
    .await?;
    if stored
        .as_ref()
        .is_some_and(|stored| stored.status == Status::Completed)
    {
        return Ok(());
    }
    if let Some(merged) = merge_attempt(stored.as_ref(), incoming) {
        sql(
            "INSERT INTO ci_actions_attempts (repository_id, run_id, run_attempt, workflow,
                head_sha, event, pull_request, status, completed_at, read_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (repository_id, run_id, run_attempt) DO UPDATE SET
                workflow = excluded.workflow, head_sha = excluded.head_sha, event = excluded.event,
                pull_request = excluded.pull_request, status = excluded.status,
                completed_at = excluded.completed_at, read_at = excluded.read_at",
        )?
        .bind(merged.repository_id)
        .bind(merged.run_id)
        .bind(merged.run_attempt)
        .bind(&merged.workflow)
        .bind(&merged.head_sha)
        .bind(&merged.event)
        .bind(merged.pull_request)
        .bind(merged.status.as_str())
        .bind(merged.completed_at.map(ts))
        .bind(ts(merged.read_at))
        .update()
        .await?;
    }
    for incoming_job in jobs {
        let stored = job(
            incoming.repository_id,
            incoming.run_id,
            incoming.run_attempt,
            incoming_job.job_id,
        )
        .await?;
        let Some(merged) = merge_job(stored.as_ref(), incoming_job) else {
            continue;
        };
        let labels = serde_json::to_string(&merged.labels)
            .map_err(|err| laravel::Error::msg(format!("job labels: {err}")))?;
        sql("INSERT INTO ci_actions_jobs (repository_id, run_id, run_attempt, job_id, labels,
                status, created_at, started_at, completed_at, runner_id, runner_name, conclusion, read_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT (repository_id, run_id, run_attempt, job_id) DO UPDATE SET
                labels = excluded.labels, status = excluded.status, created_at = excluded.created_at,
                started_at = excluded.started_at, completed_at = excluded.completed_at,
                runner_id = excluded.runner_id, runner_name = excluded.runner_name,
                conclusion = excluded.conclusion, read_at = excluded.read_at")?
        .bind(incoming.repository_id)
        .bind(incoming.run_id)
        .bind(incoming.run_attempt)
        .bind(merged.job_id)
        .bind(labels)
        .bind(merged.status.as_str())
        .bind(ts(merged.created_at))
        .bind(merged.started_at.map(ts))
        .bind(merged.completed_at.map(ts))
        .bind(merged.runner_id)
        .bind(&merged.runner_name)
        .bind(&merged.conclusion)
        .bind(ts(merged.read_at))
        .update()
        .await?;
    }
    Ok(())
}

/// How an update relates to the stored record: `None` when it is ignored as a whole, else
/// whether its set fields replace the stored ones, and the read time the result carries.
fn order(
    stored: Option<(Status, DateTime<Utc>)>,
    incoming: (Status, DateTime<Utc>),
) -> Option<(bool, DateTime<Utc>)> {
    let Some((status, read_at)) = stored else {
        return Some((true, incoming.1));
    };
    if status == Status::Completed || incoming.0 < status {
        None
    } else if incoming.0 > status {
        Some((true, incoming.1))
    } else {
        Some((incoming.1 > read_at, incoming.1.max(read_at)))
    }
}

/// A set field is never cleared; when both are set, `replace` decides.
fn pick<T: Clone>(stored: Option<&T>, incoming: Option<&T>, replace: bool) -> Option<T> {
    match (stored, incoming) {
        (Some(_), Some(incoming)) if replace => Some(incoming.clone()),
        (Some(stored), _) => Some(stored.clone()),
        (None, incoming) => incoming.cloned(),
    }
}

fn merge_attempt(stored: Option<&Attempt>, incoming: &Attempt) -> Option<Attempt> {
    let (replace, read_at) = order(
        stored.map(|s| (s.status, s.read_at)),
        (incoming.status, incoming.read_at),
    )?;
    let Some(stored) = stored else {
        return Some(incoming.clone());
    };
    let text = |s: &String, i: &String| if replace { i.clone() } else { s.clone() };
    let merged = Attempt {
        repository_id: stored.repository_id,
        run_id: stored.run_id,
        run_attempt: stored.run_attempt,
        workflow: text(&stored.workflow, &incoming.workflow),
        head_sha: text(&stored.head_sha, &incoming.head_sha),
        event: text(&stored.event, &incoming.event),
        pull_request: pick(
            stored.pull_request.as_ref(),
            incoming.pull_request.as_ref(),
            replace,
        ),
        status: stored.status.max(incoming.status),
        completed_at: pick(
            stored.completed_at.as_ref(),
            incoming.completed_at.as_ref(),
            replace,
        ),
        read_at,
    };
    (merged != *stored).then_some(merged)
}

fn merge_job(stored: Option<&Job>, incoming: &Job) -> Option<Job> {
    let (replace, read_at) = order(
        stored.map(|s| (s.status, s.read_at)),
        (incoming.status, incoming.read_at),
    )?;
    let Some(stored) = stored else {
        return Some(incoming.clone());
    };
    let labels = |job: &Job| (!job.labels.is_empty()).then(|| job.labels.clone());
    let merged = Job {
        job_id: stored.job_id,
        labels: pick(labels(stored).as_ref(), labels(incoming).as_ref(), replace)
            .unwrap_or_default(),
        status: stored.status.max(incoming.status),
        created_at: if replace {
            incoming.created_at
        } else {
            stored.created_at
        },
        started_at: pick(
            stored.started_at.as_ref(),
            incoming.started_at.as_ref(),
            replace,
        ),
        completed_at: pick(
            stored.completed_at.as_ref(),
            incoming.completed_at.as_ref(),
            replace,
        ),
        runner_id: pick(
            stored.runner_id.as_ref(),
            incoming.runner_id.as_ref(),
            replace,
        ),
        runner_name: pick(
            stored.runner_name.as_ref(),
            incoming.runner_name.as_ref(),
            replace,
        ),
        conclusion: pick(
            stored.conclusion.as_ref(),
            incoming.conclusion.as_ref(),
            replace,
        ),
        read_at,
    };
    (merged != *stored).then_some(merged)
}

/// Removes a run GitHub answered `404` for while its source was readable, with all its attempts.
pub async fn remove_run(repository_id: i64, run_id: i64) -> Result<()> {
    super::transaction(async |_| {
        sql("DELETE FROM ci_actions_jobs WHERE repository_id = ?1 AND run_id = ?2")?
            .bind(repository_id)
            .bind(run_id)
            .update()
            .await?;
        sql("DELETE FROM ci_actions_attempts WHERE repository_id = ?1 AND run_id = ?2")?
            .bind(repository_id)
            .bind(run_id)
            .update()
            .await?;
        Ok(())
    })
    .await
}

/// Removes run attempts, with their jobs, that GitHub reported `completed` at least
/// [`RETENTION`] before `now`. Active attempts are always kept. Returns the attempts removed.
pub async fn sweep(now: DateTime<Utc>) -> Result<u64> {
    let cutoff = ts(now - RETENTION);
    super::transaction(async |_| {
        sql(
            "DELETE FROM ci_actions_jobs WHERE (repository_id, run_id, run_attempt) IN (
                SELECT repository_id, run_id, run_attempt FROM ci_actions_attempts
                WHERE status = 'completed' AND completed_at <= ?1)",
        )?
        .bind(&cutoff)
        .update()
        .await?;
        sql("DELETE FROM ci_actions_attempts WHERE status = 'completed' AND completed_at <= ?1")?
            .bind(&cutoff)
            .update()
            .await
    })
    .await
}

pub async fn source(repository_id: i64) -> Result<Option<Source>> {
    let Some(r) = sql("SELECT repository_id, installation_id, state, retry_after,
            last_reconciled_at, discovery_since, discovery_page, updated_at, last_refusal_code,
            discovery_total, discovery_newest
         FROM ci_actions_sources WHERE repository_id = ?1")?
    .bind(repository_id)
    .select_one()
    .await?
    else {
        return Ok(None);
    };
    let state: String = r.try_get(2)?;
    let since = opt_time(&r, 5)?;
    let page: Option<i64> = r.try_get(6)?;
    let total: Option<i64> = r.try_get(9)?;
    let newest: Option<i64> = r.try_get(10)?;
    Ok(Some(Source {
        repository_id: r.try_get(0)?,
        installation_id: r.try_get(1)?,
        state: source_state(&state)?,
        retry_after: opt_time(&r, 3)?,
        last_reconciled_at: opt_time(&r, 4)?,
        discovery: match (since, page, total, newest) {
            (Some(since), Some(page), Some(total), Some(newest_run)) => Some(Cursor {
                since,
                page,
                total,
                newest_run,
            }),
            _ => None,
        },
        last_refusal_code: r.try_get(8)?,
        updated_at: time(&r, 7)?,
    }))
}

fn source_state(raw: &str) -> Result<SourceState> {
    SourceState::parse(raw)
        .ok_or_else(|| laravel::Error::msg(format!("unknown source state {raw:?}")))
}

/// Every source with its count of active attempts, by repository ID.
pub async fn summaries() -> Result<Vec<Summary>> {
    sql(
        "SELECT s.repository_id, s.installation_id, s.state, s.last_reconciled_at,
            s.last_refusal_code,
            (SELECT COUNT(*) FROM ci_actions_attempts a
             WHERE a.repository_id = s.repository_id AND a.status != 'completed')
         FROM ci_actions_sources s ORDER BY s.repository_id",
    )?
    .select()
    .await?
    .iter()
    .map(|r| {
        let state: String = r.try_get(2)?;
        Ok(Summary {
            repository_id: r.try_get(0)?,
            installation_id: r.try_get(1)?,
            state: source_state(&state)?,
            last_reconciled_at: opt_time(r, 3)?,
            last_refusal_code: r.try_get(4)?,
            active_attempts: r.try_get(5)?,
        })
    })
    .collect()
}

macro_rules! attempt_columns {
    () => {
        "repository_id, run_id, run_attempt, workflow, head_sha, event, pull_request, status, \
         completed_at, read_at"
    };
}

fn status(r: &Row, i: usize) -> Result<Status> {
    let raw: String = r.try_get(i)?;
    Status::parse(&raw)
        .ok_or_else(|| laravel::Error::msg(format!("unknown Actions status {raw:?}")))
}

fn decode_attempt(r: &Row) -> Result<Attempt> {
    Ok(Attempt {
        repository_id: r.try_get(0)?,
        run_id: r.try_get(1)?,
        run_attempt: r.try_get(2)?,
        workflow: r.try_get(3)?,
        head_sha: r.try_get(4)?,
        event: r.try_get(5)?,
        pull_request: r.try_get(6)?,
        status: status(r, 7)?,
        completed_at: opt_time(r, 8)?,
        read_at: time(r, 9)?,
    })
}

pub async fn attempt(repository_id: i64, run_id: i64, run_attempt: i64) -> Result<Option<Attempt>> {
    sql(concat!(
        "SELECT ",
        attempt_columns!(),
        " FROM ci_actions_attempts WHERE repository_id = ?1 AND run_id = ?2 AND run_attempt = ?3"
    ))?
    .bind(repository_id)
    .bind(run_id)
    .bind(run_attempt)
    .select_one()
    .await?
    .as_ref()
    .map(decode_attempt)
    .transpose()
}

/// A source's run attempts GitHub has not reported `completed`, oldest run first.
pub async fn active_attempts(repository_id: i64) -> Result<Vec<Attempt>> {
    sql(concat!(
        "SELECT ",
        attempt_columns!(),
        " FROM ci_actions_attempts WHERE repository_id = ?1 AND status != 'completed'
          ORDER BY run_id, run_attempt"
    ))?
    .bind(repository_id)
    .select()
    .await?
    .iter()
    .map(decode_attempt)
    .collect()
}

macro_rules! job_columns {
    () => {
        "job_id, labels, status, created_at, started_at, completed_at, runner_id, runner_name, \
         conclusion, read_at"
    };
}

fn decode_job(r: &Row) -> Result<Job> {
    let labels: String = r.try_get(1)?;
    Ok(Job {
        job_id: r.try_get(0)?,
        labels: serde_json::from_str(&labels)
            .map_err(|err| laravel::Error::msg(format!("job labels: {err}")))?,
        status: status(r, 2)?,
        created_at: time(r, 3)?,
        started_at: opt_time(r, 4)?,
        completed_at: opt_time(r, 5)?,
        runner_id: r.try_get(6)?,
        runner_name: r.try_get(7)?,
        conclusion: r.try_get(8)?,
        read_at: time(r, 9)?,
    })
}

pub async fn job(
    repository_id: i64,
    run_id: i64,
    run_attempt: i64,
    job_id: i64,
) -> Result<Option<Job>> {
    sql(concat!(
        "SELECT ",
        job_columns!(),
        " FROM ci_actions_jobs
          WHERE repository_id = ?1 AND run_id = ?2 AND run_attempt = ?3 AND job_id = ?4"
    ))?
    .bind(repository_id)
    .bind(run_id)
    .bind(run_attempt)
    .bind(job_id)
    .select_one()
    .await?
    .as_ref()
    .map(decode_job)
    .transpose()
}

/// The jobs stored for one run attempt, by job ID.
pub async fn jobs(repository_id: i64, run_id: i64, run_attempt: i64) -> Result<Vec<Job>> {
    sql(concat!(
        "SELECT ",
        job_columns!(),
        " FROM ci_actions_jobs WHERE repository_id = ?1 AND run_id = ?2 AND run_attempt = ?3
          ORDER BY job_id"
    ))?
    .bind(repository_id)
    .bind(run_id)
    .bind(run_attempt)
    .select()
    .await?
    .iter()
    .map(decode_job)
    .collect()
}

/// The most jobs [`recent_jobs`] lists.
pub const RECENT_JOBS_LIMIT: i64 = 200;

/// One stored job with the facts of its run attempt, as `ci:inventory` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedJob {
    pub repository_id: i64,
    pub run_id: i64,
    pub run_attempt: i64,
    pub job_id: i64,
    pub workflow: String,
    pub head_sha: String,
    pub event: String,
    pub pull_request: Option<i64>,
    pub labels: Vec<String>,
    pub status: Status,
    pub conclusion: Option<String>,
    pub runner_id: Option<i64>,
    pub runner_name: Option<String>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub read_at: DateTime<Utc>,
}

/// Every job GitHub has not reported `completed`, however old, and every job completed at or after `since` (by its
/// creation when GitHub gave no completion time), at most [`RECENT_JOBS_LIMIT`]. Active jobs come first, so the limit
/// never drops one for a finished job; each group is ordered by its latest activity (completion, start, creation),
/// newest first, then by job ID. A job whose stored labels do not read as a list of strings lists none.
pub async fn recent_jobs(since: DateTime<Utc>) -> Result<Vec<ListedJob>> {
    sql("SELECT j.repository_id, j.run_id, j.run_attempt, j.job_id, a.workflow, a.head_sha, a.event,
            a.pull_request, j.labels, j.status, j.conclusion, j.runner_id, j.runner_name, j.created_at,
            j.started_at, j.completed_at, j.read_at
         FROM ci_actions_jobs j
         JOIN ci_actions_attempts a ON a.repository_id = j.repository_id AND a.run_id = j.run_id
            AND a.run_attempt = j.run_attempt
         WHERE j.status != 'completed' OR COALESCE(j.completed_at, j.created_at) >= ?1
         ORDER BY j.status = 'completed',
            COALESCE(j.completed_at, j.started_at, j.created_at) DESC, j.job_id DESC
         LIMIT ?2")?
    .bind(ts(since))
    .bind(RECENT_JOBS_LIMIT)
    .select()
    .await?
    .iter()
    .map(|r| {
        let labels: String = r.try_get(8)?;
        Ok(ListedJob {
            repository_id: r.try_get(0)?,
            run_id: r.try_get(1)?,
            run_attempt: r.try_get(2)?,
            job_id: r.try_get(3)?,
            workflow: r.try_get(4)?,
            head_sha: r.try_get(5)?,
            event: r.try_get(6)?,
            pull_request: r.try_get(7)?,
            labels: serde_json::from_str(&labels).unwrap_or_default(),
            status: status(r, 9)?,
            conclusion: r.try_get(10)?,
            runner_id: r.try_get(11)?,
            runner_name: r.try_get(12)?,
            created_at: time(r, 13)?,
            started_at: opt_time(r, 14)?,
            completed_at: opt_time(r, 15)?,
            read_at: time(r, 16)?,
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[laravel::test(app = crate::testing::testing)]
    async fn recent_jobs_keep_active_jobs_and_jobs_completed_in_the_window() {
        sources().await;
        let day = 24 * 60;
        let job = |job_id: i64, created: i64, completed: Option<i64>| {
            let base = Job {
                created_at: at(created),
                ..assigned(job_id, 5, 2)
            };
            match completed {
                Some(minute) => Job {
                    status: Status::Completed,
                    completed_at: Some(at(minute)),
                    conclusion: Some("success".into()),
                    ..base
                },
                None => base,
            }
        };
        // An old attempt still running: its active job stays however old; of its two finished jobs, the one created
        // 25 hours ago but completed an hour ago stays, the one completed 25 hours ago does not.
        store(
            run(ORBIT, 1, 1, Status::InProgress, 2),
            vec![
                job(10, -3 * day, None),
                job(11, -3 * day, Some(-day - 60)),
                job(12, -day - 60, Some(-60)),
            ],
        )
        .await;
        // A recent completed run attempt stays.
        store(
            run(ORBIT, 2, 1, Status::Completed, 3),
            vec![completed(20, 6, 3)],
        )
        .await;
        sql("UPDATE ci_actions_jobs SET labels = 'not json' WHERE job_id = 20")
            .unwrap()
            .statement()
            .await
            .unwrap();

        let listed = recent_jobs(at(-day)).await.unwrap();
        let ids: Vec<_> = listed.iter().map(|j| j.job_id).collect();
        assert_eq!(
            ids,
            vec![10, 20, 12],
            "active first, then latest completion first"
        );
        assert_eq!(listed[0].status, Status::InProgress);
        assert_eq!(listed[0].labels, vec!["self-hosted", "orbit"]);
        assert_eq!(listed[0].runner_name.as_deref(), Some("orbit-runner-5"));
        assert_eq!(listed[1].workflow, "CI");
        assert_eq!(listed[1].pull_request, Some(264));
        assert_eq!(listed[1].status, Status::Completed);
        assert!(listed[1].labels.is_empty(), "malformed labels list none");
        assert_eq!(listed[2].completed_at, Some(at(-60)));
    }

    const ORBIT: i64 = 1_486_801_149;
    const INSTALLATION: i64 = 164_772_419;
    const OTHER: i64 = 42;

    fn at(minute: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-16T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + TimeDelta::minutes(minute)
    }

    fn run(
        repository_id: i64,
        run_id: i64,
        run_attempt: i64,
        status: Status,
        read: i64,
    ) -> Attempt {
        Attempt {
            repository_id,
            run_id,
            run_attempt,
            workflow: "CI".into(),
            head_sha: "0123456789abcdef0123456789abcdef01234567".into(),
            event: "pull_request".into(),
            pull_request: Some(264),
            status,
            completed_at: (status == Status::Completed).then(|| at(read)),
            read_at: at(read),
        }
    }

    fn queued(job_id: i64, read: i64) -> Job {
        Job {
            job_id,
            labels: vec!["self-hosted".into(), "orbit".into()],
            status: Status::Queued,
            created_at: at(0),
            started_at: None,
            completed_at: None,
            runner_id: None,
            runner_name: None,
            conclusion: None,
            read_at: at(read),
        }
    }

    fn assigned(job_id: i64, runner: i64, read: i64) -> Job {
        Job {
            status: Status::InProgress,
            started_at: Some(at(1)),
            runner_id: Some(runner),
            runner_name: Some(format!("orbit-runner-{runner}")),
            ..queued(job_id, read)
        }
    }

    fn completed(job_id: i64, runner: i64, read: i64) -> Job {
        Job {
            status: Status::Completed,
            completed_at: Some(at(read)),
            conclusion: Some("success".into()),
            ..assigned(job_id, runner, read)
        }
    }

    async fn store(attempt: Attempt, jobs: Vec<Job>) {
        record(
            attempt.repository_id,
            &[Observed { attempt, jobs }],
            &Progress::default(),
            at(100),
        )
        .await
        .unwrap();
    }

    async fn sources() {
        add_source(ORBIT, INSTALLATION, at(0)).await.unwrap();
        add_source(OTHER, INSTALLATION, at(0)).await.unwrap();
    }

    async fn stored_job(run_id: i64, run_attempt: i64, job_id: i64) -> Job {
        job(ORBIT, run_id, run_attempt, job_id)
            .await
            .unwrap()
            .unwrap()
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn insert_stores_attempt_jobs_and_marks_the_source_current() {
        sources().await;
        assert_eq!(
            source(ORBIT).await.unwrap().unwrap().state,
            SourceState::Unknown
        );
        let observed = run(ORBIT, 7, 1, Status::InProgress, 2);
        store(observed.clone(), vec![queued(70, 2), assigned(71, 5, 2)]).await;

        assert_eq!(attempt(ORBIT, 7, 1).await.unwrap(), Some(observed));
        assert_eq!(
            jobs(ORBIT, 7, 1).await.unwrap(),
            vec![queued(70, 2), assigned(71, 5, 2)]
        );
        assert_eq!(active_attempts(ORBIT).await.unwrap().len(), 1);
        let source = source(ORBIT).await.unwrap().unwrap();
        assert_eq!(source.state, SourceState::Current);
        assert_eq!(source.installation_id, INSTALLATION);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn exact_duplicate_changes_nothing() {
        sources().await;
        store(
            run(ORBIT, 7, 1, Status::InProgress, 2),
            vec![assigned(71, 5, 2)],
        )
        .await;
        let before = (
            attempt(ORBIT, 7, 1).await.unwrap(),
            jobs(ORBIT, 7, 1).await.unwrap(),
        );
        store(
            run(ORBIT, 7, 1, Status::InProgress, 2),
            vec![assigned(71, 5, 2)],
        )
        .await;
        assert_eq!(
            (
                attempt(ORBIT, 7, 1).await.unwrap(),
                jobs(ORBIT, 7, 1).await.unwrap()
            ),
            before
        );
        let count = db::sql("SELECT COUNT(*) FROM ci_actions_jobs")
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap();
        assert_eq!(count, Some(1));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn late_queued_after_assigned_is_ignored() {
        sources().await;
        store(
            run(ORBIT, 7, 1, Status::InProgress, 2),
            vec![assigned(71, 5, 2)],
        )
        .await;
        // Read later, but a lower status: ignored as a whole, the runner stays assigned.
        store(run(ORBIT, 7, 1, Status::Queued, 3), vec![queued(71, 3)]).await;
        assert_eq!(stored_job(7, 1, 71).await, assigned(71, 5, 2));
        assert_eq!(
            attempt(ORBIT, 7, 1).await.unwrap().unwrap().status,
            Status::InProgress
        );

        // At equal status an update lacking the runner and start time never clears them.
        let lacking = Job {
            started_at: None,
            runner_id: None,
            runner_name: None,
            ..assigned(71, 5, 4)
        };
        store(run(ORBIT, 7, 1, Status::InProgress, 4), vec![lacking]).await;
        assert_eq!(stored_job(7, 1, 71).await, assigned(71, 5, 4));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn late_in_progress_after_completed_is_ignored() {
        sources().await;
        store(
            run(ORBIT, 7, 1, Status::InProgress, 2),
            vec![completed(71, 5, 3)],
        )
        .await;
        store(
            run(ORBIT, 7, 1, Status::InProgress, 4),
            vec![assigned(71, 6, 4)],
        )
        .await;
        assert_eq!(stored_job(7, 1, 71).await, completed(71, 5, 3));

        // A completed run attempt accepts no further change, its jobs included.
        store(
            run(ORBIT, 7, 1, Status::Completed, 5),
            vec![completed(70, 5, 5)],
        )
        .await;
        store(run(ORBIT, 7, 1, Status::InProgress, 6), vec![queued(72, 6)]).await;
        let late = Attempt {
            pull_request: Some(999),
            ..run(ORBIT, 7, 1, Status::Completed, 7)
        };
        store(late, vec![completed(70, 6, 7)]).await;
        assert_eq!(
            attempt(ORBIT, 7, 1).await.unwrap(),
            Some(run(ORBIT, 7, 1, Status::Completed, 5))
        );
        assert_eq!(
            jobs(ORBIT, 7, 1).await.unwrap(),
            vec![completed(70, 5, 5), completed(71, 5, 3)]
        );
        assert!(active_attempts(ORBIT).await.unwrap().is_empty());
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn conflicting_values_at_equal_status_converge_in_both_arrival_orders() {
        sources().await;
        // The earlier read knows the pull request and runner 5; the later read has no pull
        // request but names runner 6 for the same job.
        let earlier = (run(ORBIT, 1, 1, Status::InProgress, 2), assigned(10, 5, 2));
        let later = (
            Attempt {
                pull_request: None,
                ..run(ORBIT, 1, 1, Status::InProgress, 3)
            },
            assigned(10, 6, 3),
        );
        let mut finals = Vec::new();
        for (run_id, order) in [(1, [&earlier, &later]), (2, [&later, &earlier])] {
            for (attempt, job) in order {
                let attempt = Attempt {
                    run_id,
                    ..attempt.clone()
                };
                store(attempt, vec![job.clone()]).await;
            }
            let attempt = attempt(ORBIT, run_id, 1).await.unwrap().unwrap();
            finals.push((
                Attempt {
                    run_id: 0,
                    ..attempt
                },
                jobs(ORBIT, run_id, 1).await.unwrap(),
            ));
        }
        assert_eq!(finals[0], finals[1]);
        let (attempt, jobs) = &finals[0];
        assert_eq!(attempt.pull_request, Some(264));
        assert_eq!(attempt.read_at, at(3));
        assert_eq!(jobs, &vec![assigned(10, 6, 3)]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn rerun_is_stored_as_a_new_attempt() {
        sources().await;
        store(
            run(ORBIT, 7, 1, Status::Completed, 3),
            vec![completed(71, 5, 3)],
        )
        .await;
        store(
            run(ORBIT, 7, 2, Status::InProgress, 4),
            vec![assigned(81, 6, 4)],
        )
        .await;
        assert_eq!(
            attempt(ORBIT, 7, 1).await.unwrap(),
            Some(run(ORBIT, 7, 1, Status::Completed, 3))
        );
        assert_eq!(jobs(ORBIT, 7, 1).await.unwrap(), vec![completed(71, 5, 3)]);
        assert_eq!(jobs(ORBIT, 7, 2).await.unwrap(), vec![assigned(81, 6, 4)]);
        let active = active_attempts(ORBIT).await.unwrap();
        assert_eq!(
            active
                .iter()
                .map(|a| (a.run_id, a.run_attempt))
                .collect::<Vec<_>>(),
            vec![(7, 2)]
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn retention_sweep_removes_attempts_finished_30_days_ago_only() {
        sources().await;
        let now = at(0) + RETENTION;
        let finished = |run_id: i64, finished_at: DateTime<Utc>| Attempt {
            completed_at: Some(finished_at),
            ..run(ORBIT, run_id, 1, Status::Completed, 0)
        };
        store(finished(1, now - RETENTION), vec![completed(10, 5, 0)]).await;
        store(
            finished(2, now - TimeDelta::days(29)),
            vec![completed(20, 5, 0)],
        )
        .await;
        // Active however old, and whatever its listed jobs show.
        store(
            run(ORBIT, 3, 1, Status::InProgress, -60 * 24 * 90),
            vec![completed(30, 5, 0)],
        )
        .await;

        assert_eq!(sweep(now).await.unwrap(), 1);
        assert_eq!(attempt(ORBIT, 1, 1).await.unwrap(), None);
        assert!(jobs(ORBIT, 1, 1).await.unwrap().is_empty());
        assert!(attempt(ORBIT, 2, 1).await.unwrap().is_some());
        assert_eq!(jobs(ORBIT, 2, 1).await.unwrap().len(), 1);
        assert!(attempt(ORBIT, 3, 1).await.unwrap().is_some());
        assert_eq!(jobs(ORBIT, 3, 1).await.unwrap().len(), 1);
        assert_eq!(sweep(now).await.unwrap(), 0);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn removing_a_source_removes_only_its_records() {
        sources().await;
        store(
            run(ORBIT, 7, 1, Status::InProgress, 2),
            vec![assigned(71, 5, 2)],
        )
        .await;
        store(
            run(OTHER, 7, 1, Status::InProgress, 2),
            vec![assigned(71, 5, 2)],
        )
        .await;
        remove_source(OTHER).await.unwrap();

        assert_eq!(source(OTHER).await.unwrap(), None);
        assert_eq!(attempt(OTHER, 7, 1).await.unwrap(), None);
        assert!(jobs(OTHER, 7, 1).await.unwrap().is_empty());
        assert!(source(ORBIT).await.unwrap().is_some());
        assert!(attempt(ORBIT, 7, 1).await.unwrap().is_some());
        assert_eq!(jobs(ORBIT, 7, 1).await.unwrap(), vec![assigned(71, 5, 2)]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn health_and_progress_commit_with_their_data_or_not_at_all() {
        sources().await;
        mark_rate_limited(ORBIT, at(30), "github.rate_limited", at(10))
            .await
            .unwrap();
        let limited = source(ORBIT).await.unwrap().unwrap();
        assert_eq!(limited.state, SourceState::RateLimited);
        assert_eq!(limited.retry_after, Some(at(30)));

        let cursor = Cursor {
            since: at(-1440),
            page: 3,
            total: 250,
            newest_run: 9,
        };
        let progress = Progress {
            reconciled_at: Some(at(40)),
            discovery: Discovery::At(cursor),
        };
        // A job the database refuses (job ID 0) fails the whole write: no attempt, no job,
        // and the source's health and progress stay as they were.
        let refused = Observed {
            attempt: run(ORBIT, 7, 1, Status::InProgress, 40),
            jobs: vec![assigned(71, 5, 40), queued(0, 40)],
        };
        assert!(record(ORBIT, &[refused], &progress, at(40)).await.is_err());
        assert_eq!(attempt(ORBIT, 7, 1).await.unwrap(), None);
        assert!(jobs(ORBIT, 7, 1).await.unwrap().is_empty());
        assert_eq!(source(ORBIT).await.unwrap(), Some(limited.clone()));

        // A caller's transaction that fails after the write rolls both back too.
        let failed = db::transaction(async |_| {
            let observed = Observed {
                attempt: run(ORBIT, 7, 1, Status::InProgress, 40),
                jobs: vec![assigned(71, 5, 40)],
            };
            record(ORBIT, &[observed], &progress, at(40)).await?;
            Err::<(), _>(laravel::Error::msg("later step failed"))
        })
        .await;
        assert!(failed.is_err());
        assert_eq!(attempt(ORBIT, 7, 1).await.unwrap(), None);
        assert_eq!(source(ORBIT).await.unwrap(), Some(limited));

        // The same write succeeding stores data, health and progress together.
        let observed = Observed {
            attempt: run(ORBIT, 7, 1, Status::InProgress, 40),
            jobs: vec![assigned(71, 5, 40)],
        };
        record(ORBIT, &[observed], &progress, at(40)).await.unwrap();
        assert!(attempt(ORBIT, 7, 1).await.unwrap().is_some());
        let current = source(ORBIT).await.unwrap().unwrap();
        assert_eq!(current.state, SourceState::Current);
        assert_eq!(current.retry_after, None);
        assert_eq!(current.last_reconciled_at, Some(at(40)));
        assert_eq!(current.discovery, Some(cursor));
        // The refusal code stays as the last one GitHub gave.
        assert_eq!(
            current.last_refusal_code.as_deref(),
            Some("github.rate_limited")
        );

        // Facts for another repository are refused before anything is written.
        let foreign = Observed {
            attempt: run(OTHER, 8, 1, Status::Queued, 41),
            jobs: vec![],
        };
        let done = Progress {
            reconciled_at: None,
            discovery: Discovery::Done,
        };
        assert!(record(ORBIT, &[foreign], &done, at(41)).await.is_err());
        assert_eq!(source(ORBIT).await.unwrap(), Some(current));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn summaries_count_active_attempts_and_keep_the_last_refusal_per_source() {
        assert!(summaries().await.unwrap().is_empty());
        sources().await;
        store(
            run(ORBIT, 7, 1, Status::Completed, 2),
            vec![completed(71, 5, 2)],
        )
        .await;
        store(run(ORBIT, 8, 1, Status::Queued, 2), vec![queued(81, 2)]).await;
        store(
            run(ORBIT, 9, 1, Status::InProgress, 2),
            vec![assigned(91, 5, 2)],
        )
        .await;
        mark_unknown(OTHER, "github.forbidden", at(3))
            .await
            .unwrap();

        assert_eq!(
            summaries().await.unwrap(),
            vec![
                Summary {
                    repository_id: OTHER,
                    installation_id: INSTALLATION,
                    state: SourceState::Unknown,
                    last_reconciled_at: None,
                    active_attempts: 0,
                    last_refusal_code: Some("github.forbidden".into()),
                },
                Summary {
                    repository_id: ORBIT,
                    installation_id: INSTALLATION,
                    state: SourceState::Current,
                    last_reconciled_at: None,
                    active_attempts: 2,
                    last_refusal_code: None,
                },
            ]
        );
    }

    /// An existing database upgrades to the new tables with its rows intact, and observations
    /// survive a restart.
    #[test]
    fn ci_actions_upgrade_keeps_existing_rows_and_new_rows_survive_a_restart() {
        const MIGRATION: &str = "2026_12_16_090000_ci_actions_observations";
        const OBSERVER: &str = "2026_12_16_230000_ci_actions_observer";
        let dir =
            std::env::temp_dir().join(format!("orbit-actions-upgrade-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hub.db");
        let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
        let boot = || {
            crate::app::configure(
                "127.0.0.1:8080",
                laravel::config::Env::from_iter([("APP_KEY", key.clone())]),
                crate::app::sqlite(path.to_str().unwrap()),
            )
            .create()
        };
        let nodes = || async {
            db::sql("SELECT name || ' ' || host FROM nodes ORDER BY name")
                .unwrap()
                .select()
                .await
                .unwrap()
                .iter()
                .map(|r| r.try_get::<String>(0).unwrap())
                .collect::<Vec<_>>()
        };

        laravel::testing::__run(boot().scope(async || {
            crate::app::migrate().await.unwrap();
            // As the previous release left it: no observation tables, no record of their migration.
            for statement in [
                "DROP TABLE ci_actions_jobs",
                "DROP TABLE ci_actions_attempts",
                "DROP TABLE ci_actions_sources",
                "INSERT INTO nodes (id, name, host, created_at) VALUES
                    ('00000000-0000-4000-8000-000000000001', 'sabre', '10.44.0.2', '2026-12-01T00:00:00Z'),
                    ('00000000-0000-4000-8000-000000000002', 'beast', '10.44.0.3', '2026-12-01T00:00:00Z')",
            ] {
                db::sql(statement).unwrap().statement().await.unwrap();
            }
            db::sql("DELETE FROM migrations WHERE migration IN (?1, ?2)")
                .unwrap()
                .bind(MIGRATION)
                .bind(OBSERVER)
                .statement()
                .await
                .unwrap();
            let before = nodes().await;

            crate::app::migrate().await.unwrap();
            assert_eq!(nodes().await, before);
            let recorded = db::sql("SELECT COUNT(*) FROM migrations WHERE migration = ?1")
                .unwrap()
                .bind(MIGRATION)
                .scalar::<i64>()
                .await
                .unwrap();
            assert_eq!(recorded, Some(1));

            add_source(ORBIT, INSTALLATION, at(0)).await.unwrap();
            store(
                run(ORBIT, 7, 1, Status::InProgress, 2),
                vec![assigned(71, 5, 2)],
            )
            .await;
        }));

        // A restart: a new application on the same file migrates again and reads the rows back.
        laravel::testing::__run(boot().scope(async || {
            crate::app::migrate().await.unwrap();
            assert_eq!(nodes().await.len(), 2);
            assert_eq!(
                source(ORBIT).await.unwrap().unwrap().state,
                SourceState::Current
            );
            assert_eq!(
                attempt(ORBIT, 7, 1).await.unwrap(),
                Some(run(ORBIT, 7, 1, Status::InProgress, 2))
            );
            assert_eq!(jobs(ORBIT, 7, 1).await.unwrap(), vec![assigned(71, 5, 2)]);
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

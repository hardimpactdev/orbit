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
//! A rerun is a new run attempt with its own job IDs, so it never overwrites the earlier attempt. Each write marks which
//! jobs of the run a later attempt ran again ([`job_reruns`]), so the reads need no more than the mark.

use chrono::{DateTime, TimeDelta, Utc};
use laravel::db::Row;

use super::{Result, job_reruns, opt_time, sql, time, ts};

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
    /// When GitHub last refused a read since the last reconciliation. Only the next one takes it back: a read of one run or head
    /// that GitHub answers does not say what else happened meanwhile.
    pub last_refused_at: Option<DateTime<Utc>>,
    /// Since when the source is observed, but for its gaps ([`gaps`]). `None` before the first reconciliation.
    pub observed_from: Option<DateTime<Utc>>,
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
    /// What GitHub calls the job. `None` for one stored before names were kept.
    pub name: Option<String>,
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
    /// Where the recent discovery of that reconciliation began: it read every run created since.
    pub discovered_from: Option<DateTime<Utc>>,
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
        sql("DELETE FROM ci_actions_gaps WHERE repository_id = ?1")?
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
            last_refused_at = ?5, updated_at = ?5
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
        if let (Some(_), Some(from)) = (progress.reconciled_at, progress.discovered_from) {
            // What lies between the last reconciliation and this discovery is never read any more.
            sql(
                "INSERT INTO ci_actions_gaps (repository_id, started_at, ended_at, refusal_code)
                 SELECT repository_id, last_reconciled_at, ?2,
                    CASE WHEN last_refused_at IS NOT NULL THEN last_refusal_code END
                 FROM ci_actions_sources
                 WHERE repository_id = ?1 AND observed_from IS NOT NULL AND last_reconciled_at < ?2
                 ON CONFLICT (repository_id, started_at) DO NOTHING",
            )?
            .bind(repository_id)
            .bind(ts(from))
            .update()
            .await?;
        }
        let changed = sql(
            "UPDATE ci_actions_sources SET state = 'current', retry_after = NULL,
                observed_from = CASE WHEN ?2 IS NULL THEN observed_from
                    ELSE COALESCE(observed_from, ?9) END,
                last_refused_at = CASE WHEN ?2 IS NULL THEN last_refused_at END,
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
        .bind(progress.discovered_from.map(ts))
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
                status, created_at, started_at, completed_at, runner_id, runner_name, conclusion, read_at, name)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT (repository_id, run_id, run_attempt, job_id) DO UPDATE SET
                labels = excluded.labels, status = excluded.status, created_at = excluded.created_at,
                started_at = excluded.started_at, completed_at = excluded.completed_at,
                runner_id = excluded.runner_id, runner_name = excluded.runner_name,
                conclusion = excluded.conclusion, read_at = excluded.read_at, name = excluded.name")?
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
        .bind(&merged.name)
        .update()
        .await?;
    }
    mark_replaced(incoming.repository_id, incoming.run_id).await
}

/// Marks the jobs of a run that a later attempt ran again, by all that is stored of the run now.
async fn mark_replaced(repository_id: i64, run_id: i64) -> Result<()> {
    let rows = sql(
        "SELECT j.run_attempt, j.job_id, j.name, j.conclusion, j.runner_id, j.started_at, j.completed_at,
            a.status = 'completed', j.replaced
         FROM ci_actions_jobs j
         JOIN ci_actions_attempts a ON a.repository_id = j.repository_id AND a.run_id = j.run_id
            AND a.run_attempt = j.run_attempt
         WHERE j.repository_id = ?1 AND j.run_id = ?2 ORDER BY j.run_attempt, j.job_id",
    )?
    .bind(repository_id)
    .bind(run_id)
    .select()
    .await?;
    let jobs = rows.iter().map(decode_ran).collect::<Result<Vec<_>>>()?;
    let replaced = job_reruns::replaced(&jobs);
    for (row, job) in rows.iter().zip(&jobs) {
        let now = replaced.contains(&(job.attempt, job.job_id));
        if row.try_get::<bool>(8)? == now {
            continue;
        }
        sql("UPDATE ci_actions_jobs SET replaced = ?5
             WHERE repository_id = ?1 AND run_id = ?2 AND run_attempt = ?3 AND job_id = ?4")?
        .bind(repository_id)
        .bind(run_id)
        .bind(job.attempt)
        .bind(job.job_id)
        .bind(now)
        .update()
        .await?;
    }
    Ok(())
}

/// The first eight columns of a row, as [`mark_replaced`] and the migration that added the mark select them.
pub(crate) fn decode_ran(r: &Row) -> Result<job_reruns::Ran> {
    Ok(job_reruns::Ran {
        attempt: r.try_get(0)?,
        job_id: r.try_get(1)?,
        name: r.try_get(2)?,
        conclusion: r.try_get(3)?,
        runner_id: r.try_get(4)?,
        started_at: r.try_get(5)?,
        completed_at: r.try_get(6)?,
        ended: r.try_get(7)?,
    })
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
        name: pick(stored.name.as_ref(), incoming.name.as_ref(), replace),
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
/// [`RETENTION`] before `now`, and the gaps that no read over time reaches any more. Active attempts are always kept.
/// Returns the attempts removed.
pub async fn sweep(now: DateTime<Utc>) -> Result<u64> {
    let cutoff = ts(now - RETENTION);
    super::transaction(async |_| {
        sql("DELETE FROM ci_actions_gaps WHERE ended_at <= ?1")?
            .bind(ts(now - RETENTION * 2))
            .update()
            .await?;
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

macro_rules! source_columns {
    () => {
        "repository_id, installation_id, state, retry_after, last_reconciled_at, discovery_since, \
         discovery_page, updated_at, last_refusal_code, discovery_total, discovery_newest, \
         last_refused_at, observed_from"
    };
}

pub async fn source(repository_id: i64) -> Result<Option<Source>> {
    sql(concat!(
        "SELECT ",
        source_columns!(),
        " FROM ci_actions_sources WHERE repository_id = ?1"
    ))?
    .bind(repository_id)
    .select_one()
    .await?
    .as_ref()
    .map(decode_source)
    .transpose()
}

/// Every source, by repository ID.
pub async fn sources() -> Result<Vec<Source>> {
    sql(concat!(
        "SELECT ",
        source_columns!(),
        " FROM ci_actions_sources ORDER BY repository_id"
    ))?
    .select()
    .await?
    .iter()
    .map(decode_source)
    .collect()
}

fn decode_source(r: &Row) -> Result<Source> {
    let state: String = r.try_get(2)?;
    let since = opt_time(r, 5)?;
    let page: Option<i64> = r.try_get(6)?;
    let total: Option<i64> = r.try_get(9)?;
    let newest: Option<i64> = r.try_get(10)?;
    Ok(Source {
        repository_id: r.try_get(0)?,
        installation_id: r.try_get(1)?,
        state: source_state(&state)?,
        retry_after: opt_time(r, 3)?,
        last_reconciled_at: opt_time(r, 4)?,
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
        last_refused_at: opt_time(r, 11)?,
        observed_from: opt_time(r, 12)?,
        updated_at: time(r, 7)?,
    })
}

/// A time in which the Hub did not read a source, and never will.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
    pub repository_id: i64,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    /// Why GitHub refused in it, if it did.
    pub refusal_code: Option<String>,
}

/// The gaps of every source, oldest first.
pub async fn gaps() -> Result<Vec<Gap>> {
    sql(
        "SELECT repository_id, started_at, ended_at, refusal_code FROM ci_actions_gaps
         ORDER BY started_at, repository_id",
    )?
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(Gap {
            repository_id: r.try_get(0)?,
            started_at: time(r, 1)?,
            ended_at: time(r, 2)?,
            refusal_code: r.try_get(3)?,
        })
    })
    .collect()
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
         conclusion, read_at, name"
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
        name: r.try_get(10)?,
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

/// One stored job with the facts of its run attempt, as `ci:inventory` and `ci:jobs` list it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedJob {
    pub repository_id: i64,
    pub run_id: i64,
    pub run_attempt: i64,
    pub job_id: i64,
    pub name: Option<String>,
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

macro_rules! listed_jobs {
    () => {
        "SELECT j.repository_id, j.run_id, j.run_attempt, j.job_id, a.workflow, a.head_sha, a.event,
            a.pull_request, j.labels, j.status, j.conclusion, j.runner_id, j.runner_name, j.created_at,
            j.started_at, j.completed_at, j.read_at, j.name
         FROM ci_actions_jobs j
         JOIN ci_actions_attempts a ON a.repository_id = j.repository_id AND a.run_id = j.run_id
            AND a.run_attempt = j.run_attempt
         "
    };
}

/// Every job GitHub has not reported `completed`, however old, and every job completed at or after `since` (by its
/// creation when GitHub gave no completion time), at most [`RECENT_JOBS_LIMIT`]. Active jobs come first, so the limit
/// never drops one for a finished job; each group is ordered by its latest activity (completion, start, creation),
/// newest first, then by job ID. A job whose stored labels do not read as a list of strings lists none.
pub async fn recent_jobs(since: DateTime<Utc>) -> Result<Vec<ListedJob>> {
    sql(concat!(
        listed_jobs!(),
        "WHERE j.status != 'completed' OR COALESCE(j.completed_at, j.created_at) >= ?1
         ORDER BY j.status = 'completed',
            COALESCE(j.completed_at, j.started_at, j.created_at) DESC, j.job_id DESC
         LIMIT ?2"
    ))?
    .bind(ts(since))
    .bind(RECENT_JOBS_LIMIT)
    .select()
    .await?
    .iter()
    .map(decode_listed)
    .collect()
}

fn decode_listed(r: &Row) -> Result<ListedJob> {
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
        name: r.try_get(17)?,
    })
}

/// A place in the jobs, newest first: by creation, then by job ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobPlace {
    pub created_at: DateTime<Utc>,
    pub job_id: i64,
}

/// Which jobs [`list_jobs`] lists. Everything but the repositories and the times is optional.
#[derive(Debug, Clone)]
pub struct JobFilter<'a> {
    pub repositories: &'a [i64],
    /// Created at or after this.
    pub from: DateTime<Utc>,
    /// After this place. `JobPlace { created_at, job_id: 0 }` is every job created before that time.
    pub after: JobPlace,
    pub status: Option<Status>,
    pub conclusion: Option<&'a str>,
    pub workflow: Option<&'a str>,
    pub runner: Option<&'a str>,
}

/// The query of [`list_jobs`]. Its order is that of `ci_actions_jobs_created`, so it reads no more than it has to pass by.
const LIST_JOBS: &str = concat!(
    listed_jobs!(),
    "WHERE j.created_at >= ?1 AND (j.created_at, j.job_id) < (?2, ?3)
        AND +j.repository_id IN (SELECT value FROM json_each(?4))
        AND (?5 IS NULL OR +j.status = ?5)
        AND (?6 IS NULL OR j.conclusion = ?6)
        AND (?7 IS NULL OR a.workflow = ?7)
        AND (?8 IS NULL OR j.runner_name = ?8)
        AND j.replaced = 0
      ORDER BY j.created_at DESC, j.job_id DESC LIMIT ?9"
);

/// At most `limit` jobs of `filter`, newest first. A job that was run again is listed with its latest attempt only.
pub async fn list_jobs(filter: &JobFilter<'_>, limit: usize) -> Result<Vec<ListedJob>> {
    sql(LIST_JOBS)?
        .bind(ts(filter.from))
        .bind(ts(filter.after.created_at))
        .bind(filter.after.job_id)
        .bind(ids(filter.repositories)?)
        .bind(filter.status.map(Status::as_str))
        .bind(filter.conclusion)
        .bind(filter.workflow)
        .bind(filter.runner)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .select()
        .await?
        .iter()
        .map(decode_listed)
        .collect()
}

fn ids(repositories: &[i64]) -> Result<String> {
    serde_json::to_string(repositories)
        .map_err(|err| laravel::Error::msg(format!("repository IDs: {err}")))
}

/// The most jobs [`jobs_over_time`] reads.
pub const OVER_TIME_LIMIT: usize = 100_000;

/// What `insights:ci` counts of one job attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedJob {
    pub repository_id: i64,
    pub run_id: i64,
    pub workflow: String,
    pub labels: Vec<String>,
    pub status: Status,
    pub conclusion: Option<String>,
    pub runner_id: Option<i64>,
    pub runner_name: Option<String>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub read_at: DateTime<Utc>,
    /// Whether GitHub still works on its run attempt. A job of a finished one neither waits nor runs, whatever its own status.
    pub active: bool,
    /// Whether no later attempt ran this job again, as far as that is known.
    pub latest: bool,
}

const JOBS_OVER_TIME: &str =
    "SELECT j.repository_id, a.workflow, j.labels, j.status, j.conclusion, j.runner_id, j.runner_name, j.created_at,
        j.started_at, j.completed_at, j.read_at, a.status != 'completed',
        j.replaced = 0, j.run_id
      FROM ci_actions_jobs j
      JOIN ci_actions_attempts a ON a.repository_id = j.repository_id AND a.run_id = j.run_id
         AND a.run_attempt = j.run_attempt
      WHERE j.created_at >= ?1 AND j.created_at < ?3
         AND (j.created_at >= ?2 OR j.completed_at IS NULL OR j.completed_at > ?2)
         AND +j.repository_id IN (SELECT value FROM json_each(?4))
      ORDER BY j.created_at DESC, j.job_id DESC LIMIT ?5";

/// The job attempts of `repositories` created from `start` to `end`, and those created since `overlap` that had not ended at
/// `start`, newest first. At most one more than [`OVER_TIME_LIMIT`], which says that there are more.
pub async fn jobs_over_time(
    repositories: &[i64],
    overlap: DateTime<Utc>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<TimedJob>> {
    sql(JOBS_OVER_TIME)?
        .bind(ts(overlap))
        .bind(ts(start))
        .bind(ts(end))
        .bind(ids(repositories)?)
        .bind(i64::try_from(OVER_TIME_LIMIT + 1).unwrap_or(i64::MAX))
        .select()
        .await?
        .iter()
        .map(|r| {
            let labels: String = r.try_get(2)?;
            Ok(TimedJob {
                repository_id: r.try_get(0)?,
                workflow: r.try_get(1)?,
                labels: serde_json::from_str(&labels).unwrap_or_default(),
                status: status(r, 3)?,
                conclusion: r.try_get(4)?,
                runner_id: r.try_get(5)?,
                runner_name: r.try_get(6)?,
                created_at: time(r, 7)?,
                started_at: opt_time(r, 8)?,
                completed_at: opt_time(r, 9)?,
                read_at: time(r, 10)?,
                active: r.try_get(11)?,
                latest: r.try_get(12)?,
                run_id: r.try_get(13)?,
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
            name: Some(format!("job {job_id}")),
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
            discovered_from: None,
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
            discovered_from: None,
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

    #[laravel::test(app = crate::testing::testing)]
    async fn a_job_keeps_its_name_and_one_stored_without_gets_it_while_it_is_unfinished() {
        sources().await;
        let unnamed = |job: Job| Job { name: None, ..job };
        let jobs = vec![unnamed(queued(70, 2)), unnamed(completed(71, 5, 2))];
        store(run(ORBIT, 7, 1, Status::InProgress, 2), jobs).await;
        assert_eq!(stored_job(7, 1, 70).await.name, None);

        let jobs = vec![queued(70, 3), completed(71, 5, 3)];
        store(run(ORBIT, 7, 1, Status::InProgress, 3), jobs).await;
        assert_eq!(stored_job(7, 1, 70).await.name.as_deref(), Some("job 70"));
        assert_eq!(stored_job(7, 1, 71).await.name, None, "it had ended");
        // A read without the name does not take it away.
        store(
            run(ORBIT, 7, 1, Status::InProgress, 4),
            vec![unnamed(queued(70, 4))],
        )
        .await;
        assert_eq!(stored_job(7, 1, 70).await.name.as_deref(), Some("job 70"));
    }

    /// Ends a reconciliation at minute `done` whose discovery began at `from`.
    async fn reconcile(from: i64, done: i64) {
        let progress = Progress {
            reconciled_at: Some(at(done)),
            discovered_from: Some(at(from)),
            discovery: Discovery::Done,
        };
        record(ORBIT, &[], &progress, at(done)).await.unwrap();
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn only_time_that_no_discovery_covers_is_a_gap() {
        sources().await;
        let day = 24 * 60;
        let stored = async || -> Vec<_> {
            let gaps = gaps().await.unwrap().into_iter();
            gaps.map(|gap| (gap.started_at, gap.ended_at, gap.refusal_code))
                .collect()
        };
        assert_eq!(source(ORBIT).await.unwrap().unwrap().observed_from, None);
        reconcile(-day, 0).await;
        reconcile(-15, 5).await;
        // Refused for an hour: the next discovery begins before the last good read.
        mark_unknown(ORBIT, "github.forbidden", at(10))
            .await
            .unwrap();
        reconcile(-10, 65).await;
        assert_eq!(stored().await, []);

        // Refused for two days, of which the first is lost.
        mark_rate_limited(ORBIT, at(90), "github.rate_limited", at(70))
            .await
            .unwrap();
        reconcile(65 + day, 65 + 2 * day).await;
        let refused = (at(65), at(65 + day), Some("github.rate_limited".into()));
        assert_eq!(stored().await, vec![refused.clone()]);
        // Away for three days without a refusal since the last good read.
        reconcile(65 + 4 * day, 65 + 5 * day).await;
        let away = (at(65 + 2 * day), at(65 + 4 * day), None);
        assert_eq!(stored().await, [refused, away.clone()]);

        let source = source(ORBIT).await.unwrap().unwrap();
        assert_eq!(source.observed_from, Some(at(-day)));
        sweep(at(65 + day) + RETENTION * 2).await.unwrap();
        assert_eq!(stored().await, [away]);
        remove_source(ORBIT).await.unwrap();
        assert_eq!(stored().await, []);
    }

    fn every(repositories: &[i64]) -> JobFilter<'_> {
        JobFilter {
            repositories,
            from: at(-60),
            after: JobPlace {
                created_at: at(10_000),
                job_id: 0,
            },
            status: None,
            conclusion: None,
            workflow: None,
            runner: None,
        }
    }

    async fn listed(filter: &JobFilter<'_>, limit: usize) -> Vec<i64> {
        let jobs = list_jobs(filter, limit).await.unwrap().into_iter();
        jobs.map(|job| job.job_id).collect()
    }

    fn created(job: Job, minute: i64) -> Job {
        Job {
            created_at: at(minute),
            ..job
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn pages_of_jobs_neither_repeat_nor_hide_one_while_jobs_arrive() {
        sources().await;
        // Two were created at the same time.
        let jobs = [(1, 1), (2, 2), (3, 2), (4, 3), (5, 4)];
        let jobs = jobs.map(|(id, minute)| created(queued(id, 9), minute));
        store(run(ORBIT, 7, 1, Status::InProgress, 9), jobs.into()).await;

        let mut filter = every(&[ORBIT]);
        let mut found = listed(&filter, 3).await;
        assert_eq!(found, [5, 4, 3]);
        filter.after = JobPlace {
            created_at: at(2),
            job_id: 3,
        };
        store(
            run(ORBIT, 8, 1, Status::InProgress, 9),
            vec![created(queued(6, 9), 5), created(queued(7, 9), 5)],
        )
        .await;
        found.extend(listed(&filter, 3).await);
        assert_eq!(found, [5, 4, 3, 2, 1]);
        assert_eq!(listed(&every(&[ORBIT]), 3).await, [7, 6, 5]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn each_filter_lists_only_its_jobs() {
        sources().await;
        let failed = Job {
            conclusion: Some("failure".into()),
            ..completed(3, 6, 9)
        };
        store(
            run(ORBIT, 7, 1, Status::InProgress, 9),
            vec![queued(1, 9), assigned(2, 5, 9), failed],
        )
        .await;
        let release = Attempt {
            workflow: "Release".into(),
            ..run(ORBIT, 8, 1, Status::InProgress, 9)
        };
        store(release, vec![created(completed(4, 5, 9), 20)]).await;
        store(
            run(OTHER, 9, 1, Status::InProgress, 9),
            vec![created(queued(5, 9), 30)],
        )
        .await;

        let both = [ORBIT, OTHER];
        let all = every(&both);
        assert_eq!(listed(&all, 50).await, [5, 4, 3, 2, 1]);
        let other = [OTHER];
        for (filter, expected) in [
            (every(&other), vec![5]),
            (every(&[]), vec![]),
            (
                JobFilter {
                    status: Some(Status::Queued),
                    ..all.clone()
                },
                vec![5, 1],
            ),
            (
                JobFilter {
                    conclusion: Some("failure"),
                    ..all.clone()
                },
                vec![3],
            ),
            (
                JobFilter {
                    workflow: Some("Release"),
                    ..all.clone()
                },
                vec![4],
            ),
            (
                JobFilter {
                    runner: Some("orbit-runner-5"),
                    ..all.clone()
                },
                vec![4, 2],
            ),
            (
                JobFilter {
                    from: at(20),
                    ..all.clone()
                },
                vec![5, 4],
            ),
            (
                JobFilter {
                    after: JobPlace {
                        created_at: at(20),
                        job_id: 0,
                    },
                    ..all.clone()
                },
                vec![3, 2, 1],
            ),
        ] {
            assert_eq!(listed(&filter, 50).await, expected, "{filter:?}");
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_job_that_was_run_again_is_one_job_with_its_latest_attempt() {
        sources().await;
        let named = |name: Option<&str>, job: Job| Job {
            name: name.map(Into::into),
            ..job
        };
        store(
            run(ORBIT, 7, 1, Status::Completed, 3),
            vec![
                named(Some("rust"), completed(71, 5, 3)),
                named(Some("docs"), completed(72, 5, 3)),
                // Two jobs of one attempt can have the same name.
                named(Some("docs"), completed(73, 5, 3)),
            ],
        )
        .await;
        store(
            run(ORBIT, 7, 2, Status::InProgress, 4),
            vec![named(Some("rust"), created(assigned(81, 6, 4), 4))],
        )
        .await;
        // Stored before names were kept, and the only job of its run.
        for (attempt, job) in [(1, 91), (2, 92)] {
            store(
                run(ORBIT, 9, attempt, Status::Completed, 5),
                vec![named(None, created(completed(job, 5, 5), attempt))],
            )
            .await;
        }
        let filter = every(&[ORBIT]);
        assert_eq!(listed(&filter, 50).await, [81, 92, 73, 72]);
        let jobs = list_jobs(&filter, 50).await.unwrap();
        assert_eq!((jobs[0].run_attempt, jobs[1].name.as_deref()), (2, None));

        // Every attempt is there for the work of a runner, and says whether it is the latest.
        let all = jobs_over_time(&[ORBIT], at(-60), at(0), at(60))
            .await
            .unwrap();
        assert_eq!(all.len(), 6);
        assert_eq!(all.iter().filter(|job| job.latest).count(), 4);
        assert_eq!(all.iter().filter(|job| job.active).count(), 1);
    }

    /// A job by its ID, name, label, result and the minute it began.
    type Told = (i64, Option<&'static str>, &'static str, &'static str, i64);

    /// What is left of run 7 after `attempts`. The list and what is summed up agree, and every attempt stays for the work of its
    /// runner.
    async fn left_of(attempts: &[&[Told]]) -> Vec<i64> {
        sources().await;
        let mut all = 0;
        for (number, jobs) in (1..).zip(attempts) {
            let jobs = jobs
                .iter()
                .map(|(id, name, label, conclusion, minute)| Job {
                    name: name.map(Into::into),
                    labels: vec![(*label).into()],
                    conclusion: Some((*conclusion).into()),
                    created_at: at(*minute),
                    started_at: Some(at(*minute)),
                    completed_at: Some(at(minute + 1)),
                    ..completed(*id, 5, 50)
                });
            let jobs: Vec<Job> = jobs.collect();
            all += jobs.len();
            store(run(ORBIT, 7, number, Status::Completed, 50), jobs).await;
        }
        let mut left = listed(&every(&[ORBIT]), 50).await;
        left.sort_unstable();
        let timed = jobs_over_time(&[ORBIT], at(-60), at(0), at(60))
            .await
            .unwrap();
        assert_eq!(timed.len(), all, "every attempt stays");
        assert_eq!(timed.iter().filter(|job| job.latest).count(), left.len());
        left
    }

    /// The jobs left that ended so.
    async fn left_with(conclusion: &str) -> Vec<i64> {
        let filter = JobFilter {
            conclusion: Some(conclusion),
            ..every(&[ORBIT])
        };
        let mut left = listed(&filter, 50).await;
        left.sort_unstable();
        left
    }

    /// The build was retried, and the package that needs it followed. The test on the Mac failed by itself and was not.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_retry_with_a_dependent_hides_no_other_failure() {
        let left = left_of(&[
            &[
                (1, None, "linux", "failure", 1),
                (2, None, "mac", "failure", 1),
                (3, None, "linux", "skipped", 2),
            ],
            &[
                (11, Some("build"), "linux", "success", 5),
                (13, Some("package"), "linux", "success", 7),
            ],
        ])
        .await;
        // Without names nothing tells which two these were, so all are told.
        assert_eq!(left, [1, 2, 3, 11, 13]);
        assert_eq!(left_with("failure").await, [1, 2]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_retry_with_a_dependent_is_told_once_by_its_names() {
        let left = left_of(&[
            &[
                (1, Some("build"), "linux", "failure", 1),
                (2, Some("test"), "mac", "failure", 1),
                (3, Some("package"), "linux", "skipped", 2),
            ],
            // The pool was full, so the build went to another kind of runner.
            &[
                (11, Some("build"), "ubuntu-24.04", "success", 5),
                (13, Some("package"), "linux", "success", 7),
            ],
        ])
        .await;
        assert_eq!(left, [2, 11, 13]);
        assert_eq!(left_with("failure").await, [2]);
    }

    /// GitHub lets anybody retry the job that passed. Then the failed one of the same name was not run again.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_retry_of_either_of_two_jobs_with_the_same_name_keeps_both() {
        let build = Some("build");
        let left = left_of(&[
            &[
                (1, build, "linux", "success", 1),
                (2, build, "linux", "failure", 1),
            ],
            &[(11, build, "linux", "success", 5)],
        ])
        .await;
        assert_eq!(left, [1, 2, 11]);
        assert_eq!(left_with("failure").await, [2]);
        assert_eq!(left_with("success").await, [1, 11]);
    }

    /// That as many jobs of a name came again does not tell that they are the same: one can be new.
    #[laravel::test(app = crate::testing::testing)]
    async fn as_many_jobs_as_before_do_not_replace_those_that_were_there() {
        let test = Some("test");
        let left = left_of(&[
            &[
                (1, test, "linux", "success", 1),
                (2, test, "mac", "failure", 1),
            ],
            &[
                (11, test, "linux", "success", 5),
                (12, test, "linux", "success", 6),
            ],
        ])
        .await;
        assert_eq!(left, [1, 2, 11, 12]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_retry_in_a_run_without_names_keeps_every_job_of_it() {
        let left = left_of(&[
            &[
                (1, None, "linux", "success", 1),
                (2, None, "linux", "failure", 1),
            ],
            &[(11, Some("rust"), "linux", "failure", 5)],
            // It can be the one before, or one without a name that is called the same.
            &[(21, Some("rust"), "linux", "success", 9)],
        ])
        .await;
        assert_eq!(left, [1, 2, 11, 21]);
    }

    /// GitHub can list a job that was not run again in the new attempt too, with the times it had. Those are known, and so is the
    /// one job that is left.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_job_that_an_attempt_carries_over_is_one_job() {
        let left = left_of(&[
            &[
                (1, Some("a"), "linux", "success", 1),
                (2, Some("b"), "linux", "failure", 2),
                (3, Some("b"), "linux", "success", 3),
            ],
            &[
                (11, Some("a"), "linux", "success", 1),
                (12, Some("b"), "linux", "success", 5),
                (13, Some("b"), "linux", "success", 3),
            ],
        ])
        .await;
        assert_eq!(left, [11, 12, 13]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_run_without_names_that_an_attempt_carries_over_is_told_once() {
        let left = left_of(&[
            &[
                (1, None, "linux", "success", 1),
                (2, None, "linux", "failure", 2),
            ],
            &[
                (11, Some("a"), "linux", "success", 1),
                (12, Some("b"), "linux", "success", 5),
            ],
        ])
        .await;
        assert_eq!(left, [11, 12]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn jobs_over_time_has_those_that_reach_into_the_time() {
        sources().await;
        store(
            run(ORBIT, 7, 1, Status::InProgress, 30),
            vec![
                created(completed(1, 5, 9), -30),
                created(completed(2, 5, 11), -30),
                created(assigned(3, 6, 30), -30),
                created(assigned(4, 6, 30), -90),
                created(queued(5, 30), 10),
                created(queued(6, 30), 20),
            ],
        )
        .await;
        let jobs = jobs_over_time(&[ORBIT], at(-60), at(10), at(20))
            .await
            .unwrap();
        let minutes = jobs
            .iter()
            .map(|job| (job.created_at - at(0)).num_minutes());
        assert_eq!(minutes.collect::<Vec<_>>(), [10, -30, -30]);
        assert!(
            jobs_over_time(&[OTHER], at(-60), at(10), at(20))
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// The runs that the previous release stored with a rerun are told as those stored now, and so is a refusal it left.
    #[laravel::test(app = crate::testing::testing)]
    async fn an_upgrade_marks_the_reruns_and_the_refusal_it_finds() {
        sources().await;
        let failed = Job {
            conclusion: Some("failure".into()),
            ..completed(2, 5, 3)
        };
        store(
            run(ORBIT, 7, 1, Status::Completed, 3),
            vec![completed(1, 5, 2), failed],
        )
        .await;
        store(
            run(ORBIT, 7, 2, Status::Completed, 6),
            vec![completed(11, 5, 6)],
        )
        .await;
        // The only job of its run.
        for (attempt, job) in [(1, 21), (2, 22)] {
            store(
                run(ORBIT, 8, attempt, Status::Completed, 6),
                vec![completed(job, 5, 5 + attempt)],
            )
            .await;
        }
        mark_unknown(ORBIT, "github.forbidden", at(9))
            .await
            .unwrap();
        for statement in [
            "DROP TABLE ci_runners",
            "DROP TABLE ci_runner_listings",
            "DROP TABLE ci_actions_gaps",
            "DROP INDEX ci_actions_jobs_created",
            "ALTER TABLE ci_actions_jobs DROP COLUMN name",
            "ALTER TABLE ci_actions_jobs DROP COLUMN replaced",
            "ALTER TABLE ci_actions_sources DROP COLUMN observed_from",
            "ALTER TABLE ci_actions_sources DROP COLUMN last_refused_at",
            "DELETE FROM migrations WHERE migration = '2027_01_01_150000_ci_jobs_over_time'",
        ] {
            sql(statement).unwrap().statement().await.unwrap();
        }
        crate::app::migrate().await.unwrap();
        let mut left = listed(&every(&[ORBIT]), 50).await;
        left.sort_unstable();
        assert_eq!(
            left,
            [1, 2, 11, 22],
            "which of the two was retried is not known"
        );
        let refused = source(ORBIT).await.unwrap().unwrap().last_refused_at;
        assert_eq!(refused, Some(at(9)));
        assert_eq!(source(OTHER).await.unwrap().unwrap().last_refused_at, None);
    }

    /// Both reads follow the index on the creation time in a month with 100,000 jobs, and sort nothing.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_reads_over_a_month_of_jobs_use_the_index() {
        sources().await;
        for statement in [
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5000)
             INSERT INTO ci_actions_attempts (repository_id, run_id, run_attempt, workflow, head_sha, event, status,
                completed_at, read_at)
             SELECT 1486801149, i, 1, 'CI', 'a', 'push', 'completed', '2026-12-16 09:00:00+00:00',
                '2026-12-16 09:00:00+00:00' FROM n",
            "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 99999)
             INSERT INTO ci_actions_jobs (repository_id, run_id, run_attempt, job_id, labels, status, created_at,
                read_at, name)
             SELECT 1486801149, i / 20 + 1, 1, i + 1, '[]', 'completed',
                strftime('%Y-%m-%d %H:%M:%S+00:00', '2026-11-16 09:00:00', (i * 25) || ' seconds'),
                '2026-12-16 09:00:00+00:00', 'job ' || (i % 20) FROM n",
            "ANALYZE",
        ] {
            sql(statement).unwrap().statement().await.unwrap();
        }
        for (query, parameters) in [(LIST_JOBS, 9), (JOBS_OVER_TIME, 5)] {
            let query: &'static str = format!("EXPLAIN QUERY PLAN {query}").leak();
            let mut plan = sql(query).unwrap();
            for _ in 0..parameters {
                plan = plan.bind(None::<String>);
            }
            let rows = plan.select().await.unwrap();
            let rows = rows.iter().map(|row| row.try_get::<String>(3).unwrap());
            let plan = rows.collect::<Vec<_>>().join("\n");
            assert!(
                plan.starts_with("SEARCH j USING INDEX ci_actions_jobs_created"),
                "{plan}"
            );
            let scanned = plan.lines().filter(|line| line.starts_with("SCAN"));
            let scanned: Vec<_> = scanned.collect();
            assert_eq!(scanned, ["SCAN json_each VIRTUAL TABLE INDEX 1:"], "{plan}");
            assert!(!plan.contains("TEMP B-TREE"), "{plan}");
        }
        let filter = JobFilter {
            from: at(-30 * 24 * 60),
            ..every(&[ORBIT])
        };
        assert_eq!(listed(&filter, 51).await.len(), 51);
        let month = jobs_over_time(&[ORBIT], at(-60 * 24 * 60), at(-31 * 24 * 60), at(0))
            .await
            .unwrap();
        assert_eq!(month.len(), 100_000);
    }

    /// An existing database upgrades to the new tables with its rows intact, and observations
    /// survive a restart.
    #[test]
    fn ci_actions_upgrade_keeps_existing_rows_and_new_rows_survive_a_restart() {
        const MIGRATION: &str = "2026_12_16_090000_ci_actions_observations";
        const OBSERVER: &str = "2026_12_16_230000_ci_actions_observer";
        const OVER_TIME: &str = "2027_01_01_150000_ci_jobs_over_time";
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
                "DROP TABLE ci_runners",
                "DROP TABLE ci_runner_listings",
                "DROP TABLE ci_actions_gaps",
                "DROP TABLE ci_actions_jobs",
                "DROP TABLE ci_actions_attempts",
                "DROP TABLE ci_actions_sources",
                "INSERT INTO nodes (id, name, host, created_at) VALUES
                    ('00000000-0000-4000-8000-000000000001', 'sabre', '10.44.0.2', '2026-12-01T00:00:00Z'),
                    ('00000000-0000-4000-8000-000000000002', 'beast', '10.44.0.3', '2026-12-01T00:00:00Z')",
            ] {
                db::sql(statement).unwrap().statement().await.unwrap();
            }
            db::sql("DELETE FROM migrations WHERE migration IN (?1, ?2, ?3)")
                .unwrap()
                .bind(MIGRATION)
                .bind(OBSERVER)
                .bind(OVER_TIME)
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

//! `task_ci_retries`: the one automatic rerun a pull request head gets for failures its change did not cause. The row is
//! the whole memory of it: `claimed` before GitHub is asked, `pending` once GitHub accepted, then `cleared` or `held`.
//! Every change runs under the task lock.

use chrono::{DateTime, TimeDelta, Utc};
use laravel::db::{Query, Row, default_connection};
use orbit_extension::{HostResult, Refusal, ci::FailureSignature};
use orbit_proto::instance_check::Commit;

use crate::store::ts;

/// The refusal while GitHub runs the attributed failed jobs once more.
pub(super) const CI_RETRY: &str = "tasks.pr_merge.ci_retry";
/// The refusal of a pull request whose unrelated failure came back after its rerun.
pub(super) const CI_REPEATED: &str = "tasks.pr_merge.ci_repeated_failure";
/// How long a rerun may take before a person must look. The longest job may run for an hour and may queue before it.
const OVERDUE: TimeDelta = TimeDelta::hours(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    Claimed,
    Pending,
    Cleared,
    Held,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Claimed => "claimed",
            Self::Pending => "pending",
            Self::Cleared => "cleared",
            Self::Held => "held",
        }
    }
}

/// One head's rerun.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Retry {
    pub head: String,
    pub run: u64,
    pub attempt: u32,
    pub state: State,
    /// The claimed failures; of a hold, those that came back.
    pub signatures: Vec<FailureSignature>,
    pub evidence: String,
    /// The evidence of the attempt that repeated the failure.
    pub repeat_evidence: Option<String>,
    /// The claimed failures whose own output showed an external service failing.
    pub outages: Vec<FailureSignature>,
    pub updated_at: DateTime<Utc>,
}

impl Retry {
    /// Whether the rerun's result is still open.
    pub(super) fn open(&self) -> bool {
        matches!(self.state, State::Claimed | State::Pending)
    }

    pub(super) fn overdue(&self, now: DateTime<Utc>) -> bool {
        self.open() && now - self.updated_at >= OVERDUE
    }

    /// Whether attempt `attempt` of `run` came after the claimed one. A later run of the same head counts too.
    pub(super) fn precedes(&self, run: u64, attempt: u32) -> bool {
        run > self.run || (run == self.run && attempt > self.attempt)
    }
}

/// Which pull request a row belongs to.
#[derive(Debug, Clone, Copy)]
pub(super) struct Pull {
    pub project: i64,
    pub number: u64,
}

fn error(_: laravel::Error) -> Refusal {
    Refusal::new(500, "internal", "Could not access the task's CI rerun.")
}

fn invalid() -> Refusal {
    error(laravel::Error::msg("task CI rerun"))
}

fn id(value: u64) -> HostResult<i64> {
    i64::try_from(value).map_err(|_| invalid())
}

fn sql(text: &'static str) -> HostResult<Query<'static>> {
    Ok(default_connection().map_err(error)?.query(text))
}

const OF_HEAD: &str =
    "SELECT head_sha, run_id, attempt, state, signatures, evidence, repeat_evidence, updated_at, outages
     FROM task_ci_retries WHERE project_id = ?1 AND pull_request = ?2 AND head_sha = ?3";
const HELD: &str =
    "SELECT head_sha, run_id, attempt, state, COALESCE(repeated, signatures), evidence, repeat_evidence, updated_at, outages
     FROM task_ci_retries WHERE project_id = ?1 AND pull_request = ?2 AND state = 'held'
     ORDER BY updated_at DESC, head_sha";

fn from_row(row: &Row) -> HostResult<Retry> {
    let text = |index| row.try_get::<String>(index).map_err(error);
    let number = |index| row.try_get::<i64>(index).map_err(error);
    Ok(Retry {
        head: text(0)?,
        run: u64::try_from(number(1)?).map_err(|_| invalid())?,
        attempt: u32::try_from(number(2)?).map_err(|_| invalid())?,
        state: match text(3)?.as_str() {
            "claimed" => State::Claimed,
            "pending" => State::Pending,
            "cleared" => State::Cleared,
            "held" => State::Held,
            _ => return Err(invalid()),
        },
        signatures: serde_json::from_str(&text(4)?).map_err(|_| invalid())?,
        evidence: text(5)?,
        repeat_evidence: row.try_get(6).map_err(error)?,
        updated_at: crate::store::parse_time(&text(7)?).map_err(|_| invalid())?,
        outages: match row.try_get::<Option<String>>(8).map_err(error)? {
            Some(text) => serde_json::from_str(&text).map_err(|_| invalid())?,
            None => Vec::new(),
        },
    })
}

/// The rerun of `head`, if it had one.
pub(super) async fn read(pull: Pull, head: &Commit) -> HostResult<Option<Retry>> {
    sql(OF_HEAD)?
        .bind(pull.project)
        .bind(id(pull.number)?)
        .bind(head.as_str())
        .select_one()
        .await
        .map_err(error)?
        .as_ref()
        .map(from_row)
        .transpose()
}

/// The repeated failures that hold the pull request, whichever heads they were found on, latest first.
pub(super) async fn held(pull: Pull) -> HostResult<Vec<Retry>> {
    sql(HELD)?
        .bind(pull.project)
        .bind(id(pull.number)?)
        .select()
        .await
        .map_err(error)?
        .iter()
        .map(from_row)
        .collect()
}

/// Ends the hold of exactly `signature`, in the caller's transaction. Another failure of the same head still holds.
pub(super) async fn release(pull: Pull, signature: &FailureSignature) -> HostResult<()> {
    for row in held(pull).await? {
        if !row.signatures.contains(signature) {
            continue;
        }
        let rest: Vec<_> = row
            .signatures
            .iter()
            .filter(|held| *held != signature)
            .collect();
        sql(
            "UPDATE task_ci_retries SET repeated = ?4, state = ?5, updated_at = ?6
             WHERE project_id = ?1 AND pull_request = ?2 AND head_sha = ?3 AND state = 'held'",
        )?
        .bind(pull.project)
        .bind(id(pull.number)?)
        .bind(row.head.as_str())
        .bind(serde_json::to_string(&rest).map_err(|_| invalid())?)
        .bind(
            if rest.is_empty() {
                State::Cleared
            } else {
                State::Held
            }
            .as_str(),
        )
        .bind(ts(Utc::now()))
        .statement()
        .await
        .map_err(error)?;
    }
    Ok(())
}

/// Spends the head's rerun before GitHub is asked. `false` when it was spent before.
pub(super) async fn claim(
    pull: Pull,
    task: i64,
    head: &Commit,
    run: (u64, u32),
    (signatures, outages): (&[FailureSignature], &[FailureSignature]),
    evidence: &str,
) -> HostResult<bool> {
    let now = ts(Utc::now());
    Ok(sql(
        "INSERT OR IGNORE INTO task_ci_retries
            (project_id, pull_request, head_sha, task_id, run_id, attempt, state, signatures, evidence,
             claimed_at, updated_at, outages)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'claimed', ?7, ?8, ?9, ?9, ?10)",
    )?
    .bind(pull.project)
    .bind(id(pull.number)?)
    .bind(head.as_str())
    .bind(task)
    .bind(id(run.0)?)
    .bind(i64::from(run.1))
    .bind(serde_json::to_string(signatures).map_err(|_| invalid())?)
    .bind(evidence)
    .bind(now)
    .bind(serde_json::to_string(outages).map_err(|_| invalid())?)
    .update()
    .await
    .map_err(error)?
        > 0)
}

/// Moves the head's open rerun on. A settled one never opens again.
pub(super) async fn settle(pull: Pull, head: &str, state: State) -> HostResult<()> {
    sql(
        "UPDATE task_ci_retries SET state = ?4, updated_at = ?5
         WHERE project_id = ?1 AND pull_request = ?2 AND head_sha = ?3 AND state IN ('claimed', 'pending')
           AND state <> ?4",
    )?
    .bind(pull.project)
    .bind(id(pull.number)?)
    .bind(head)
    .bind(state.as_str())
    .bind(ts(Utc::now()))
    .statement()
    .await
    .map_err(error)?;
    Ok(())
}

/// Holds the pull request for the failures that came back in a newer completed attempt.
pub(super) async fn repeat(
    pull: Pull,
    head: &Commit,
    run: (u64, u32),
    repeated: &[FailureSignature],
    evidence: &str,
) -> HostResult<()> {
    sql(
        "UPDATE task_ci_retries SET state = 'held', repeat_head_sha = ?3, repeat_run_id = ?4, repeat_attempt = ?5,
             repeated = ?6, repeat_evidence = ?7, updated_at = ?8
         WHERE project_id = ?1 AND pull_request = ?2 AND head_sha = ?3 AND state IN ('claimed', 'pending')",
    )?
    .bind(pull.project)
    .bind(id(pull.number)?)
    .bind(head.as_str())
    .bind(id(run.0)?)
    .bind(i64::from(run.1))
    .bind(serde_json::to_string(repeated).map_err(|_| invalid())?)
    .bind(evidence)
    .bind(ts(Utc::now()))
    .statement()
    .await
    .map_err(error)?;
    Ok(())
}

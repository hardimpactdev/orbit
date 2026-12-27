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
    pub updated_at: DateTime<Utc>,
    /// The last head the failure came back on.
    repeat_head: Option<String>,
}

impl Retry {
    /// Whether the rerun's result is still open.
    pub(super) fn open(&self) -> bool {
        matches!(self.state, State::Claimed | State::Pending)
    }

    /// The name a delivery gives the repeat when it documents the repair.
    pub(super) fn name(&self) -> String {
        format!("ci-repeat-{}", self.head.get(..12).unwrap_or(&self.head))
    }

    /// Whether the failure came back on `head`.
    pub(super) fn repeats_on(&self, head: &Commit) -> bool {
        self.head == head.as_str() || self.repeat_head.as_deref() == Some(head.as_str())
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
    "SELECT head_sha, run_id, attempt, state, signatures, evidence, repeat_evidence, updated_at, repeat_head_sha
     FROM task_ci_retries WHERE project_id = ?1 AND pull_request = ?2 AND head_sha = ?3";
const HELD: &str =
    "SELECT head_sha, run_id, attempt, state, COALESCE(repeated, signatures), evidence, repeat_evidence, updated_at, repeat_head_sha
     FROM task_ci_retries WHERE project_id = ?1 AND pull_request = ?2 AND state = 'held'
     ORDER BY updated_at DESC LIMIT 1";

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
        repeat_head: row.try_get(8).map_err(error)?,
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

/// The repeated failure that holds the pull request, whichever head it was found on.
pub(super) async fn held(pull: Pull) -> HostResult<Option<Retry>> {
    sql(HELD)?
        .bind(pull.project)
        .bind(id(pull.number)?)
        .select_one()
        .await
        .map_err(error)?
        .as_ref()
        .map(from_row)
        .transpose()
}

/// Refuses `head` while a repeated failure holds the pull request.
pub(super) async fn hold(pull: Pull) -> HostResult<Option<Refusal>> {
    Ok(held(pull).await?.map(|retry| {
        Refusal::conflict(
            CI_REPEATED,
            format!(
                "A failure this change did not cause came back after its one rerun on head {}. Publish a newer approved \
                 head with green CI whose delivery names {} and documents the repair.",
                retry.head,
                retry.name()
            ),
        )
    }))
}

/// Spends the head's rerun before GitHub is asked. `false` when it was spent before.
pub(super) async fn claim(
    pull: Pull,
    task: i64,
    head: &Commit,
    run: (u64, u32),
    signatures: &[FailureSignature],
    evidence: &str,
) -> HostResult<bool> {
    let now = ts(Utc::now());
    Ok(sql(
        "INSERT OR IGNORE INTO task_ci_retries
            (project_id, pull_request, head_sha, task_id, run_id, attempt, state, signatures, evidence,
             claimed_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'claimed', ?7, ?8, ?9, ?9)",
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
             repeated = ?6, repeat_evidence = ?7, updated_at = ?8,
             repeat_handoff_id = (SELECT COALESCE(MAX(id), 0) FROM task_handoffs WHERE task_id = task_ci_retries.task_id)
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

/// A held failure came back on head `newer`: whatever documented its repair so far did not repair it. Once per
/// head, so a receipt that arrives while this head is read again still counts.
pub(super) async fn repeat_again(
    pull: Pull,
    held: &Retry,
    newer: &Commit,
    evidence: &str,
) -> HostResult<()> {
    sql(
        "UPDATE task_ci_retries SET repeat_head_sha = ?4, repeat_evidence = ?5, updated_at = ?6,
             repeat_handoff_id = (SELECT COALESCE(MAX(id), 0) FROM task_handoffs WHERE task_id = task_ci_retries.task_id)
         WHERE project_id = ?1 AND pull_request = ?2 AND head_sha = ?3 AND state = 'held'
           AND repeat_head_sha IS NOT ?4",
    )?
    .bind(pull.project)
    .bind(id(pull.number)?)
    .bind(held.head.as_str())
    .bind(newer.as_str())
    .bind(evidence)
    .bind(ts(Utc::now()))
    .statement()
    .await
    .map_err(error)?;
    Ok(())
}

/// Whether task `task`'s delivery of exactly `candidate`, made after the failure came back, names the repeat and says
/// something about it in its `verification_summary`. A delivery that failed its check or its review was of another
/// commit, whatever it said. A head that only updates a delivered commit from the base branch, as proven for its carried
/// approval, holds that delivery's work.
pub(super) async fn documented(
    pull: Pull,
    task: i64,
    held: &Retry,
    candidate: &Commit,
) -> HostResult<bool> {
    let delivered = crate::workflow::carry::delivered_head(task, candidate.clone()).await?;
    let rows = sql(
        "SELECT json_extract(h.receipt, '$.verification_summary')
         FROM task_ci_retries r JOIN task_handoffs h ON h.task_id = r.task_id AND h.kind = 'delivery'
         WHERE r.project_id = ?1 AND r.pull_request = ?2 AND r.head_sha = ?3 AND r.task_id = ?4
           AND h.id > r.repeat_handoff_id AND h.commit_sha = ?5",
    )?
    .bind(pull.project)
    .bind(id(pull.number)?)
    .bind(held.head.as_str())
    .bind(task)
    .bind(delivered.as_str())
    .select()
    .await
    .map_err(error)?;
    let name = held.name();
    for row in rows {
        let summary: Option<String> = row.try_get(0).map_err(error)?;
        if summary.is_some_and(|summary| {
            summary.contains(&name)
                && summary
                    .replace(&name, "")
                    .chars()
                    .any(char::is_alphanumeric)
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Ends the hold of a repeated failure for `head`, which the caller found to be the task's current publication,
/// approved and green: it is newer than every head the failure came back on, and its repair is documented. A green run
/// alone proves nothing about a failure that comes and goes.
pub(super) async fn repaired(pull: Pull, task: i64, head: &Commit) -> HostResult<()> {
    let Some(repeat) = held(pull).await? else {
        return Ok(());
    };
    if repeat.repeats_on(head) || !documented(pull, task, &repeat, head).await? {
        return Ok(());
    }
    sql(
        "UPDATE task_ci_retries SET state = 'cleared', updated_at = ?4
         WHERE project_id = ?1 AND pull_request = ?2 AND head_sha = ?3 AND state = 'held'",
    )?
    .bind(pull.project)
    .bind(id(pull.number)?)
    .bind(repeat.head.as_str())
    .bind(ts(Utc::now()))
    .statement()
    .await
    .map_err(error)?;
    Ok(())
}

/// What every implementer turn of a held pull request must know, since only the delivery of the commit that merges can
/// document the repair.
pub(crate) async fn note(
    task: i64,
    published: &orbit_extension::TaskPullRequest,
) -> HostResult<Option<String>> {
    let project = crate::tasks::find(task).await?.project_id;
    let pull = Pull {
        project,
        number: published.number,
    };
    Ok(held(pull).await?.map(|repeat| {
        format!(
            "The pull request is held for a CI failure that came back after its rerun, {0}. It merges only when the verification_summary of the delivered commit names {0} with the failure's cause and how this branch repairs it. Name it only when that is true.",
            repeat.name()
        )
    }))
}

//! The runs of `workflow` Project schedules. The Hub records a run and waits: whoever runs the workflow claims the run
//! with a restricted Instance and says how it ended.
//!
//! [`Phase`] is the run's one owner. Every step out of `queued` or `running` is one conditional update that changes the
//! row or answers `false`, so of two callers that want the same run one gets it.

use super::*;

/// Who works on the run of a `workflow`. The run's `status` stays `running` from `running` to the end, so
/// [`Concurrency::Forbid`] also waits for the cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Nobody yet, until `queue_expires_at`.
    Queued,
    /// The workflow, on the run's own restricted Instance, until `timeout_at`.
    Running,
    /// The Hub publishes the run's branch.
    Publishing,
    /// The Hub destroys the run's Instance.
    CleaningUp,
    /// The task that repairs what the run made owns the Instance.
    HandedOff,
    Terminal,
}

/// How the workflow says its run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// There was nothing to do.
    Noop,
    /// The Project is not one the workflow works on.
    Ineligible,
    UpgradeFailed,
    Cancelled,
}

impl Outcome {
    /// The error code of a run that ended so; `None` for a success.
    pub fn error_code(self) -> Option<&'static str> {
        match self {
            Self::Noop | Self::Ineligible => None,
            Self::UpgradeFailed => Some("workflow.upgrade_failed"),
            Self::Cancelled => Some("workflow.cancelled"),
        }
    }
}

/// How far the publication of a run's branch is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishState {
    /// Owed: the Hub works on it, or tries again at `publish_next_retry_at`.
    Pending,
    /// The pull request carries the run's commit.
    Succeeded,
    Failed,
}

/// No workflow claimed the run in time.
pub const QUEUE_TIMEOUT: &str = "workflow.queue_timeout";
/// The run did not end in time.
pub const TIMEOUT: &str = "workflow.timeout";
/// The request that claimed the run stopped before the run had its Instance.
pub const INTERRUPTED: &str = "workflow.interrupted";
/// No try to publish the run's branch succeeded.
pub const PUBLISH_FAILED: &str = "workflow.publish_failed";

/// What only the run of a `workflow` has.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorkflowRun {
    pub lifecycle_phase: Phase,
    pub outcome: Option<Outcome>,
    /// The name reserved for the run's Instance, recorded before the Instance is made.
    pub instance_name: Option<String>,
    pub instance_id: Option<i64>,
    /// The commit the Instance started at.
    pub base_commit: Option<String>,
    pub publish_branch: Option<String>,
    pub queue_expires_at: Option<DateTime<Utc>>,
    pub timeout_at: Option<DateTime<Utc>>,
    /// The commit that the publication publishes, recorded before anything is pushed.
    pub head_commit: Option<String>,
    pub publish_state: Option<PublishState>,
    /// How many tries the publication has started.
    pub publish_attempts: i64,
    pub publish_next_retry_at: Option<DateTime<Utc>>,
    pub pr_number: Option<i64>,
    pub pr_url: Option<String>,
}

impl WorkflowRun {
    /// A new run that waits until `queue_expires_at`.
    pub fn queued(queue_expires_at: DateTime<Utc>, publish_branch: Option<String>) -> Self {
        Self {
            lifecycle_phase: Phase::Queued,
            outcome: None,
            instance_name: None,
            instance_id: None,
            base_commit: None,
            publish_branch,
            queue_expires_at: Some(queue_expires_at),
            timeout_at: None,
            head_commit: None,
            publish_state: None,
            publish_attempts: 0,
            publish_next_retry_at: None,
            pr_number: None,
            pr_url: None,
        }
    }

    /// Columns `at` to `at + 13` of `r`; `None` for the run of another target.
    pub(super) fn from_row(r: &Row, at: usize) -> Result<Option<Self>> {
        if r.try_get::<Option<String>>(at)?.is_none() {
            return Ok(None);
        }
        let outcome: Option<String> = r.try_get(at + 1)?;
        let publish_state: Option<String> = r.try_get(at + 9)?;
        Ok(Some(Self {
            lifecycle_phase: word(r, at)?,
            outcome: outcome.map(|_| word(r, at + 1)).transpose()?,
            instance_name: r.try_get(at + 2)?,
            instance_id: r.try_get(at + 3)?,
            base_commit: r.try_get(at + 4)?,
            publish_branch: r.try_get(at + 5)?,
            queue_expires_at: opt_time(r, at + 6)?,
            timeout_at: opt_time(r, at + 7)?,
            head_commit: r.try_get(at + 8)?,
            publish_state: publish_state.map(|_| word(r, at + 9)).transpose()?,
            publish_attempts: r.try_get(at + 10)?,
            publish_next_retry_at: opt_time(r, at + 11)?,
            pr_number: r.try_get(at + 12)?,
            pr_url: r.try_get(at + 13)?,
        }))
    }
}

/// Gives queued run `id` to the caller, with `instance_name` reserved for its Instance and `timeout_at` as its deadline.
/// Answers `false` when it is claimed, ended or no longer waits at `now`.
pub async fn claim(
    id: &str,
    instance_name: &str,
    now: DateTime<Utc>,
    timeout_at: DateTime<Utc>,
) -> Result<bool> {
    let claimed = sql("UPDATE project_schedule_runs
         SET lifecycle_phase = 'running', status = 'running', instance_name = ?2, started_at = ?3, timeout_at = ?4
         WHERE id = ?1 AND lifecycle_phase = 'queued' AND task_id IS NULL AND queue_expires_at > ?3")?
    .bind(id)
    .bind(instance_name)
    .bind(ts(now))
    .bind(ts(timeout_at))
    .update()
    .await?;
    Ok(claimed == 1)
}

/// Names the Instance that run `id` got under the name it had reserved.
pub async fn bind_instance(id: &str, instance_id: i64) -> Result<bool> {
    let bound = sql("UPDATE project_schedule_runs
         SET instance_id = ?2, base_commit = (SELECT starting_commit FROM instances WHERE id = ?2)
         WHERE id = ?1 AND instance_id IS NULL AND lifecycle_phase IN ('running', 'cleaning_up')
             AND EXISTS (SELECT 1 FROM instances i WHERE i.id = ?2 AND i.name = instance_name)")?
    .bind(id)
    .bind(instance_id)
    .update()
    .await?;
    Ok(bound == 1)
}

/// Records the commit Instance `instance_id` started at on the run it belongs to, if any, once its create knows it.
pub async fn record_base_commit(instance_id: i64) -> Result<()> {
    sql("UPDATE project_schedule_runs
         SET base_commit = (SELECT starting_commit FROM instances WHERE id = ?1)
         WHERE instance_id = ?1 AND base_commit IS NULL")?
    .bind(instance_id)
    .update()
    .await?;
    Ok(())
}

/// Why a run goes to `cleaning_up`: [`finish`] ends it so once its Instance is gone.
#[derive(Debug, Clone, Copy)]
pub enum Cleanup<'a> {
    /// Its workflow said so, before the run's deadline. The only one that may also end a run nobody claimed.
    Completed {
        outcome: Outcome,
        summary: Option<&'a str>,
        error: Option<&'a str>,
    },
    /// It is past its `timeout_at`.
    TimedOut,
    /// It has no Instance, and nothing makes one any more.
    Interrupted,
    /// Its Instance was refused with `code`.
    Refused { code: &'a str, error: &'a str },
}

/// Takes run `id` for the cleanup of its Instance. Answers `false` when something else owns it: a publication, a task, an
/// earlier cleanup, or nobody because it ended.
pub async fn begin_cleanup(id: &str, why: Cleanup<'_>, now: DateTime<Utc>) -> Result<bool> {
    let (outcome, code, summary, error) = match why {
        Cleanup::Completed {
            outcome,
            summary,
            error,
        } => {
            let done = match outcome {
                Outcome::Noop => "The workflow found nothing to do.",
                Outcome::Ineligible => "The workflow does not work on this Project.",
                Outcome::UpgradeFailed => "The workflow failed.",
                Outcome::Cancelled => "The run was cancelled.",
            };
            let failed = outcome.error_code().map(|_| summary.unwrap_or(done));
            (
                Some(outcome),
                outcome.error_code(),
                summary.unwrap_or(done),
                error.or(failed),
            )
        }
        Cleanup::TimedOut => {
            let text = "The workflow did not end the run in time.";
            (None, Some(TIMEOUT), text, Some(text))
        }
        Cleanup::Interrupted => {
            let text = "The request that claimed the run stopped before the run had its Instance.";
            (None, Some(INTERRUPTED), text, Some(text))
        }
        Cleanup::Refused { code, error } => {
            (None, Some(code), "The run got no Instance.", Some(error))
        }
    };
    let error = match error {
        Some(error) => Some(run_text(None, error).await?),
        None => None,
    };
    let begun = sql("UPDATE project_schedule_runs
         SET lifecycle_phase = 'cleaning_up', outcome = ?2, error_code = ?3, summary = ?4, error = ?5
         WHERE id = ?1 AND task_id IS NULL
             AND (lifecycle_phase = 'running' OR (?6 AND lifecycle_phase = 'queued'))
             AND (NOT ?6 OR CASE lifecycle_phase WHEN 'queued' THEN queue_expires_at ELSE timeout_at END > ?9)
             AND (NOT ?7 OR timeout_at <= ?9)
             AND (NOT ?8 OR instance_id IS NULL)")?
    .bind(id)
    .bind(outcome.map(stored_word))
    .bind(code)
    .bind(run_text(None, summary).await?)
    .bind(error)
    .bind(matches!(why, Cleanup::Completed { .. }))
    .bind(matches!(why, Cleanup::TimedOut))
    .bind(matches!(why, Cleanup::Interrupted))
    .bind(ts(now))
    .update()
    .await?;
    Ok(begun == 1)
}

/// What a publication of run `id` publishes. It comes from the run alone: a Project schedule that is edited or disabled
/// in between changes nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct Publication {
    pub run: String,
    pub instance_id: i64,
    pub base_commit: String,
    pub head_commit: String,
    /// The branch the pull request comes from.
    pub branch: String,
    pub title: String,
    pub body: String,
    /// Which try this is, from 1.
    pub attempt: i64,
    /// The commit of the last publication to `branch` that succeeded for this Project schedule. One that is not done or
    /// failed never counts: its run may still take its own commit over.
    pub published: Option<String>,
}

/// Gives running run `id` to the publication of `head`, with all that it publishes recorded, so that nothing is pushed
/// that a later Hub does not know of. Answers `false` when something else owns the run or its deadline has passed.
pub async fn begin_publishing(
    id: &str,
    head: &str,
    title: &str,
    body: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let begun = sql("UPDATE project_schedule_runs
         SET lifecycle_phase = 'publishing', publish_state = 'pending', publish_attempts = 0, head_commit = ?2,
             pr_title = ?3, pr_body = ?4
         WHERE id = ?1 AND lifecycle_phase = 'running' AND task_id IS NULL AND timeout_at > ?5
             AND instance_id IS NOT NULL AND publish_branch IS NOT NULL AND base_commit != ?2")?
    .bind(id)
    .bind(head)
    .bind(title)
    .bind(body)
    .bind(ts(now))
    .update()
    .await?;
    Ok(begun == 1)
}

/// Starts and counts one try of the publication of run `id`. `None` when none is owed or due at `now`.
pub async fn start_publish_attempt(id: &str, now: DateTime<Utc>) -> Result<Option<Publication>> {
    let Some(run) = sql("UPDATE project_schedule_runs SET publish_attempts = publish_attempts + 1
         WHERE id = ?1 AND lifecycle_phase = 'publishing' AND publish_state = 'pending' AND task_id IS NULL
             AND (publish_next_retry_at IS NULL OR publish_next_retry_at <= ?2)
         RETURNING instance_id, base_commit, head_commit, publish_branch, pr_title, pr_body, publish_attempts,
             project_schedule_id")?
    .bind(id)
    .bind(ts(now))
    .select_one()
    .await?
    else {
        return Ok(None);
    };
    let (branch, schedule): (String, String) = (run.try_get(3)?, run.try_get(7)?);
    let published = sql("SELECT head_commit FROM project_schedule_runs
         WHERE project_schedule_id = ?1 AND publish_branch = ?2 AND publish_state = 'succeeded'
         ORDER BY publish_ended_at DESC, created_at DESC LIMIT 1")?
    .bind(schedule)
    .bind(&branch)
    .scalar()
    .await?;
    Ok(Some(Publication {
        run: id.to_owned(),
        instance_id: run.try_get(0)?,
        base_commit: run.try_get(1)?,
        head_commit: run.try_get(2)?,
        branch,
        title: run.try_get(4)?,
        body: run.try_get(5)?,
        attempt: run.try_get(6)?,
        published,
    }))
}

/// Lets the publication of run `id` try again at `next`. The run keeps its Instance.
pub async fn postpone_publishing(id: &str, next: DateTime<Utc>) -> Result<bool> {
    let postponed = sql("UPDATE project_schedule_runs SET publish_next_retry_at = ?2
         WHERE id = ?1 AND lifecycle_phase = 'publishing' AND publish_state = 'pending'")?
    .bind(id)
    .bind(ts(next))
    .update()
    .await?;
    Ok(postponed == 1)
}

/// How a publication ended.
#[derive(Debug, Clone, Copy)]
pub enum Published<'a> {
    Succeeded { number: i64, url: &'a str },
    Failed { code: &'a str, error: &'a str },
}

/// Ends the publication of run `id` and takes the run for the cleanup of its Instance. [`finish`] ends the run
/// `succeeded` or `failed` once that is gone.
pub async fn end_publishing(id: &str, end: Published<'_>, now: DateTime<Utc>) -> Result<bool> {
    let (state, number, url, code, summary, error) = match end {
        Published::Succeeded { number, url } => (
            PublishState::Succeeded,
            Some(number),
            Some(url),
            None,
            format!("Published pull request #{number}."),
            None,
        ),
        Published::Failed { code, error } => (
            PublishState::Failed,
            None,
            None,
            Some(code),
            "The Hub could not publish the run's branch.".to_owned(),
            Some(run_text(None, error).await?),
        ),
    };
    let ended = sql("UPDATE project_schedule_runs
         SET lifecycle_phase = 'cleaning_up', publish_state = ?2, pr_number = ?3, pr_url = ?4, error_code = ?5,
             summary = ?6, error = ?7, publish_ended_at = ?8, publish_next_retry_at = NULL
         WHERE id = ?1 AND lifecycle_phase = 'publishing' AND publish_state = 'pending' AND task_id IS NULL")?
    .bind(id)
    .bind(stored_word(state))
    .bind(number)
    .bind(url)
    .bind(code)
    .bind(summary)
    .bind(error)
    .bind(ts(now))
    .update()
    .await?;
    Ok(ended == 1)
}

/// The runs whose publication is owed a try at `now`.
pub async fn publishing_due(now: DateTime<Utc>) -> Result<Vec<String>> {
    ids(sql("SELECT id FROM project_schedule_runs
             WHERE lifecycle_phase = 'publishing' AND publish_state = 'pending' AND task_id IS NULL
                 AND (publish_next_retry_at IS NULL OR publish_next_retry_at <= ?1)
             ORDER BY started_at, id")?
    .bind(ts(now)))
    .await
}

/// Gives running run `id` with its Instance to repair task `task`, in the transaction that creates the task. Answers
/// `false` when something else owns the run, its deadline has passed or it has another Instance: the caller then takes the
/// task back. The run stays `running`, and [`finish_task_run`] ends it as the task ends.
pub async fn hand_off(id: &str, task: i64, instance_id: i64, now: DateTime<Utc>) -> Result<bool> {
    let handed = sql("UPDATE project_schedule_runs
         SET lifecycle_phase = 'handed_off', task_id = ?2, status = 'running', summary = ?3
         WHERE id = ?1 AND status = 'running' AND lifecycle_phase = 'running' AND task_id IS NULL
             AND instance_id = ?4 AND timeout_at > ?5")?
    .bind(id)
    .bind(task)
    .bind(format!("Task {task} repairs what the workflow committed."))
    .bind(instance_id)
    .bind(ts(now))
    .update()
    .await?;
    Ok(handed == 1)
}

/// Ends run `id`, whose Instance is confirmed gone or never was, as [`begin_cleanup`] recorded it.
pub async fn finish(id: &str, now: DateTime<Utc>) -> Result<bool> {
    let ended = sql("UPDATE project_schedule_runs
         SET lifecycle_phase = 'terminal', finished_at = ?2,
             status = CASE WHEN error_code IS NULL THEN 'succeeded' ELSE 'failed' END
         WHERE id = ?1 AND lifecycle_phase = 'cleaning_up' AND task_id IS NULL
         RETURNING project_schedule_id, status, started_at")?
    .bind(id)
    .bind(ts(now))
    .select()
    .await?;
    record_ends(&ended, now).await?;
    Ok(!ended.is_empty())
}

/// Applies the deadline of run `id` when it is reached at `now`: ends a run nobody claimed, and takes a claimed one for its
/// cleanup. Answers whether it did either.
pub async fn enforce_deadline(id: &str, now: DateTime<Utc>) -> Result<bool> {
    Ok(expire(Some(id), now).await? > 0 || begin_cleanup(id, Cleanup::TimedOut, now).await?)
}

/// Ends every run that nobody claimed by its `queue_expires_at`, so that one never holds up the next.
pub async fn expire_queued(now: DateTime<Utc>) -> Result<usize> {
    expire(None, now).await
}

async fn expire(only: Option<&str>, now: DateTime<Utc>) -> Result<usize> {
    let ended = sql("UPDATE project_schedule_runs
         SET lifecycle_phase = 'terminal', status = 'failed', error_code = ?2, summary = ?3, error = ?3,
             finished_at = ?1
         WHERE lifecycle_phase = 'queued' AND task_id IS NULL AND queue_expires_at <= ?1
             AND (?4 IS NULL OR id = ?4)
         RETURNING project_schedule_id, status, started_at")?
    .bind(ts(now))
    .bind(QUEUE_TIMEOUT)
    .bind("No workflow claimed the run in time.")
    .bind(only)
    .select()
    .await?;
    record_ends(&ended, now).await?;
    Ok(ended.len())
}

async fn record_ends(ended: &[Row], now: DateTime<Utc>) -> Result<()> {
    for run in ended {
        let (schedule, status): (String, String) = (run.try_get(0)?, run.try_get(1)?);
        finish_hub_run(&schedule, &status, opt_time(run, 2)?, now).await?;
    }
    Ok(())
}

async fn ids(query: laravel::db::Query<'static>) -> Result<Vec<String>> {
    query.select().await?.iter().map(|r| r.try_get(0)).collect()
}

/// The runs past their `timeout_at` that [`begin_cleanup`] may take.
pub async fn timed_out(now: DateTime<Utc>) -> Result<Vec<String>> {
    ids(sql("SELECT id FROM project_schedule_runs
             WHERE lifecycle_phase = 'running' AND task_id IS NULL AND timeout_at <= ?1 ORDER BY timeout_at, id")?
    .bind(ts(now)))
    .await
}

/// The claimed runs without an Instance: one is being made, or its request stopped.
pub async fn without_instance() -> Result<Vec<String>> {
    ids(sql("SELECT id FROM project_schedule_runs
             WHERE lifecycle_phase = 'running' AND task_id IS NULL AND instance_id IS NULL ORDER BY started_at, id")?)
    .await
}

/// The runs whose Instance is still to be destroyed.
pub async fn cleaning_up() -> Result<Vec<String>> {
    ids(sql(
        "SELECT id FROM project_schedule_runs
             WHERE lifecycle_phase = 'cleaning_up' ORDER BY started_at, id",
    )?)
    .await
}

/// Whether a run of Project schedule `id` has, or may have, an Instance that only the run's row leads to.
pub async fn owns_instance(id: &str) -> Result<bool> {
    Ok(sql(
        "SELECT EXISTS (SELECT 1 FROM project_schedule_runs WHERE project_schedule_id = ?1
             AND lifecycle_phase IN ('running', 'publishing', 'cleaning_up', 'handed_off'))",
    )?
    .bind(id)
    .scalar()
    .await?
    .unwrap_or(false))
}

/// Whether a run other than `except` names Instance `instance_id`, or reserved `name` in Project `project_id`.
pub async fn names_instance(
    except: Option<&str>,
    project_id: i64,
    name: &str,
    instance_id: i64,
) -> Result<bool> {
    Ok(
        sql("SELECT EXISTS (SELECT 1 FROM project_schedule_runs r
             JOIN project_schedules s ON s.id = r.project_schedule_id
             WHERE r.id IS NOT ?1 AND (r.instance_id = ?4 OR (r.instance_name = ?3 AND s.project_id = ?2)))")?
        .bind(except)
        .bind(project_id)
        .bind(name)
        .bind(instance_id)
        .scalar()
        .await?
        .unwrap_or(false),
    )
}

/// The `instance.exec` Operations whose command may still run in Instance `instance_id`: the open ones, and those that a
/// Hub restart or restore ended without word from the node.
pub async fn unsettled_execs(instance_id: i64) -> Result<Vec<Operation>> {
    let found = ids(sql("SELECT id FROM operations
             WHERE kind = ?2 AND json_extract(params, '$.instance_id') = ?1
                 AND (status IN ('queued', 'running') OR error_code IN (?3, ?4))
             ORDER BY rowid")?
    .bind(instance_id)
    .bind(crate::operations::kinds::INSTANCE_EXEC)
    .bind(crate::operations::interrupt::CODE)
    .bind(crate::operations::interrupt::RESTORE_CODE))
    .await?;
    let mut operations = Vec::with_capacity(found.len());
    for id in found {
        let id = id
            .parse()
            .map_err(|_| laravel::Error::msg("a stored Operation id is no UUID"))?;
        operations.extend(crate::db::get_operation(id).await?);
    }
    Ok(operations)
}

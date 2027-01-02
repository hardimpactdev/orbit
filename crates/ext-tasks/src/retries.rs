//! Automatic retries of transient task failures (`task_retries`).
//!
//! A failure a later attempt may fix records one row per task and [`RetryKind`]; the flag that names it stays on the
//! task while the row waits, so a reader still sees why the task stopped. One scheduler [`tick`] runs every due row
//! under its [`Policy`]: it re-reads the task under its lock, drops a row whose task ended, changed or holds for a
//! person, and either retries the step or, once the budget is spent, leaves the flag for `task:start` (the single
//! manual resume verb; `task:complete` for a failed cleanup). When a node's agent returns, [`tick_for_node`] brings
//! forward start, wake and cleanup retries and gives exhausted cleanups on that node one more attempt.
//!
//! A failed Conn run ([`RetryKind::TurnFailure`]) differs in two ways. Its row is the count of consecutive failures, so
//! only a turn that ends well drops it, and nothing flags the task while a retry waits. The run is confirmed against
//! Conn before its retry is scheduled and again before it goes out (`workflow::failed_turn`).
//!
//! Intentional holds and judgment calls never retry: `agent_question`, `approval`, `review_limit`,
//! `missing_receipt`, `unsaved_work`, `pull_request_merged`, `check_failed`, an expired `node_offline` and a start
//! refused for a reason no wait fixes (a `4xx` configuration or validation refusal).

use std::{fmt, str::FromStr, sync::Arc, time::Duration};

use chrono::{DateTime, TimeDelta, Utc};
use orbit_extension::{Host, HostResult};

use crate::{
    SLUG, lifecycle,
    model::{AttentionReason, TaskStatus},
    store::{self, Row},
    tasks, workflow,
};

/// The time between two scheduler ticks.
pub(crate) const PERIOD: Duration = Duration::from_mins(1);

/// What the attention message says once the automatic retries are spent.
pub(crate) const EXHAUSTED: &str = "Orbit's automatic retries are exhausted.";

/// The step an automatic retry runs again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryKind {
    /// A resumed start whose node was offline or whose core refusal was transient (`start_failed`).
    Start,
    /// A wake of the task instance that failed (`wake_failed`).
    Wake,
    /// An automatic publication outside a conflict round that failed (`publish_failed`).
    Publish,
    /// The removal of a merged task's Instance (`cleanup_failed`).
    Cleanup,
    /// Consecutive active-turn probes the node's Conn agent did not answer; spent, they flag `node_offline`.
    Probe,
    /// A saved automated prompt that did not reach Conn or was not acknowledged. Waits without
    /// flagging `turn_failed` while retries remain; flags `turn_failed` once retries exhaust.
    TurnDispatch,
    /// A correction delivery's Project check that never started.
    CheckStart,
    /// A stalled active turn flagged by the watchdog (`turn_failed`), retried once before parking for a person.
    StalledTurn,
    /// A Conn run that failed for a passing cause, continued in the same conversation. Its row counts the consecutive
    /// failures, so it stays until a turn ends well: no start, wake, dispatch or other retry drops it. It flags nothing
    /// while a retry waits, and `turn_failed` once the budget is spent.
    TurnFailure,
}

/// How often and how far apart one kind retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Policy {
    /// Attempts before the flag waits for its manual verb; for [`RetryKind::Probe`], consecutive unanswered probes.
    pub max_attempts: u32,
    /// The wait before each attempt, the last repeated.
    pub backoffs: &'static [Duration],
}

const fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

impl RetryKind {
    const ALL: [Self; 9] = [
        Self::Start,
        Self::Wake,
        Self::Publish,
        Self::Cleanup,
        Self::Probe,
        Self::TurnDispatch,
        Self::CheckStart,
        Self::StalledTurn,
        Self::TurnFailure,
    ];

    /// The stored word.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Wake => "wake",
            Self::Publish => "publish",
            Self::Cleanup => "cleanup",
            Self::Probe => "probe",
            Self::TurnDispatch => "turn_dispatch",
            Self::CheckStart => "check_start",
            Self::StalledTurn => "stalled_turn",
            Self::TurnFailure => "turn_failure",
        }
    }

    /// The kind's one retry policy.
    pub(crate) const fn policy(self) -> Policy {
        const START: &[Duration] = &[secs(60), secs(180), secs(600), secs(900), secs(900)];
        const SHORT: &[Duration] = &[secs(60), secs(180), secs(600)];
        const CLEANUP: &[Duration] = &[secs(60), secs(180), secs(600), secs(1800), secs(3600)];
        const PROBE: &[Duration] = &[secs(60)];
        const TURN: &[Duration] = &[secs(30), secs(120), secs(300)];
        const STALLED: &[Duration] = &[secs(30)];
        // Four times the last wait, at most 180 seconds.
        const FAILURE: &[Duration] = &[secs(15), secs(60), secs(180)];
        match self {
            Self::Start => Policy {
                max_attempts: 5,
                backoffs: START,
            },
            Self::Wake | Self::Publish => Policy {
                max_attempts: 3,
                backoffs: SHORT,
            },
            Self::Cleanup => Policy {
                max_attempts: 5,
                backoffs: CLEANUP,
            },
            Self::Probe => Policy {
                max_attempts: 4,
                backoffs: PROBE,
            },
            Self::TurnDispatch | Self::CheckStart => Policy {
                max_attempts: 3,
                backoffs: TURN,
            },
            Self::StalledTurn => Policy {
                max_attempts: 1,
                backoffs: STALLED,
            },
            Self::TurnFailure => Policy {
                max_attempts: 3,
                backoffs: FAILURE,
            },
        }
    }
}

impl Policy {
    /// The wait after `attempts` attempts ran.
    fn backoff(self, attempts: u32) -> TimeDelta {
        let index = usize::try_from(attempts)
            .unwrap_or(usize::MAX)
            .min(self.backoffs.len() - 1);
        TimeDelta::from_std(self.backoffs[index]).unwrap_or(TimeDelta::MAX)
    }
}

impl fmt::Display for RetryKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RetryKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == s)
            .ok_or_else(|| format!("unknown retry kind {s:?}"))
    }
}

/// The retries that can end an attention for `reason`. A failed publication also waits for the wake its step needed.
pub(crate) const fn retried_by(reason: AttentionReason) -> &'static [RetryKind] {
    match reason {
        AttentionReason::TurnFailed => &[RetryKind::TurnDispatch, RetryKind::StalledTurn],
        AttentionReason::PublishFailed => &[RetryKind::Publish, RetryKind::Wake],
        AttentionReason::StartFailed => &[RetryKind::Start],
        AttentionReason::WakeFailed => &[RetryKind::Wake],
        AttentionReason::CleanupFailed => &[RetryKind::Cleanup],
        AttentionReason::AgentQuestion
        | AttentionReason::Approval
        | AttentionReason::ReviewLimit
        | AttentionReason::MissingReceipt
        | AttentionReason::PullRequestMerged
        | AttentionReason::CheckFailed
        | AttentionReason::NodeOffline
        | AttentionReason::UnsavedWork
        | AttentionReason::BlockerEnded
        | AttentionReason::MergeRefused
        | AttentionReason::OwnerThreadMissing
        | AttentionReason::OwnerThreadArchived
        | AttentionReason::OwnerEnvironmentMissing
        | AttentionReason::Unknown => &[],
    }
}

/// Whether `reason` holds the task for a person or a judgment, so nothing retries it. An owner that cannot be told holds
/// nothing.
pub(crate) fn held(reason: AttentionReason) -> bool {
    !reason.owner_unreachable() && retried_by(reason).is_empty()
}

/// Records a failure of `kind` on `task`, in the caller's transaction. A new row waits the kind's first backoff; a row
/// that already waits keeps its attempts and due time, which the tick advanced before it ran the attempt, and takes the
/// new error and node.
pub(crate) async fn record(
    task: i64,
    kind: RetryKind,
    error: &str,
    node: Option<&str>,
) -> HostResult<()> {
    let next = Utc::now() + kind.policy().backoff(0);
    store::sql(
        "INSERT INTO task_retries (task_id, kind, attempts, next_at, last_error, node)
         VALUES (?1, ?2, 0, ?3, ?4, (SELECT id FROM nodes WHERE name = ?5))
         ON CONFLICT (task_id, kind) DO UPDATE SET
             last_error = excluded.last_error, node = COALESCE(excluded.node, task_retries.node)",
    )?
    .bind(task)
    .bind(kind.as_str())
    .bind(store::ts(next))
    .bind(error)
    .bind(node)
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// Drops every retry of `task`: a manual verb, a step that succeeded or the task's end. The streak of failed turns stays:
/// only a turn that ends well ends it.
pub(crate) async fn clear(task: i64) -> HostResult<()> {
    store::sql("DELETE FROM task_retries WHERE task_id = ?1 AND kind <> 'turn_failure'")?
        .bind(task)
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

/// Drops `task`'s retry of `kind`: its step succeeded, or no longer fails that way.
pub(crate) async fn done(task: i64, kind: RetryKind) -> HostResult<()> {
    delete(task, kind).await
}

async fn delete(task: i64, kind: RetryKind) -> HostResult<()> {
    store::sql("DELETE FROM task_retries WHERE task_id = ?1 AND kind = ?2")?
        .bind(task)
        .bind(kind.as_str())
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

/// The retries the tasks in the JSON list `ids` still wait for, in one query. A spent row stays until the tick drops it,
/// but it retries nothing more once its last attempt failed; [`claim`] clears the error while an attempt runs.
pub(crate) async fn pending(ids: &str) -> store::Result<Vec<(i64, RetryKind)>> {
    let rows = store::sql(
        "SELECT task_id, kind, attempts, last_error IS NULL FROM task_retries
         WHERE task_id IN (SELECT value FROM json_each(?1))
           AND (kind <> 'turn_failure' OR scheduled_run IS NOT NULL)",
    )?
    .bind(ids)
    .select()
    .await?;
    let mut pending = Vec::with_capacity(rows.len());
    for row in rows {
        let Ok(kind) = row.try_get::<String>(1)?.parse::<RetryKind>() else {
            continue;
        };
        let attempts = u32::try_from(row.try_get::<i64>(2)?).unwrap_or(u32::MAX);
        // A claimed stall resend keeps its row only to prevent a second resend of the same turn.
        if attempts < kind.policy().max_attempts
            || (kind != RetryKind::StalledTurn && row.try_get(3)?)
        {
            pending.push((row.try_get(0)?, kind));
        }
    }
    Ok(pending)
}

/// One waiting retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Retry {
    pub task: i64,
    pub kind: RetryKind,
    pub attempts: u32,
    pub last_error: Option<String>,
    pub node: Option<String>,
    /// The failed run a [`RetryKind::TurnFailure`] retry waits to continue.
    pub run: Option<String>,
}

/// The rows due at `now`, oldest due first.
pub(crate) async fn due(now: DateTime<Utc>) -> HostResult<Vec<Retry>> {
    let rows = store::sql(
        "SELECT task_id, kind, attempts, last_error, COALESCE((SELECT name FROM node_names WHERE id = node), node), scheduled_run FROM task_retries
         WHERE next_at <= ?1 AND (kind <> 'turn_failure' OR scheduled_run IS NOT NULL)
         ORDER BY next_at, task_id",
    )?
    .bind(store::ts(now))
    .select()
    .await
    .map_err(crate::database_error)?;
    let mut due = Vec::with_capacity(rows.len());
    for row in rows {
        let kind: String = row.try_get(1).map_err(crate::database_error)?;
        let Ok(kind) = kind.parse() else {
            continue;
        };
        due.push(Retry {
            task: row.try_get(0).map_err(crate::database_error)?,
            kind,
            attempts: row
                .try_get::<i64>(2)
                .map_err(crate::database_error)?
                .try_into()
                .unwrap_or(u32::MAX),
            last_error: row.try_get(3).map_err(crate::database_error)?,
            node: row.try_get(4).map_err(crate::database_error)?,
            run: row.try_get(5).map_err(crate::database_error)?,
        });
    }
    Ok(due)
}

/// The retry of `kind` that `task` waits for, if any.
pub(crate) async fn get(task: i64, kind: RetryKind) -> HostResult<Option<Retry>> {
    read(task, kind, None).await
}

/// Whether any of these retries can still resolve the task's attention.
pub(crate) async fn active(task: i64, kinds: &[RetryKind]) -> HostResult<bool> {
    Ok(!kinds.is_empty()
        && pending(&store::id_list(&[task]))
            .await?
            .iter()
            .any(|(_, kind)| kinds.contains(kind)))
}

/// Whether `task` has an unspent automatic stall retry waiting to resend its turn, so parking must
/// wait rather than freezing and thawing the instance before the retry runs.
pub(crate) async fn pending_stalled_turn(task: i64) -> HostResult<bool> {
    active(task, &[RetryKind::StalledTurn]).await
}

/// Whether `task` has an unspent automatic dispatch retry waiting to resend its turn, so parking
/// must wait rather than freezing and thawing the instance before the retry runs.
pub(crate) async fn pending_turn_dispatch(task: i64) -> HostResult<bool> {
    active(task, &[RetryKind::TurnDispatch]).await
}

/// The automatic retries spent on `task`'s consecutive failed turns.
pub(crate) async fn failed_turns(task: i64) -> HostResult<u32> {
    Ok(get(task, RetryKind::TurnFailure)
        .await?
        .map_or(0, |streak| streak.attempts))
}

/// Whether `task`'s consecutive failed turns spent every automatic retry, so nothing but a person starts it again.
pub(crate) async fn failed_turns_spent(task: i64) -> HostResult<bool> {
    Ok(failed_turns(task).await? >= RetryKind::TurnFailure.policy().max_attempts)
}

/// Whether `task` waits to continue a failed run.
pub(crate) async fn failed_turn_waits(task: i64) -> HostResult<bool> {
    Ok(get(task, RetryKind::TurnFailure)
        .await?
        .is_some_and(|streak| streak.run.is_some()))
}

/// Schedules, in the caller's transaction, the next retry of `task` after its run `run` failed at `now`, and answers how
/// many the streak spent before. `None` when the budget is spent: the row stays, and nothing is scheduled.
pub(crate) async fn schedule_failed_turn(
    task: i64,
    run: &str,
    error: &str,
    now: DateTime<Utc>,
) -> HostResult<Option<u32>> {
    let policy = RetryKind::TurnFailure.policy();
    let spent = failed_turns(task).await?;
    let run = (spent < policy.max_attempts).then_some(run);
    store::sql(
        "INSERT INTO task_retries (task_id, kind, attempts, next_at, last_error, scheduled_run)
         VALUES (?1, 'turn_failure', 0, ?2, ?3, ?4)
         ON CONFLICT (task_id, kind) DO UPDATE SET next_at = excluded.next_at, last_error = excluded.last_error,
             scheduled_run = excluded.scheduled_run",
    )?
    .bind(task)
    .bind(store::ts(now + policy.backoff(spent)))
    .bind(error)
    .bind(run)
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(run.map(|_| spent))
}

/// Takes back `task`'s scheduled retry of a failed run. The streak keeps its count.
pub(crate) async fn unschedule_failed_turn(task: i64) -> HostResult<()> {
    store::sql(
        "UPDATE task_retries SET scheduled_run = NULL WHERE task_id = ?1 AND kind = 'turn_failure'",
    )?
    .bind(task)
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// Looks at `task`'s waiting row of `kind` again one tick from `now`, in the caller's transaction.
pub(crate) async fn postpone(task: i64, kind: RetryKind, now: DateTime<Utc>) -> HostResult<()> {
    store::sql("UPDATE task_retries SET next_at = ?3 WHERE task_id = ?1 AND kind = ?2")?
        .bind(task)
        .bind(kind.as_str())
        .bind(store::ts(
            now + TimeDelta::from_std(PERIOD).unwrap_or(TimeDelta::MAX),
        ))
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

/// Has a tick from `at` on probe `task`'s active turn. A probe that already waits keeps its time and its count.
pub(crate) async fn probe_at(task: i64, at: DateTime<Utc>) -> HostResult<()> {
    store::sql(
        "INSERT INTO task_retries (task_id, kind, attempts, next_at) VALUES (?1, 'probe', 0, ?2)
         ON CONFLICT (task_id, kind) DO NOTHING",
    )?
    .bind(task)
    .bind(store::ts(at))
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// `task`'s retry of `kind` when it is due at `now`.
async fn due_row(task: i64, kind: RetryKind, now: DateTime<Utc>) -> HostResult<Option<Retry>> {
    read(task, kind, Some(now)).await
}

async fn read(
    task: i64,
    kind: RetryKind,
    due_at: Option<DateTime<Utc>>,
) -> HostResult<Option<Retry>> {
    store::sql(
        "SELECT attempts, last_error, COALESCE((SELECT name FROM node_names WHERE id = node), node), scheduled_run FROM task_retries
         WHERE task_id = ?1 AND kind = ?2 AND (?3 IS NULL OR next_at <= ?3)",
    )?
    .bind(task)
    .bind(kind.as_str())
    .bind(due_at.map(store::ts))
    .select_one()
    .await
    .map_err(crate::database_error)?
    .map(|row| -> laravel::Result<Retry> {
        Ok(Retry {
            task,
            kind,
            attempts: row.try_get::<i64>(0)?.try_into().unwrap_or(u32::MAX),
            last_error: row.try_get(1)?,
            node: row.try_get(2)?,
            run: row.try_get(3)?,
        })
    })
    .transpose()
    .map_err(crate::database_error)
}

/// The scheduled tick (`Extension::scheduled_work`).
pub(crate) async fn scheduled() -> HostResult<()> {
    let host: Arc<dyn Host> = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?
        .into();
    if host.extension_enabled(SLUG).await? {
        // What accepted reviews reported and no pass has filed yet, also of a task that ended since.
        crate::defects::file_beside(Utc::now()).await;
    }
    tick(&host).await?;
    // Late annotations a task held go once its stage admits them: an open pull request or an editing turn.
    if host.extension_enabled(SLUG).await? {
        crate::annotation::drain_all(&host).await?;
    }
    Ok(())
}

/// Runs every retry due now.
pub(crate) async fn tick(host: &Arc<dyn Host>) -> HostResult<()> {
    tick_at(host, Utc::now()).await
}

/// Runs every retry due at `now`, one task at a time. A task another step holds keeps its row for the next tick.
pub(crate) async fn tick_at(host: &Arc<dyn Host>, now: DateTime<Utc>) -> HostResult<()> {
    tick_due(host, now, Kinds::All).await
}

/// Which due rows a tick runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kinds {
    All,
    /// Skips probes (the node's return already probed its active turns) and cleanups (handled only for the returning
    /// node in [`retry_cleanups_on_node`], so one node's return never runs another node's due cleanup).
    NodeReturn,
}

async fn tick_due(host: &Arc<dyn Host>, now: DateTime<Utc>, kinds: Kinds) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    for retry in due(now).await? {
        if kinds == Kinds::NodeReturn && matches!(retry.kind, RetryKind::Probe | RetryKind::Cleanup)
        {
            continue;
        }
        if let Err(error) = Box::pin(run(host, &retry, now)).await {
            tracing::warn!(
                task = retry.task,
                kind = %retry.kind,
                code = error.code,
                "An automatic task retry failed"
            );
        }
    }
    Ok(())
}

/// Bring forward the returning node's start and wake retries and retry cleanups hosted on that node. An eligible Linux
/// node also takes unassigned starts and wakes.
pub(crate) async fn tick_for_node(host: &Arc<dyn Host>, node: &str) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    let linux = crate::queue::is_eligible_linux_task_node(&host.linux_task_nodes().await?, node);
    let now = Utc::now();
    store::sql(
        "UPDATE task_retries SET next_at = ?1
         WHERE next_at > ?1 AND kind IN ('start', 'wake') AND (node = (SELECT id FROM nodes WHERE name = ?2) OR (?3 AND node IS NULL))",
    )?
    .bind(store::ts(now))
    .bind(node)
    .bind(linux)
    .statement()
    .await
    .map_err(crate::database_error)?;
    retry_cleanups_on_node(host, node, now).await?;
    tick_due(host, now, Kinds::NodeReturn).await
}

/// Retries failed completed-task cleanups whose Instance lives on `node`, under each task's lock.
/// Waiting retries keep their remaining budget; exhausted cleanups get one direct attempt without inserting a retry
/// row; busy tasks and in-flight attempts are left untouched.
async fn retry_cleanups_on_node(
    host: &Arc<dyn Host>,
    node: &str,
    now: DateTime<Utc>,
) -> HostResult<()> {
    let tasks = store::sql(
        "SELECT t.id, t.project_id FROM tasks t
         JOIN task_instances b ON b.task_id = t.id
         WHERE t.parent_id IS NULL AND t.attention_reason = 'cleanup_failed'
           AND (t.status = 'completed' OR (t.ended_at IS NULL AND t.merged_at IS NOT NULL))
         ORDER BY t.id",
    )?
    .select()
    .await
    .map_err(crate::database_error)?;
    for task in tasks {
        let id: i64 = task.try_get(0).map_err(crate::database_error)?;
        let project: i64 = task.try_get(1).map_err(crate::database_error)?;
        let Some(binding) = store::task_instance(id).await? else {
            continue;
        };
        let instance = match lifecycle::cleanup_instance(&**host, project, &binding).await {
            Ok(Some(instance)) => instance,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(
                    project,
                    code = error.code,
                    "Could not resolve the task Instance for cleanup"
                );
                continue;
            }
        };
        if lifecycle::cleanup_node(&**host, instance).await.as_deref() != Some(node) {
            continue;
        }
        let lock = match host.try_lock(SLUG, &id.to_string()) {
            Ok(lock) => lock,
            Err(error) if error.code == "extension.busy" => continue,
            Err(error) => return Err(error),
        };
        let Some(row) = store::get(id).await? else {
            continue;
        };
        if verdict(&row, RetryKind::Cleanup).await? != Verdict::Retry {
            continue;
        }
        let policy = RetryKind::Cleanup.policy();
        match get(id, RetryKind::Cleanup).await? {
            // An attempt is already in flight.
            Some(retry) if retry.last_error.is_none() => {}
            Some(retry) if retry.attempts < policy.max_attempts => {
                let attempts = retry.attempts + 1;
                let claimed = store::sql(
                    "UPDATE task_retries
                     SET attempts = ?2, next_at = ?3, last_error = NULL,
                         node = COALESCE((SELECT id FROM nodes WHERE name = ?4), node)
                     WHERE task_id = ?1 AND kind = 'cleanup' AND attempts = ?5 AND last_error IS NOT NULL",
                )?
                .bind(id)
                .bind(i64::from(attempts))
                .bind(store::ts(now + policy.backoff(attempts)))
                .bind(node)
                .bind(i64::from(retry.attempts))
                .update()
                .await
                .map_err(crate::database_error)?;
                if claimed == 1 {
                    drop(lock);
                    crate::merged::retry_cleanup(id, attempts).await;
                }
            }
            Some(_) => {
                // Spent budget waiting for its final tick: clear the spent row and grant one non-retrying attempt.
                tasks::transaction(delete(id, RetryKind::Cleanup)).await?;
                drop(lock);
                crate::merged::retry_cleanup_once(id).await;
            }
            None => {
                // Budget already exhausted: grant one attempt without recreating a retry row.
                drop(lock);
                crate::merged::retry_cleanup_once(id).await;
            }
        }
    }
    Ok(())
}

/// What the tick does with one due row, read under the task lock.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// The task no longer fails this way, or ended, or holds for a person: the row goes.
    Drop,
    /// The step runs elsewhere now (a waiting start): the row stays untouched.
    Wait,
    /// The step still fails this way.
    Retry,
}

async fn verdict(task: &Row, kind: RetryKind) -> HostResult<Verdict> {
    let status = tasks::status_of(task)?;
    let reason = task.hold().map(|attention| attention.reason);
    if kind == RetryKind::Cleanup {
        let retry = reason == Some(AttentionReason::CleanupFailed)
            && store::task_instance(task.id).await?.is_some()
            && (status == TaskStatus::Completed
                || (task.ended_at.is_none() && crate::merged::ready_to_complete(task).await?));
        return Ok(if retry { Verdict::Retry } else { Verdict::Drop });
    }
    if task.ended_at.is_some() || status.ended() {
        return Ok(Verdict::Drop);
    }
    // A hold for a person outlasts this retry: it waits, so the hold's end neither loses it nor its streak.
    if kind == RetryKind::TurnFailure && reason.is_some() {
        return Ok(Verdict::Wait);
    }
    if reason.is_some_and(held) {
        return Ok(Verdict::Drop);
    }
    let retry = match kind {
        RetryKind::Start => {
            let binding = store::start_record(task.id).await?;
            if binding.as_ref().is_some_and(|binding| binding.requested) {
                return Ok(Verdict::Wait);
            }
            status == TaskStatus::Todo
                && reason == Some(AttentionReason::StartFailed)
                && binding.is_none_or(|binding| binding.instance_id.is_none())
        }
        RetryKind::Wake => {
            // A wake that runs now, or waits for a node task slot, settles the step; its own end clears or records the
            // retry. As a requested start does, it spends nothing while it waits: `claim` counted the queued wake once,
            // and `record` never counts.
            if store::wake_operation(task.id).await?.is_some()
                || store::wake_requested(task.id).await?
            {
                return Ok(Verdict::Wait);
            }
            reason == Some(AttentionReason::WakeFailed) || workflow::publication_retry(task).await?
        }
        RetryKind::Publish => {
            workflow::publication_retry(task).await? && workflow::should_publish(task.id).await?
        }
        RetryKind::Cleanup => unreachable!("handled above"),
        RetryKind::Probe => status.active(),
        RetryKind::TurnDispatch => {
            if !matches!(reason, None | Some(AttentionReason::TurnFailed))
                || !workflow::dispatch_pending(task.id).await?
            {
                return Ok(Verdict::Drop);
            }
            // A wake that runs now, or waits for a task slot, resumes the pending turn when it ends; spend nothing while it waits.
            if store::wake_operation(task.id).await?.is_some()
                || store::wake_requested(task.id).await?
            {
                return Ok(Verdict::Wait);
            }
            true
        }
        RetryKind::CheckStart => reason.is_none() && workflow::check_start_pending(task.id).await?,
        RetryKind::TurnFailure => workflow::failed_turn_matches(task.id).await?,
        // The spent stall of a turn whose failed run waits for its own retry keeps its budget.
        RetryKind::StalledTurn if failed_turn_waits(task.id).await? => return Ok(Verdict::Wait),
        RetryKind::StalledTurn => match workflow::stalled_turn_state(task.id).await? {
            workflow::StalledTurnState::Ready => reason == Some(AttentionReason::TurnFailed),
            // Keep the spent row while the retried turn wakes, queues, or runs so a second stall
            // on the same turn parks for a person instead of retrying again.
            workflow::StalledTurnState::InFlight => return Ok(Verdict::Wait),
            workflow::StalledTurnState::Done => false,
        },
    };
    Ok(if retry { Verdict::Retry } else { Verdict::Drop })
}

/// Runs one due row of the tick's `snapshot`. The row is read again under the task lock and claimed with a conditional
/// update, so a tick that read it before another ran, pushed out or dropped it dispatches nothing.
pub(crate) async fn run(
    host: &Arc<dyn Host>,
    snapshot: &Retry,
    now: DateTime<Utc>,
) -> HostResult<()> {
    let id = snapshot.task;
    let lock = match host.try_lock(SLUG, &id.to_string()) {
        Ok(lock) => lock,
        Err(error) if error.code == "extension.busy" => return Ok(()),
        Err(error) => return Err(error),
    };
    let Some(retry) = due_row(id, snapshot.kind, now).await? else {
        return Ok(());
    };
    let retry = &retry;
    let Some(task) = store::get(id).await? else {
        return delete(id, retry.kind).await;
    };
    match verdict(&task, retry.kind).await? {
        // The run this retry waited for is no longer the task's failed turn: only the schedule goes, never the streak.
        Verdict::Drop if retry.kind == RetryKind::TurnFailure => {
            return tasks::transaction(unschedule_failed_turn(id)).await;
        }
        Verdict::Drop => return tasks::transaction(delete(id, retry.kind)).await,
        Verdict::Wait => return Ok(()),
        Verdict::Retry => {}
    }
    let policy = retry.kind.policy();
    // The probe counts its own unanswered probes; the tick only probes again, without the task lock.
    if retry.kind == RetryKind::Probe {
        drop(lock);
        if Box::pin(workflow::reconcile_active_turn(host, id, now)).await? {
            crate::park::schedule(id).await;
        }
        return Ok(());
    }
    // The failed run is confirmed again first, without the task lock. The claim commits with the prompt it sends.
    if retry.kind == RetryKind::TurnFailure {
        drop(lock);
        return Box::pin(workflow::retry_failed_turn(host, retry, now)).await;
    }
    if retry.attempts >= policy.max_attempts {
        exhausted(&task, retry).await?;
        drop(lock);
        if matches!(retry.kind, RetryKind::StalledTurn | RetryKind::TurnDispatch) {
            crate::park::schedule(id).await;
        }
        return Ok(());
    }
    // Claimed before the attempt, so a failure that records again or another tick never runs it twice.
    if !claim(retry, now).await? {
        return Ok(());
    }
    let attempts = retry.attempts + 1;
    tracing::info!(task = id, kind = %retry.kind, attempts, "Retrying a task step automatically");
    match retry.kind {
        // Each of these takes the task lock itself, so the tick lets go of it first.
        RetryKind::Start => {
            drop(lock);
            crate::lifecycle::retry_start(host, id).await?;
        }
        RetryKind::Wake => {
            drop(lock);
            crate::wake::retry(id).await?;
        }
        RetryKind::Publish => {
            drop(lock);
            crate::publish::schedule(Arc::clone(host), id);
        }
        RetryKind::Cleanup => {
            drop(lock);
            crate::merged::retry_cleanup(id, attempts).await;
        }
        RetryKind::Probe | RetryKind::TurnFailure => {}
        // These run under the task lock, as the Hub's start runs them.
        RetryKind::TurnDispatch => {
            workflow::dispatch_with_host(host, id).await?;
            let attempt = if attempts >= policy.max_attempts {
                DispatchAttempt::Final
            } else {
                DispatchAttempt::Retryable
            };
            if settle_turn_dispatch(id, attempt).await? {
                drop(lock);
                crate::park::schedule(id).await;
            }
        }
        RetryKind::CheckStart => {
            if let Some(pending) = workflow::pending_check(id).await?
                && let Err(error) = crate::check::start(host, id, pending).await
            {
                tasks::transaction(record(id, retry.kind, &error.message, None)).await?;
                return Err(error);
            }
            settle(id, retry.kind).await?;
        }
        RetryKind::StalledTurn => {
            workflow::retry_stalled_turn(host, id).await?;
        }
    }
    Ok(())
}

/// Counts one attempt of `retry` and moves its next one out, only while the row is as read and due at `now`. The error is
/// the attempt's own, so it goes until the attempt fails too. Answers whether this caller claimed it.
pub(crate) async fn claim(retry: &Retry, now: DateTime<Utc>) -> HostResult<bool> {
    let attempts = retry.attempts + 1;
    let claimed = store::sql(
        "UPDATE task_retries SET attempts = ?3, next_at = ?4, last_error = NULL, scheduled_run = NULL
         WHERE task_id = ?1 AND kind = ?2 AND attempts = ?5 AND next_at <= ?6 AND scheduled_run IS ?7",
    )?
    .bind(retry.task)
    .bind(retry.kind.as_str())
    .bind(i64::from(attempts))
    .bind(store::ts(now + retry.kind.policy().backoff(attempts)))
    .bind(i64::from(retry.attempts))
    .bind(store::ts(now))
    .bind(retry.run.as_deref())
    .update()
    .await
    .map_err(crate::database_error)?;
    Ok(claimed == 1)
}

/// Whether a `TurnDispatch` attempt is the last one in its retry budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DispatchAttempt {
    /// Retries remain after this attempt (or no retry row existed yet).
    Retryable,
    /// This attempt spent the final slot in the retry budget.
    Final,
}

/// What Hub startup recovery does with a pending step that may have a waiting automatic retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingClaim {
    /// Run it now: no retry waited (`DispatchAttempt::Retryable`), or a due one was claimed.
    Run(DispatchAttempt),
    /// A retry waits for its backoff, or another caller claimed it.
    Wait,
    /// The retries are spent: the task is flagged for `task:start`.
    Spent,
}

/// Claims `task`'s waiting retry of `kind` under the caller's task lock, so a Hub restart keeps
/// the retry's backoff and budget.
pub(crate) async fn claim_pending(
    task: &Row,
    kind: RetryKind,
    now: DateTime<Utc>,
) -> HostResult<PendingClaim> {
    if get(task.id, kind).await?.is_none() {
        return Ok(PendingClaim::Run(DispatchAttempt::Retryable));
    }
    if verdict(task, kind).await? == Verdict::Wait {
        return Ok(PendingClaim::Wait);
    }
    let Some(retry) = due_row(task.id, kind, now).await? else {
        return Ok(PendingClaim::Wait);
    };
    if retry.attempts >= kind.policy().max_attempts {
        exhausted(task, &retry).await?;
        return Ok(PendingClaim::Spent);
    }
    Ok(if claim(&retry, now).await? {
        let attempt = if retry.attempts + 1 >= kind.policy().max_attempts {
            DispatchAttempt::Final
        } else {
            DispatchAttempt::Retryable
        };
        PendingClaim::Run(attempt)
    } else {
        PendingClaim::Wait
    })
}

/// Settles a `TurnDispatch` attempt that ran under the caller's task lock: drops the row once the
/// turn moved on, leaves it waiting while a wake runs, or exhausts it right away when the final
/// retry attempt already failed. Answers whether the retry was exhausted.
pub(crate) async fn settle_turn_dispatch(task: i64, attempt: DispatchAttempt) -> HostResult<bool> {
    let Some(row) = store::get(task).await? else {
        return Ok(false);
    };
    match verdict(&row, RetryKind::TurnDispatch).await? {
        Verdict::Drop => {
            delete(task, RetryKind::TurnDispatch).await?;
            return Ok(false);
        }
        Verdict::Wait => return Ok(false),
        Verdict::Retry => {}
    }
    if attempt == DispatchAttempt::Final
        && let Some(retry) = get(task, RetryKind::TurnDispatch).await?
        && retry.attempts >= RetryKind::TurnDispatch.policy().max_attempts
        && retry.last_error.is_some()
    {
        exhausted(&row, &retry).await?;
        return Ok(true);
    }
    Ok(false)
}

/// Drops the row of a step that ran under the tick's lock once the task no longer fails that way.
async fn settle(task: i64, kind: RetryKind) -> HostResult<()> {
    let Some(row) = store::get(task).await? else {
        return Ok(());
    };
    if verdict(&row, kind).await? == Verdict::Drop {
        delete(task, kind).await?;
    }
    Ok(())
}

/// The message of a correction delivery whose check never started, once its retries are spent.
const CHECK_START_MESSAGE: &str =
    "The Project check of the correction delivery did not start. Use task:start to retry it.";

/// The automatic retries of `retry` are spent: the row goes and the flag stays for its manual verb, saying so.
async fn exhausted(task: &Row, retry: &Retry) -> HostResult<()> {
    tracing::warn!(task = task.id, kind = %retry.kind, "Automatic task retries are exhausted");
    if retry.kind == RetryKind::TurnDispatch {
        return tasks::transaction(async {
            delete(task.id, retry.kind).await?;
            workflow::exhaust_dispatch(task.id, task.hold()).await?;
            workflow::changed(task.id).await
        })
        .await;
    }
    let (reason, message) = match task.hold() {
        Some(attention) => (
            attention.reason,
            attention
                .message
                .clone()
                .or_else(|| retry.last_error.clone())
                .unwrap_or_default(),
        ),
        None => (AttentionReason::CheckFailed, CHECK_START_MESSAGE.to_owned()),
    };
    let message = if message.contains(EXHAUSTED) {
        message
    } else {
        format!("{} {EXHAUSTED}", message.trim_end())
            .trim_start()
            .to_owned()
    };
    tasks::transaction(async {
        delete(task.id, retry.kind).await?;
        store::flag(task.id, reason, Some(&message), Utc::now()).await?;
        workflow::changed(task.id).await
    })
    .await
}

/// The message of a task whose node's Conn agent did not answer repeated probes.
pub(crate) const NODE_OFFLINE_MESSAGE: &str = "The Conn agent of the task instance's node did not answer repeated probes of the running turn. Use task:start once the node is back online.";

/// The active turn a probe asked about: its agent and Conn run.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Probed<'a> {
    pub agent: i64,
    pub run: &'a str,
}

/// An active-turn probe of `task` that the node's Conn agent did not answer. Under the task lock (nothing is counted
/// while another step holds it), and only while the probed turn is still the task's active turn and the task needs no
/// attention, the probes are counted; the last one the policy allows flags `node_offline` and drops the count. A reply
/// about an earlier turn changes nothing.
pub(crate) async fn probe_unknown(
    host: &dyn Host,
    task: i64,
    instance: Option<i64>,
    probed: Probed<'_>,
) -> HostResult<()> {
    let _lock = match host.try_lock(SLUG, &task.to_string()) {
        Ok(lock) => lock,
        Err(error) if error.code == "extension.busy" => return Ok(()),
        Err(error) => return Err(error),
    };
    let Some(row) = store::get(task).await? else {
        return Ok(());
    };
    // A task that already needs attention, `node_offline` included, keeps its reason: nothing is counted.
    if row.hold().is_some()
        || row.ended_at.is_some()
        || !tasks::status_of(&row)?.active()
        || !workflow::same_active_turn(task, probed.agent, probed.run).await?
    {
        return Ok(());
    }
    let node = match instance {
        Some(instance) => host.instance(instance).await?.map(|facts| facts.node),
        None => None,
    };
    let policy = RetryKind::Probe.policy();
    let next = Utc::now() + policy.backoff(0);
    tasks::transaction(async {
        let attempts = store::sql(
            "INSERT INTO task_retries (task_id, kind, attempts, next_at, last_error, node)
             VALUES (?1, 'probe', 1, ?2, 'unknown', (SELECT id FROM nodes WHERE name = ?3))
             ON CONFLICT (task_id, kind) DO UPDATE SET
                 attempts = task_retries.attempts + 1, next_at = excluded.next_at,
                 node = COALESCE(excluded.node, task_retries.node)
             RETURNING attempts",
        )?
        .bind(task)
        .bind(store::ts(next))
        .bind(node.as_deref())
        .scalar::<i64>()
        .await
        .map_err(crate::database_error)?
        .unwrap_or_default();
        if attempts < i64::from(policy.max_attempts) {
            return Ok(());
        }
        tracing::warn!(
            task,
            node,
            "The task instance's node did not answer repeated turn probes"
        );
        delete(task, RetryKind::Probe).await?;
        store::flag(
            task,
            AttentionReason::NodeOffline,
            Some(NODE_OFFLINE_MESSAGE),
            Utc::now(),
        )
        .await?;
        workflow::changed(task).await
    })
    .await
}

/// The active turn of `task` settled after its node answered: the probe count goes, and so does a `node_offline` flag.
pub(crate) async fn turn_settled(task: i64) -> HostResult<()> {
    tasks::transaction(clear_probe(task, Running::Yes)).await
}

/// The node's Conn agent answered an active-turn probe of `task`: when the probed turn is still the active one, the
/// count goes, and a `node_offline` flag clears when the turn is still running.
pub(crate) async fn probe_answered(
    task: i64,
    probed: Probed<'_>,
    running: Running,
) -> HostResult<()> {
    tasks::transaction(async {
        if workflow::same_active_turn(task, probed.agent, probed.run).await? {
            clear_probe(task, running).await?;
        }
        Ok(())
    })
    .await
}

/// Drops `task`'s probe count in the caller's transaction, and its `node_offline` flag when the turn still runs.
async fn clear_probe(task: i64, running: Running) -> HostResult<()> {
    delete(task, RetryKind::Probe).await?;
    if running == Running::Yes {
        workflow::reached_again(task).await?;
    }
    let offline = store::get(task).await?.is_some_and(|row| {
        row.attention
            .is_some_and(|attention| attention.reason == AttentionReason::NodeOffline)
    });
    if offline && running == Running::Yes && store::clear(task, Utc::now()).await? {
        workflow::changed(task).await?;
    }
    Ok(())
}

/// Whether a probe found the turn still running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Running {
    Yes,
    No,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_round_trip_and_policies_hold_their_budgets() {
        for kind in RetryKind::ALL {
            assert_eq!(kind.as_str().parse::<RetryKind>(), Ok(kind));
            let policy = kind.policy();
            assert!(
                policy.max_attempts > 0 && !policy.backoffs.is_empty(),
                "{kind}"
            );
        }
        let start = RetryKind::Start.policy();
        assert_eq!(start.max_attempts, 5);
        assert_eq!(start.backoff(0), TimeDelta::seconds(60));
        assert_eq!(start.backoff(4), TimeDelta::seconds(900));
        assert_eq!(start.backoff(9), TimeDelta::seconds(900));
        assert_eq!(RetryKind::Publish.policy().max_attempts, 3);
        assert_eq!(RetryKind::Wake.policy().max_attempts, 3);
        assert_eq!(
            RetryKind::Cleanup.policy().backoff(4),
            TimeDelta::seconds(3600)
        );
        assert_eq!(RetryKind::Probe.policy().max_attempts, 4);
        assert_eq!(
            RetryKind::TurnDispatch.policy().backoff(0),
            TimeDelta::seconds(30)
        );
        assert_eq!(RetryKind::StalledTurn.policy().max_attempts, 1);
        assert_eq!(
            RetryKind::StalledTurn.policy().backoff(0),
            TimeDelta::seconds(30)
        );
        let failure = RetryKind::TurnFailure.policy();
        assert_eq!(failure.max_attempts, 3);
        assert_eq!(
            [0, 1, 2, 3].map(|spent| failure.backoff(spent).num_seconds()),
            [15, 60, 180, 180]
        );
        assert!("park".parse::<RetryKind>().is_err());
    }

    #[test]
    fn holds_and_judgments_never_retry() {
        for reason in AttentionReason::ALL {
            let expected = !matches!(
                reason,
                AttentionReason::TurnFailed
                    | AttentionReason::PublishFailed
                    | AttentionReason::StartFailed
                    | AttentionReason::WakeFailed
                    | AttentionReason::CleanupFailed
                    // Nobody hears of the task, but its work goes on.
                    | AttentionReason::OwnerThreadMissing
                    | AttentionReason::OwnerThreadArchived
                    | AttentionReason::OwnerEnvironmentMissing
            );
            assert_eq!(held(*reason), expected, "{reason}");
        }
    }
}

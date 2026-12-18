//! Automatic retries of transient task failures (`task_retries`).
//!
//! A failure a later attempt may fix records one row per task and [`RetryKind`]; the flag that names it stays on the
//! task while the row waits, so a reader still sees why the task stopped. One scheduler [`tick`] runs every due row
//! under its [`Policy`]: it re-reads the task under its lock, drops a row whose task ended, changed or holds for a
//! person, and either retries the step or, once the budget is spent, leaves the flag for `task:start` (the single
//! manual resume verb; `task:complete` for a failed cleanup). The agent of a node that comes back pulls that node's
//! rows forward ([`tick_for_node`]).
//!
//! Intentional holds and judgment calls never retry: `agent_question`, `approval`, `review_limit`, `review_blocked`,
//! `missing_receipt`, `pull_request_merged`, `check_failed`, an expired `node_offline` and a start refused for a reason
//! no wait fixes (a `4xx` configuration or validation refusal).

use std::{fmt, str::FromStr, sync::Arc, time::Duration};

use chrono::{DateTime, TimeDelta, Utc};
use orbit_extension::{Host, HostResult};

use crate::{
    SLUG,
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
    /// A saved agent prompt Conn did not acknowledge (`turn_failed` without a positive refusal).
    TurnDispatch,
    /// A correction delivery's Project check that never started.
    CheckStart,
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
    const ALL: [Self; 7] = [
        Self::Start,
        Self::Wake,
        Self::Publish,
        Self::Cleanup,
        Self::Probe,
        Self::TurnDispatch,
        Self::CheckStart,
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
        }
    }

    /// The kind's one retry policy.
    pub(crate) const fn policy(self) -> Policy {
        const START: &[Duration] = &[secs(60), secs(180), secs(600), secs(900), secs(900)];
        const SHORT: &[Duration] = &[secs(60), secs(180), secs(600)];
        const CLEANUP: &[Duration] = &[secs(60), secs(180), secs(600), secs(1800), secs(3600)];
        const PROBE: &[Duration] = &[secs(60)];
        const TURN: &[Duration] = &[secs(30), secs(120), secs(300)];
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

/// Whether `reason` holds the task for a person or a judgment, so nothing retries it.
pub(crate) fn held(reason: AttentionReason) -> bool {
    matches!(
        reason,
        AttentionReason::AgentQuestion
            | AttentionReason::Approval
            | AttentionReason::ReviewLimit
            | AttentionReason::ReviewBlocked
            | AttentionReason::MissingReceipt
            | AttentionReason::PullRequestMerged
            | AttentionReason::CheckFailed
            | AttentionReason::NodeOffline
    )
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
         VALUES (?1, ?2, 0, ?3, ?4, ?5)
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

/// Drops every retry of `task`: a manual verb, a step that succeeded or the task's end.
pub(crate) async fn clear(task: i64) -> HostResult<()> {
    store::sql("DELETE FROM task_retries WHERE task_id = ?1")?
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

/// One waiting retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Retry {
    pub task: i64,
    pub kind: RetryKind,
    pub attempts: u32,
    pub last_error: Option<String>,
    pub node: Option<String>,
}

/// The rows due at `now`, oldest due first.
async fn due(now: DateTime<Utc>) -> HostResult<Vec<Retry>> {
    let rows = store::sql(
        "SELECT task_id, kind, attempts, last_error, node FROM task_retries
         WHERE next_at <= ?1 ORDER BY next_at, task_id",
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
        });
    }
    Ok(due)
}

/// The retry of `kind` that `task` waits for, if any.
#[cfg(test)]
pub(crate) async fn get(task: i64, kind: RetryKind) -> HostResult<Option<Retry>> {
    store::sql(
        "SELECT attempts, last_error, node FROM task_retries WHERE task_id = ?1 AND kind = ?2",
    )?
    .bind(task)
    .bind(kind.as_str())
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
    tick(&host).await
}

/// Runs every retry due now.
pub(crate) async fn tick(host: &Arc<dyn Host>) -> HostResult<()> {
    tick_at(host, Utc::now()).await
}

/// Runs every retry due at `now`, one task at a time. A task another step holds keeps its row for the next tick.
pub(crate) async fn tick_at(host: &Arc<dyn Host>, now: DateTime<Utc>) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    for retry in due(now).await? {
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

/// Node `node`'s agent is back: its rows are due now, as are the start and wake rows of tasks without a node when
/// `node` takes Linux task instances. Then every due row runs.
pub(crate) async fn tick_for_node(host: &Arc<dyn Host>, node: &str) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    let linux = crate::queue::is_eligible_linux_task_node(&host.linux_task_nodes().await?, node);
    let now = Utc::now();
    store::sql(
        "UPDATE task_retries SET next_at = ?1
         WHERE next_at > ?1 AND (node = ?2 OR (?3 AND node IS NULL AND kind IN ('start', 'wake')))",
    )?
    .bind(store::ts(now))
    .bind(node)
    .bind(linux)
    .statement()
    .await
    .map_err(crate::database_error)?;
    tick_at(host, now).await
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
    let reason = task.attention.as_ref().map(|attention| attention.reason);
    if task.ended_at.is_some() || status.ended() || reason.is_some_and(held) {
        return Ok(Verdict::Drop);
    }
    let retry = match kind {
        RetryKind::Start => {
            let binding = store::task_instance(task.id).await?;
            if binding.as_ref().is_some_and(|binding| binding.requested) {
                return Ok(Verdict::Wait);
            }
            status == TaskStatus::Todo
                && reason == Some(AttentionReason::StartFailed)
                && binding.is_none_or(|binding| binding.instance_id.is_none())
        }
        RetryKind::Wake => {
            reason == Some(AttentionReason::WakeFailed) || workflow::publication_retry(task).await?
        }
        RetryKind::Publish => {
            workflow::publication_retry(task).await? && workflow::should_publish(task.id).await?
        }
        RetryKind::Cleanup => {
            reason == Some(AttentionReason::CleanupFailed) && task.merged_at.is_some()
        }
        RetryKind::Probe => status.active(),
        RetryKind::TurnDispatch => {
            matches!(reason, None | Some(AttentionReason::TurnFailed))
                && workflow::dispatch_pending(task.id).await?
        }
        RetryKind::CheckStart => reason.is_none() && workflow::check_start_pending(task.id).await?,
    };
    Ok(if retry { Verdict::Retry } else { Verdict::Drop })
}

async fn run(host: &Arc<dyn Host>, retry: &Retry, now: DateTime<Utc>) -> HostResult<()> {
    let id = retry.task;
    let lock = match host.try_lock(SLUG, &id.to_string()) {
        Ok(lock) => lock,
        Err(error) if error.code == "extension.busy" => return Ok(()),
        Err(error) => return Err(error),
    };
    let Some(task) = store::get(id).await? else {
        return delete(id, retry.kind).await;
    };
    match verdict(&task, retry.kind).await? {
        Verdict::Drop => return delete(id, retry.kind).await,
        Verdict::Wait => return Ok(()),
        Verdict::Retry => {}
    }
    let policy = retry.kind.policy();
    // The probe counts its own unanswered probes; the tick only probes again, without the task lock.
    if retry.kind == RetryKind::Probe {
        drop(lock);
        workflow::reconcile_active_turn(host, id, now).await?;
        return Ok(());
    }
    if retry.attempts >= policy.max_attempts {
        return exhausted(&task, retry).await;
    }
    // Advanced before the attempt, so a failure that records again or a fast next tick never runs it twice.
    let attempts = retry.attempts + 1;
    store::sql(
        "UPDATE task_retries SET attempts = ?3, next_at = ?4 WHERE task_id = ?1 AND kind = ?2",
    )?
    .bind(id)
    .bind(retry.kind.as_str())
    .bind(i64::from(attempts))
    .bind(store::ts(now + policy.backoff(attempts)))
    .statement()
    .await
    .map_err(crate::database_error)?;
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
            crate::merged::schedule(id);
        }
        RetryKind::Probe => {}
        // These run under the task lock, as the Gateway's start runs them.
        RetryKind::TurnDispatch => {
            workflow::dispatch_with_host(host, id).await?;
            settle(id, retry.kind).await?;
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
    }
    Ok(())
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
    let (reason, message) = match &task.attention {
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
    tracing::warn!(task = task.id, kind = %retry.kind, "Automatic task retries are exhausted");
    tasks::transaction(async {
        delete(task.id, retry.kind).await?;
        store::flag(task.id, reason, Some(&message), Utc::now()).await?;
        workflow::changed(task.id).await
    })
    .await
}

/// The message of a task whose node's Conn agent did not answer repeated probes.
pub(crate) const NODE_OFFLINE_MESSAGE: &str = "The Conn agent of the task instance's node did not answer repeated probes of the running turn. Use task:start once the node is back online.";

/// An active-turn probe of `task` that the node's Conn agent did not answer. The probes are counted; the last one the
/// policy allows flags `node_offline` under the task lock (none while another step holds it) and drops the count. A
/// task that already needs attention, `node_offline` included, counts nothing.
pub(crate) async fn probe_unknown(
    host: &dyn Host,
    task: i64,
    instance: Option<i64>,
) -> HostResult<()> {
    let Some(row) = store::get(task).await? else {
        return Ok(());
    };
    // A task that already needs attention, `node_offline` included, keeps its reason: nothing is counted.
    if row.attention.is_some() {
        return Ok(());
    }
    let node = match instance {
        Some(instance) => host.instance(instance).await?.map(|facts| facts.node),
        None => None,
    };
    let policy = RetryKind::Probe.policy();
    let next = Utc::now() + policy.backoff(0);
    let attempts: i64 = tasks::transaction(async {
        store::sql(
            "INSERT INTO task_retries (task_id, kind, attempts, next_at, last_error, node)
             VALUES (?1, 'probe', 1, ?2, 'unknown', ?3)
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
        .map_err(crate::database_error)
        .map(Option::unwrap_or_default)
    })
    .await?;
    if attempts < i64::from(policy.max_attempts) {
        return Ok(());
    }
    let _lock = match host.try_lock(SLUG, &task.to_string()) {
        Ok(lock) => lock,
        Err(error) if error.code == "extension.busy" => return Ok(()),
        Err(error) => return Err(error),
    };
    tracing::warn!(
        task,
        node,
        "The task instance's node did not answer repeated turn probes"
    );
    tasks::transaction(async {
        delete(task, RetryKind::Probe).await?;
        if store::get(task).await?.is_some_and(|row| {
            row.ended_at.is_none()
                && row.attention.is_none()
                && tasks::status_of(&row).is_ok_and(TaskStatus::active)
        }) {
            store::flag(
                task,
                AttentionReason::NodeOffline,
                Some(NODE_OFFLINE_MESSAGE),
                Utc::now(),
            )
            .await?;
            workflow::changed(task).await?;
        }
        Ok(())
    })
    .await
}

/// The node's Conn agent answered an active-turn probe of `task`: the count goes, and a `node_offline` flag clears when
/// the turn is still running.
pub(crate) async fn probe_answered(task: i64, running: Running) -> HostResult<()> {
    tasks::transaction(async {
        delete(task, RetryKind::Probe).await?;
        let offline = store::get(task).await?.is_some_and(|row| {
            row.attention
                .is_some_and(|attention| attention.reason == AttentionReason::NodeOffline)
        });
        if offline && running == Running::Yes && store::clear(task, Utc::now()).await? {
            workflow::changed(task).await?;
        }
        Ok(())
    })
    .await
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
            );
            assert_eq!(held(*reason), expected, "{reason}");
        }
    }
}

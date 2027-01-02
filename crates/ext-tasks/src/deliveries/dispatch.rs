//! Sends the outbox. The rows of one owner thread go one at a time in `sequence` order, and one that cannot be sent holds
//! back the later ones: they would meet the same Conn Server.
//!
//! A new row and the return of the owner's Conn Server each send at once. Otherwise a failed row waits [`backoff`], which
//! the scheduler's minute tick looks at ([`retry_due`]), so a lost signal or a restart strands nothing.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, PoisonError},
};

use chrono::{DateTime, TimeDelta, Utc};
use futures::future::BoxFuture;
use orbit_extension::{Host, HostResult};
use orbit_proto::{
    conn::{TaskDelivery, TaskEventKind},
    rpc::{self, TaskDeliverReply},
};
use tokio::sync::watch;

use crate::{
    SLUG,
    model::{AttentionReason, TaskStatus},
    owner::Owner,
    store::{self, sql},
    tasks,
};

/// How long a sent or refused row stays readable.
const KEEP: TimeDelta = TimeDelta::days(7);

/// The wait after the `attempts`th failure in a row: 1, 2, 4 minutes and so on, at most 30.
fn backoff(attempts: u32) -> TimeDelta {
    TimeDelta::minutes(1_i64 << attempts.saturating_sub(1).min(5)).min(TimeDelta::minutes(30))
}

/// The owners whose rows are being sent now, and whether something asked again meanwhile. One per `Application`.
#[derive(Debug, Default)]
pub(crate) struct Dispatcher {
    sending: Mutex<HashMap<Owner, bool>>,
    running: watch::Sender<usize>,
    /// Tasks with an active in-process recovery (`task:start`, `task:wake`, `task:complete`, `task:cancel`).
    recovering: Mutex<HashMap<i64, usize>>,
}

async fn dispatcher() -> Arc<Dispatcher> {
    static FALLBACK: LazyLock<Arc<Dispatcher>> = LazyLock::new(Arc::default);
    laravel::resolve::<Dispatcher>()
        .await
        .map_or_else(|_| Arc::clone(&FALLBACK), Into::into)
}

/// Keeps a retried failure silent while an explicit recovery or wake handoff runs in this process.
/// Dropping the guard ends suppression immediately, and a Hub restart starts empty so an interrupted
/// operation cannot suppress future failure wakes.
pub(crate) struct RecoveryGuard {
    dispatcher: Arc<Dispatcher>,
    task: i64,
}

impl Drop for RecoveryGuard {
    fn drop(&mut self) {
        let mut recovering = self
            .dispatcher
            .recovering
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = recovering.get_mut(&self.task) {
            if *count <= 1 {
                recovering.remove(&self.task);
            } else {
                *count -= 1;
            }
        }
    }
}

pub(crate) async fn recovering(task: i64) -> RecoveryGuard {
    let dispatcher = dispatcher().await;
    *dispatcher
        .recovering
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(task)
        .or_default() += 1;
    RecoveryGuard { dispatcher, task }
}

pub(super) async fn is_recovering(task: i64) -> bool {
    dispatcher()
        .await
        .recovering
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(&task)
}

/// Waits until every send started so far has ended.
#[cfg(test)]
pub(crate) async fn settled() {
    let mut running = dispatcher().await.running.subscribe();
    let _ = running.wait_for(|running| *running == 0).await;
}

/// The one sender of an owner's rows. Dropping it, also unfinished, lets the next one start.
struct Sender {
    dispatcher: Arc<Dispatcher>,
    owner: Owner,
    done: bool,
}

impl Sender {
    /// `None` while another one sends, which then looks again.
    fn start(dispatcher: Arc<Dispatcher>, owner: Owner) -> Option<Self> {
        {
            let mut sending = dispatcher
                .sending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(again) = sending.get_mut(&owner) {
                *again = true;
                return None;
            }
            sending.insert(owner.clone(), false);
        }
        dispatcher.running.send_modify(|running| *running += 1);
        Some(Self {
            dispatcher,
            owner,
            done: false,
        })
    }

    /// Whether to look again. Otherwise this sender has ended, in the same step.
    fn again(&mut self) -> bool {
        let mut sending = self
            .dispatcher
            .sending
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(again) = sending.get_mut(&self.owner)
            && std::mem::take(again)
        {
            return true;
        }
        sending.remove(&self.owner);
        self.done = true;
        false
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        if !self.done {
            self.dispatcher
                .sending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.owner);
        }
        self.dispatcher.running.send_modify(|running| *running -= 1);
    }
}

/// Sends the owner's rows in the background, now. Boxed: a refused row can flag its task, which records the next one.
pub(super) fn wake(owner: Owner) -> BoxFuture<'static, ()> {
    Box::pin(async move {
        let Some(mut sender) = Sender::start(dispatcher().await, owner) else {
            return;
        };
        laravel::task::spawn(async move {
            loop {
                if let Err(error) = send_all(&sender.owner).await {
                    tracing::warn!(code = error.code, "Could not send a thread's task events");
                }
                if !sender.again() {
                    break;
                }
            }
        });
    })
}

/// The Conn Servers of `environments` may answer again: sends what waits for them.
pub(crate) async fn returned(environments: &[String]) -> HostResult<()> {
    let environments = serde_json::to_string(environments)
        .map_err(|error| crate::database_error(laravel::Error::msg(error.to_string())))?;
    let rows = sql("SELECT environment_id, thread_id FROM task_deliveries
         WHERE state = 'pending' AND environment_id IN (SELECT value FROM json_each(?1))
         GROUP BY environment_id, thread_id ORDER BY MIN(sequence)")?
    .bind(environments)
    .select()
    .await
    .map_err(store::Error::from)?;
    wake_each(&rows).await
}

/// Sends the rows whose backoff has passed at `now`, and drops the ones that were settled long ago.
pub(crate) async fn retry_due(now: DateTime<Utc>) -> HostResult<()> {
    sql("DELETE FROM task_deliveries WHERE state <> 'pending' AND updated_at < ?1")?
        .bind(store::ts(now - KEEP))
        .statement()
        .await
        .map_err(store::Error::from)?;
    let rows = sql("SELECT d.environment_id, d.thread_id FROM task_deliveries d
         JOIN (SELECT MIN(sequence) AS first FROM task_deliveries WHERE state = 'pending'
               GROUP BY environment_id, thread_id) ON first = d.sequence
         WHERE d.next_attempt_at <= ?1 ORDER BY d.sequence")?
    .bind(store::ts(now))
    .select()
    .await
    .map_err(store::Error::from)?;
    wake_each(&rows).await
}

async fn wake_each(owners: &[laravel::db::Row]) -> HostResult<()> {
    for row in owners {
        wake(Owner {
            environment_id: row.try_get(0).map_err(store::Error::from)?,
            thread_id: row.try_get(1).map_err(store::Error::from)?,
        })
        .await;
    }
    Ok(())
}

/// Sends the owner's rows in order until none is left or one has to wait.
async fn send_all(owner: &Owner) -> HostResult<()> {
    let host: Arc<dyn Host> = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?
        .into();
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    // Read the event and the facts that justify it together. Release the database before contacting Conn.
    while let Some(pending) = tasks::transaction(next(owner)).await? {
        let mut delivery = pending.event.clone();
        delivery.event_kind = pending.event.event_kind.for_agent();
        let reply =
            host.task_deliver(delivery)
                .await
                .unwrap_or_else(|error| TaskDeliverReply::Retryable {
                    code: error.code.to_owned(),
                    message: error.message,
                });
        if !settle(owner, &pending, &reply).await? {
            break;
        }
    }
    Ok(())
}

/// The owner's first pending row that still goes out.
async fn next(owner: &Owner) -> HostResult<Option<Pending>> {
    loop {
        let Some(row) = first(owner).await? else {
            return Ok(None);
        };
        let event = &row.event;
        // Settlement still belongs to the old owner, even after deletion or reassignment.
        if matches!(
            event.event_kind,
            TaskEventKind::Merged | TaskEventKind::Cancelled | TaskEventKind::OwnerUnbound
        ) {
            return Ok(Some(row));
        }
        if !row.superseded
            && let Some(task) = told_owner(owner, event.task.task_id).await?
            && task.created_at <= row.queued
        {
            // What waits about a turn goes out before a merge that came meanwhile. A cancel took it back.
            if row.turn && tasks::status_of(&task)? == TaskStatus::Completed {
                return Ok(Some(row));
            }
            if task.ended_at.is_none() && !tasks::status_of(&task)?.ended() {
                if super::facts::live(&task, event.event_kind, &event.task, row.queued).await? {
                    return Ok(Some(row));
                }
                if event.event_kind == TaskEventKind::TurnStalled {
                    super::release_obsolete_stall(&task, row.queued).await?;
                }
            }
        }
        sql("DELETE FROM task_deliveries WHERE sequence = ?1 AND state = 'pending'")?
            .bind(i64::try_from(event.sequence).unwrap_or(i64::MAX))
            .statement()
            .await
            .map_err(store::Error::from)?;
    }
}

/// A pending row.
struct Pending {
    event: TaskDelivery,
    attempts: u32,
    queued: DateTime<Utc>,
    /// A later row says all that this one does, or the Hub woke the owner for the end whose result this one brings.
    superseded: bool,
    /// It tells an agent turn, or brings its result.
    turn: bool,
    /// The run whose end it reports.
    ended_run: Option<String>,
}

/// Older queues can repeat the same wake. Only the last stall can name the current run.
/// A stale wake can follow the only ownership snapshot or a still-open gate. Only a
/// settlement supersedes a different kind without checking that the successor is live.
/// Nothing supersedes a row about an agent turn.
async fn first(owner: &Owner) -> HostResult<Option<Pending>> {
    let Some(row) = sql("SELECT sequence, kind, task, attempts, created_at,
         d.turn_run IS NULL AND EXISTS (SELECT 1 FROM task_deliveries n WHERE n.state = 'pending'
             AND n.environment_id = d.environment_id AND n.thread_id = d.thread_id
             AND n.task_id = d.task_id AND n.sequence > d.sequence
             AND (n.kind = d.kind OR n.kind IN ('merged', 'cancelled', 'owner_unbound')))
           OR d.task ->> '$.finishedAgent' IS NOT NULL AND EXISTS (SELECT 1 FROM task_owner_turns t
             WHERE t.task_id = d.task_id AND t.run_id = d.turn_run AND t.woken),
         EXISTS (SELECT 1 FROM task_owner_turns t
             WHERE t.task_id = d.task_id AND t.run_id = d.ended_run AND t.attached),
         d.turn_run IS NOT NULL, d.ended_run
         FROM task_deliveries d WHERE state = 'pending' AND environment_id = ?1 AND thread_id = ?2
         ORDER BY sequence LIMIT 1")?
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .select_one()
    .await
    .map_err(store::Error::from)?
    else {
        return Ok(None);
    };
    let read = || -> laravel::Result<(TaskDelivery, u32)> {
        let invalid =
            |error: serde_json::Error| laravel::Error::msg(format!("task event: {error}"));
        let sequence: i64 = row.try_get(0)?;
        let kind: String = row.try_get(1)?;
        let task: orbit_proto::conn::DeliveredTask =
            serde_json::from_str(&row.try_get::<String>(2)?).map_err(invalid)?;
        let event_kind: orbit_proto::conn::TaskEventKind =
            serde_json::from_value(serde_json::Value::String(kind)).map_err(invalid)?;
        // The rows go in order, so the answer about the turn came before the event about its end, and a retry reads the
        // same one.
        let told_by_conn: bool = row.try_get(6)?;
        let event = TaskDelivery {
            environment_id: owner.environment_id.clone(),
            thread_id: owner.thread_id.clone(),
            // The sequence is never given again, so no other event of the thread has this key, and a retry repeats it.
            event_key: format!(
                "task:{}:seq:{sequence}:{}",
                task.task_id,
                event_kind.as_str()
            ),
            sequence: u64::try_from(sequence)
                .map_err(|error| laravel::Error::msg(error.to_string()))?,
            event_kind,
            wake: event_kind.wakes() && !told_by_conn,
            task,
        };
        Ok((
            event,
            u32::try_from(row.try_get::<i64>(3)?).unwrap_or(u32::MAX),
        ))
    };
    let (event, attempts) = read().map_err(crate::database_error)?;
    Ok(Some(Pending {
        event,
        attempts,
        queued: store::parse_time(&row.try_get::<String>(4).map_err(store::Error::from)?)?,
        superseded: row.try_get(5).map_err(store::Error::from)?,
        turn: row.try_get(7).map_err(store::Error::from)?,
        ended_run: row.try_get(8).map_err(store::Error::from)?,
    }))
}

/// Records what became of `event`. Answers whether the owner's next row may go.
async fn settle(owner: &Owner, pending: &Pending, reply: &TaskDeliverReply) -> HostResult<bool> {
    let (event, attempts) = (&pending.event, pending.attempts);
    let now = Utc::now();
    let task = event.task.task_id;
    let (state, failures, next, error) = match reply {
        TaskDeliverReply::Delivered { .. } => {
            if attempts > 0 {
                tracing::info!(task, environment_id = %owner.environment_id, thread_id = %owner.thread_id,
                    attempts, "Task delivery recovered");
            }
            ("delivered", attempts, now, None)
        }
        TaskDeliverReply::Permanent { code, .. } => ("failed", attempts + 1, now, Some(code)),
        TaskDeliverReply::Retryable { code, message } => {
            let failures = attempts.saturating_add(1);
            let next_attempt_at = now + backoff(failures);
            tracing::warn!(task, environment_id = %owner.environment_id, thread_id = %owner.thread_id,
                code, message = %orbit_redact::redact_credentials(message), attempts = failures,
                %next_attempt_at, event = "task_delivery_retry");
            ("pending", failures, next_attempt_at, Some(code))
        }
    };
    let gone = tasks::transaction(async {
        if let TaskDeliverReply::Delivered { attached: true, .. } = reply
            && let Some(agent) = &event.task.active_agent
        {
            super::turns::attached(task, &agent.run_id, event.sequence).await?;
        }
        if matches!(reply, TaskDeliverReply::Delivered { synced: true, .. })
            && event.wake
            && let Some(run) = &pending.ended_run
        {
            super::turns::woken(task, run).await?;
        }
        let settled = sql("UPDATE task_deliveries SET state = ?2, attempts = ?3, next_attempt_at = ?4, last_error = ?5, updated_at = ?6
             WHERE sequence = ?1 AND state = 'pending'")?
        .bind(i64::try_from(event.sequence).unwrap_or(i64::MAX))
        .bind(state)
        .bind(i64::from(failures))
        .bind(store::ts(next))
        .bind(error)
        .bind(store::ts(now))
        .update()
        .await
        .map_err(store::Error::from)?;
        if settled == 0 {
            // The task left its owner while the event was on its way. The answer is about that ownership, also when the
            // same thread owns the task again.
            return Ok(false);
        }
        match reply {
            TaskDeliverReply::Delivered { posted, synced, .. } => {
                // Any answer proves that the environment is back. An archived thread still takes the silent events, so
                // only a wake proves that it is.
                let over: &[AttentionReason] = match (posted, synced) {
                    (true, _) => &[
                        AttentionReason::OwnerEnvironmentMissing,
                        AttentionReason::OwnerThreadMissing,
                        AttentionReason::OwnerThreadArchived,
                    ],
                    (false, true) => &[
                        AttentionReason::OwnerEnvironmentMissing,
                        AttentionReason::OwnerThreadMissing,
                    ],
                    (false, false) => &[AttentionReason::OwnerEnvironmentMissing],
                };
                reached(owner, task, over).await?;
                Ok(false)
            }
            TaskDeliverReply::Permanent { code, .. } => match code.as_str() {
                rpc::ENVIRONMENT_MISSING => {
                    lost(owner, task, AttentionReason::OwnerEnvironmentMissing).await
                }
                rpc::THREAD_MISSING => {
                    lost(owner, task, AttentionReason::OwnerThreadMissing).await
                }
                rpc::THREAD_ARCHIVED => {
                    lost(owner, task, AttentionReason::OwnerThreadArchived).await
                }
                _ => Ok(false),
            },
            TaskDeliverReply::Retryable { .. } => Ok(false),
        }
    })
    .await?;
    if let TaskDeliverReply::Permanent { code, message } = reply {
        tracing::warn!(
            task,
            code,
            message,
            kind = event.event_kind.as_str(),
            "A task event cannot be delivered"
        );
    }
    if gone {
        // Nobody steers the task: once nothing of it runs, it lets go of its owner's slot.
        crate::park::schedule(task).await;
    }
    Ok(!matches!(reply, TaskDeliverReply::Retryable { .. }))
}

/// Flags `task` when `owner`, which cannot be told for `reason`, still owns it. An attention that already waits for
/// a person stays: its reason decides how the task goes on, and the row keeps the refusal. Answers whether the task is
/// still the owner's.
async fn lost(owner: &Owner, task: i64, reason: AttentionReason) -> HostResult<bool> {
    let Some(row) = owned(owner, task).await? else {
        return Ok(false);
    };
    let known = row
        .attention
        .as_ref()
        .is_some_and(|attention| attention.reason == reason);
    if !known && row.hold().is_none() {
        let message = match reason {
            AttentionReason::OwnerThreadArchived => {
                "The Conn thread that owns the task is archived and cannot be woken. Unarchive it, or give the task another owner with task:update."
            }
            AttentionReason::OwnerEnvironmentMissing => {
                "The Hub no longer knows the Conn environment of the thread that owns the task, as its Instance or node was removed. Give the task another owner with task:update."
            }
            _ => {
                "The Conn thread that owns the task no longer exists. Give the task another owner with task:update."
            }
        };
        store::flag(task, reason, Some(message), Utc::now()).await?;
        tasks::publish(tasks::UPDATED, task).await?;
    }
    Ok(true)
}

/// Clears what [`lost`] flagged for one of the reasons in `over`: the thread takes events again.
async fn reached(owner: &Owner, task: i64, over: &[AttentionReason]) -> HostResult<()> {
    if let Some(row) = owned(owner, task).await?
        && row
            .attention
            .as_ref()
            .is_some_and(|attention| over.contains(&attention.reason))
    {
        store::clear(task, Utc::now()).await?;
        tasks::publish(tasks::UPDATED, task).await?;
    }
    Ok(())
}

/// The task `task` while `owner` owns it, or owned it when it ended.
async fn told_owner(owner: &Owner, task: i64) -> HostResult<Option<store::Row>> {
    Ok(store::get(task)
        .await?
        .filter(|row| row.owner.as_ref() == Some(owner)))
}

/// The open task `task` while `owner` owns it.
async fn owned(owner: &Owner, task: i64) -> HostResult<Option<store::Row>> {
    Ok(told_owner(owner, task)
        .await?
        .filter(|row| row.ended_at.is_none()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_backoff_doubles_from_a_minute_to_half_an_hour() {
        let minutes: Vec<i64> = [1, 2, 3, 5, 6, 40, u32::MAX]
            .into_iter()
            .map(|attempts| backoff(attempts).num_minutes())
            .collect();
        assert_eq!(minutes, [1, 2, 4, 16, 30, 30, 30]);
    }
}

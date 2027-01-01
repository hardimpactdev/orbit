//! What a task tells the Conn thread that owns it (`task/owner-delivery`): a transactional outbox, `task_deliveries`.
//!
//! Every change of a task ends in [`crate::tasks::publish`] or [`crate::workflow::changed`], in the change's own
//! transaction. Both call [`observe`], which compares the task with what its owner was last told and records the events
//! in between. So no step of the workflow names an event, and a change that rolls back tells nothing. The owner's other
//! open tasks are compared too, as their place in the queue or chain moves with this one.
//!
//! An accepted agent turn is such a change: the owner is told the turn (`activeAgent`), and its Conn Server attaches it as
//! a subagent and wakes the owner when it ends. So an event about the end of a turn that was attached is sent without a
//! wake ([`Facts::ended_run`]).
//!
//! [`dispatch`] sends the rows. `merged` and `cancelled` are a task's last event: nothing follows them.

mod dispatch;
mod facts;

use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use orbit_extension::HostResult;
use orbit_proto::conn::{DeliveredTask, TaskEventKind};

use self::dispatch::is_recovering;
#[cfg(test)]
pub(crate) use self::dispatch::settled;
pub(crate) use self::dispatch::{Dispatcher, recovering, retry_due, returned};
use self::facts::{Facts, Seen};
use crate::{
    owner::Owner,
    store::{self, Row, sql},
    tasks, workflow,
};

/// How long a turn can go without observable progress before its owner is told.
pub(crate) const LONG_TURN: Duration = Duration::from_mins(15);

/// Whom a task last told what.
struct Told {
    owner: Owner,
    seen: Option<Seen>,
    ended: bool,
}

async fn told(task: i64) -> store::Result<Option<Told>> {
    let Some(row) = sql("SELECT environment_id, thread_id, seen, ended
         FROM task_delivery_states WHERE task_id = ?1")?
    .bind(task)
    .select_one()
    .await?
    else {
        return Ok(None);
    };
    Ok(Some(Told {
        owner: Owner {
            environment_id: row.try_get(0)?,
            thread_id: row.try_get(1)?,
        },
        // A form another version stored counts as nothing told, so the next change tells the whole task again.
        seen: row
            .try_get::<Option<String>>(2)?
            .and_then(|text| serde_json::from_str(&text).ok()),
        ended: row.try_get(3)?,
    }))
}

/// Records what changed for the owner of `task` since it was last told, in the caller's transaction. Boxed: every change
/// of a task awaits it.
pub(crate) fn observe(task: i64) -> BoxFuture<'static, HostResult<()>> {
    Box::pin(async move {
        // Most tasks have no owner: they cost one lookup.
        let concerns = sql(
            "SELECT owner_thread_id IS NOT NULL OR EXISTS (SELECT 1 FROM task_delivery_states WHERE task_id = tasks.id)
             FROM tasks WHERE id = ?1 AND parent_id IS NULL",
        )?
        .bind(task)
        .scalar::<bool>()
        .await
        .map_err(store::Error::from)?;
        if concerns != Some(true) {
            return Ok(());
        }
        tasks::transaction(async {
            let row = tasks::find(task).await?;
            let before = told(task).await?;
            let earlier = before
                .as_ref()
                .map(|told| told.owner.clone())
                .filter(|owner| Some(owner) != row.owner.as_ref());
            Box::pin(tell(&row, before)).await?;
            for owner in [earlier.as_ref(), row.owner.as_ref()].into_iter().flatten() {
                Box::pin(observe_others(owner, task)).await?;
            }
            Ok(())
        })
        .await
    })
}

/// [`observe`] for the open tasks of `owner` other than `task`, which just changed.
async fn observe_others(owner: &Owner, task: i64) -> HostResult<()> {
    let others: Vec<i64> = sql("SELECT id FROM tasks
         WHERE owner_environment_id = ?1 AND owner_thread_id = ?2 AND parent_id IS NULL AND ended_at IS NULL AND id <> ?3
         ORDER BY id")?
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .bind(task)
    .select()
    .await
    .map_err(store::Error::from)?
    .iter()
    .map(|row| row.try_get(0).map_err(store::Error::from))
    .collect::<store::Result<_>>()?;
    for other in others {
        Box::pin(tell(&tasks::find(other).await?, told(other).await?)).await?;
    }
    Ok(())
}

/// Records the events between what `task` last `told` and the task as it is now.
async fn tell(task: &Row, told: Option<Told>) -> HostResult<()> {
    let ended = tasks::status_of(task)?.ended();
    if told.as_ref().map_or(ended, |told| told.ended) {
        return Ok(());
    }
    let mut facts = Facts::read(task).await?;
    let same = told
        .as_ref()
        .is_some_and(|told| Some(&told.owner) == task.owner.as_ref());
    if same {
        facts.follow(told.as_ref().and_then(|told| told.seen.as_ref()));
    }
    let kind = if same {
        facts.event(told.as_ref().and_then(|told| told.seen.as_ref()))
    } else {
        if let Some(told) = &told {
            enqueue(
                &told.owner,
                task,
                TaskEventKind::OwnerUnbound,
                facts.unbound(),
                None,
            )
            .await?;
        }
        Some(TaskEventKind::StateChanged)
    };
    let Some(owner) = &task.owner else {
        sql("DELETE FROM task_delivery_states WHERE task_id = ?1")?
            .bind(task.id)
            .statement()
            .await
            .map_err(store::Error::from)?;
        return Ok(());
    };
    let Some(kind) = kind else {
        return Ok(());
    };
    enqueue(owner, task, kind, facts.told(kind), facts.ended_run(kind)).await?;
    let seen = serde_json::to_string(facts.seen())
        .map_err(|error| crate::database_error(laravel::Error::msg(error.to_string())))?;
    sql(
        "INSERT INTO task_delivery_states (task_id, environment_id, thread_id, seen, ended) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (task_id) DO UPDATE SET
             attached_run = CASE WHEN environment_id = excluded.environment_id AND thread_id = excluded.thread_id
                 THEN attached_run END,
             environment_id = excluded.environment_id,
             thread_id = excluded.thread_id, seen = excluded.seen, ended = excluded.ended",
    )?
    .bind(task.id)
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .bind(seen)
    .bind(ended)
    .statement()
    .await
    .map_err(store::Error::from)?;
    Ok(())
}

/// Replace only pending snapshots of this task lifetime. A silent update must leave any wake or settlement intact.
async fn enqueue(
    owner: &Owner,
    row: &Row,
    kind: TaskEventKind,
    task: DeliveredTask,
    ended_run: Option<&str>,
) -> HostResult<()> {
    enqueue_at(owner, row, kind, task, ended_run, Utc::now()).await
}

async fn enqueue_at(
    owner: &Owner,
    row: &Row,
    kind: TaskEventKind,
    task: DeliveredTask,
    ended_run: Option<&str>,
    created_at: DateTime<Utc>,
) -> HostResult<()> {
    // A node_offline wake replaces a pending stall here, before the sender can discard it.
    if row.node_offline()
        && kind == TaskEventKind::NeedsAttention
        && let Some(queued) = pending_stall(owner, row).await?
    {
        release_obsolete_stall(row, queued).await?;
    }
    sql("DELETE FROM task_deliveries
         WHERE state = 'pending' AND environment_id = ?1 AND thread_id = ?2 AND task_id = ?3 AND created_at >= ?4
           AND (?5 OR kind = 'state_changed')")?
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .bind(row.id)
    .bind(store::ts(row.created_at))
    .bind(kind.wakes() || kind == TaskEventKind::OwnerUnbound)
    .statement()
    .await
    .map_err(store::Error::from)?;
    let text = serde_json::to_string(&task)
        .map_err(|error| crate::database_error(laravel::Error::msg(error.to_string())))?;
    let now = Utc::now();
    sql(
        "INSERT INTO task_deliveries
             (task_id, environment_id, thread_id, kind, task, ended_run, next_attempt_at, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?8, ?6, ?7, ?6)",
    )?
    .bind(task.task_id)
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .bind(kind.as_str())
    .bind(text)
    .bind(store::ts(now))
    .bind(store::ts(created_at))
    .bind(ended_run)
    .statement()
    .await
    .map_err(store::Error::from)?;
    let owner = owner.clone();
    laravel::db::after_commit(move || async move {
        dispatch::wake(owner).await;
        Ok(())
    })
    .await
    .map_err(crate::database_error)
}

/// Tells the owner of `task` that it no longer owns the task, in the transaction that deletes it and before it does.
pub(crate) async fn deleting(task: &Row) -> HostResult<()> {
    let told = told(task.id).await?;
    if let Some(owner) = told.map(|told| told.owner).as_ref().or(task.owner.as_ref()) {
        let task_left = Box::pin(Facts::read(task)).await?.unbound();
        enqueue(owner, task, TaskEventKind::OwnerUnbound, task_left, None).await?;
    }
    Ok(())
}

/// After [`deleting`], once the row is gone: the owner's other tasks move up.
pub(crate) async fn deleted(task: &Row) -> HostResult<()> {
    match &task.owner {
        Some(owner) => observe_others(owner, task.id).await,
        None => Ok(()),
    }
}

/// Tell the owner once per accepted run after more than `limit` without progress.
/// A change of owner during the same run does not repeat the wake.
pub(crate) async fn long_turns(now: DateTime<Utc>, limit: Duration) -> HostResult<()> {
    let owned: Vec<i64> = sql("SELECT id FROM tasks
         WHERE owner_thread_id IS NOT NULL AND parent_id IS NULL AND status IN ('running', 'reviewing', 'waiting_for_review')
         ORDER BY id")?
    .select()
    .await
    .map_err(store::Error::from)?
    .iter()
    .map(|row| row.try_get(0).map_err(store::Error::from))
    .collect::<store::Result<_>>()?;
    for task in owned {
        tasks::transaction(long_turn(task, now, limit)).await?;
    }
    Ok(())
}

/// Whether a `turn_stalled` queued at `queued` still reflects an inactive run whose latest progress is `last_progress_at`.
pub(super) fn stall_still_live(
    queued: DateTime<Utc>,
    last_progress_at: DateTime<Utc>,
    limit: Duration,
) -> bool {
    (queued - last_progress_at)
        .to_std()
        .is_ok_and(|elapsed| elapsed > limit)
}

/// An undelivered stall no longer counts after progress resumes or the node goes offline.
pub(super) async fn release_obsolete_stall(row: &Row, queued: DateTime<Utc>) -> HostResult<()> {
    let task = row.id;
    let Some(turn) = workflow::gate::standing(task).await?.turn else {
        return Ok(());
    };
    if !row.node_offline() && stall_still_live(queued, turn.last_progress_at, LONG_TURN) {
        return Ok(());
    }
    sql("DELETE FROM task_stalled_runs WHERE task_id = ?1 AND run_id = ?2")?
        .bind(task)
        .bind(&turn.run_id)
        .statement()
        .await
        .map_err(store::Error::from)?;
    Ok(())
}

async fn pending_stall(owner: &Owner, row: &Row) -> HostResult<Option<DateTime<Utc>>> {
    let created_at = sql("SELECT created_at FROM task_deliveries
         WHERE state = 'pending' AND environment_id = ?1 AND thread_id = ?2
           AND task_id = ?3 AND kind = 'turn_stalled' AND created_at >= ?4
         ORDER BY sequence DESC LIMIT 1")?
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .bind(row.id)
    .bind(store::ts(row.created_at))
    .scalar::<String>()
    .await
    .map_err(store::Error::from)?;
    Ok(created_at.as_deref().map(store::parse_time).transpose()?)
}

async fn long_turn(task: i64, now: DateTime<Utc>, limit: Duration) -> HostResult<()> {
    let Some(row) = store::get(task).await? else {
        return Ok(());
    };
    if row.node_offline() {
        return Ok(());
    }
    let Some(turn) = workflow::gate::standing(task).await?.turn else {
        return Ok(());
    };
    let Some(elapsed) = (now - turn.last_progress_at)
        .to_std()
        .ok()
        .filter(|elapsed| *elapsed > limit)
    else {
        return Ok(());
    };
    observe(task).await?;
    let (Some(owner), Some(told)) = (&row.owner, told(task).await?) else {
        return Ok(());
    };
    if told.ended {
        return Ok(());
    }
    // Kept for the task, not for its owner: whoever binds the task knows the turn it is at.
    let first = sql(
        "INSERT INTO task_stalled_runs (task_id, run_id) VALUES (?1, ?2)
         ON CONFLICT (task_id) DO UPDATE SET run_id = excluded.run_id WHERE run_id <> excluded.run_id",
    )?
    .bind(task)
    .bind(&turn.run_id)
    .update()
    .await
    .map_err(store::Error::from)?;
    if first == 0
        && pending_stall(owner, &row)
            .await?
            .is_none_or(|queued| stall_still_live(queued, turn.last_progress_at, limit))
    {
        return Ok(());
    }
    let mut event = Facts::read(&row).await?.told(TaskEventKind::TurnStalled);
    event.summary = Some(format!(
        "{}: the {} turn has made no progress for {} minutes (stage {}).",
        event.task_key,
        turn.role.as_str(),
        elapsed.as_secs() / 60,
        event.stage
    ));
    enqueue_at(owner, &row, TaskEventKind::TurnStalled, event, None, now).await
}

#[cfg(test)]
mod tests;

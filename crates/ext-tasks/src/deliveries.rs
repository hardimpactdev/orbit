//! What a task tells the Conn thread that owns it (`task/owner-delivery`): a transactional outbox, `task_deliveries`.
//!
//! Every change of a task ends in [`crate::tasks::publish`] or [`crate::workflow::changed`], in the change's own
//! transaction. Both call [`observe`], which compares the task with what its owner was last told and records the events
//! in between. So no step of the workflow names an event, and a change that rolls back tells nothing. The owner's other
//! open tasks are compared too, as their place in the queue or chain moves with this one.
//!
//! [`dispatch`] sends the rows. `merged` and `cancelled` are a task's last event: nothing follows them.

mod dispatch;
mod facts;

use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use orbit_extension::HostResult;
use orbit_proto::conn::{DeliveredTask, TaskEventKind};

#[cfg(test)]
pub(crate) use self::dispatch::settled;
pub(crate) use self::dispatch::{Dispatcher, retry_due, returned};
use self::facts::{Facts, Seen};
use crate::{
    owner::Owner,
    store::{self, Row, sql},
    tasks, workflow,
};

/// How long one agent turn runs before its owner is told once.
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
            tell(&row, before).await?;
            for owner in [earlier.as_ref(), row.owner.as_ref()].into_iter().flatten() {
                observe_others(owner, task).await?;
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
        tell(&tasks::find(other).await?, told(other).await?).await?;
    }
    Ok(())
}

/// Records the events between what `task` last `told` and the task as it is now.
async fn tell(task: &Row, told: Option<Told>) -> HostResult<()> {
    let ended = tasks::status_of(task)?.ended();
    if told.as_ref().map_or(ended, |told| told.ended) {
        return Ok(());
    }
    let facts = Facts::read(task).await?;
    let same = told
        .as_ref()
        .is_some_and(|told| Some(&told.owner) == task.owner.as_ref());
    let kinds = if same {
        facts.events(told.as_ref().and_then(|told| told.seen.as_ref()))
    } else {
        if let Some(told) = &told {
            unbind(&told.owner, task, &facts).await?;
        }
        vec![TaskEventKind::StateChanged]
    };
    let Some(owner) = &task.owner else {
        sql("DELETE FROM task_delivery_states WHERE task_id = ?1")?
            .bind(task.id)
            .statement()
            .await
            .map_err(store::Error::from)?;
        return Ok(());
    };
    if kinds.is_empty() {
        return Ok(());
    }
    for kind in kinds {
        enqueue(owner, kind, facts.told(kind)).await?;
    }
    let seen = serde_json::to_string(facts.seen())
        .map_err(|error| crate::database_error(laravel::Error::msg(error.to_string())))?;
    sql(
        "INSERT INTO task_delivery_states (task_id, environment_id, thread_id, seen, ended) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (task_id) DO UPDATE SET environment_id = excluded.environment_id,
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

/// Tells `owner` that `task` left it, in the caller's transaction. That replaces what `owner` was not told yet: an event
/// from before would wake it for a task it no longer steers. The rows of an earlier task with this one's ID stay.
async fn unbind(owner: &Owner, task: &Row, facts: &Facts) -> HostResult<()> {
    sql("DELETE FROM task_deliveries
         WHERE state = 'pending' AND environment_id = ?1 AND thread_id = ?2 AND task_id = ?3 AND created_at >= ?4")?
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .bind(task.id)
    .bind(store::ts(task.created_at))
    .statement()
    .await
    .map_err(store::Error::from)?;
    enqueue(owner, TaskEventKind::OwnerUnbound, facts.unbound()).await
}

/// Adds one event to the outbox, in the caller's transaction, and sends it once that commits.
async fn enqueue(owner: &Owner, kind: TaskEventKind, task: DeliveredTask) -> HostResult<()> {
    let text = serde_json::to_string(&task)
        .map_err(|error| crate::database_error(laravel::Error::msg(error.to_string())))?;
    sql(
        "INSERT INTO task_deliveries
             (task_id, environment_id, thread_id, kind, task, next_attempt_at, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?6)",
    )?
    .bind(task.task_id)
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .bind(kind.as_str())
    .bind(text)
    .bind(store::ts(Utc::now()))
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
        let facts = Facts::read(task).await?;
        unbind(owner, task, &facts).await?;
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

/// Tells the owner of `task`, which waits at a gate, that its task instance woke, in the caller's transaction. Boxed: the
/// end of every wake awaits it.
pub(crate) fn woken(task: i64) -> BoxFuture<'static, HostResult<()>> {
    Box::pin(async move {
        observe(task).await?;
        let row = tasks::find(task).await?;
        let Some(owner) = row.owner.as_ref().filter(|_| row.ended_at.is_none()) else {
            return Ok(());
        };
        let kind = TaskEventKind::InstanceReady;
        enqueue(owner, kind, Facts::read(&row).await?.told(kind)).await
    })
}

/// Tells the owner of each task once about an agent turn that has run for more than `limit` at `now`. A turn is one
/// accepted run: the next one counts from its own start, and an owner bound during the same one is not told again.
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

async fn long_turn(task: i64, now: DateTime<Utc>, limit: Duration) -> HostResult<()> {
    let Some(row) = store::get(task).await? else {
        return Ok(());
    };
    let Some(turn) = workflow::gate::standing(task).await?.turn else {
        return Ok(());
    };
    let Some(elapsed) = (now - turn.accepted_at)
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
    if first == 0 {
        return Ok(());
    }
    let mut event = Facts::read(&row).await?.told(TaskEventKind::TurnStalled);
    event.summary = Some(format!(
        "{}: the {} turn has run for {} minutes (stage {}).",
        event.task_key,
        turn.role.as_str(),
        elapsed.as_secs() / 60,
        event.stage
    ));
    enqueue(owner, TaskEventKind::TurnStalled, event).await
}

#[cfg(test)]
mod tests;

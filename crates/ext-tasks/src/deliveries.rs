//! What a task tells the Conn thread that owns it (`task/owner-delivery`): a transactional outbox, `task_deliveries`.
//!
//! Every change of a task ends in [`crate::tasks::publish`] or [`crate::workflow::changed`], in the change's own
//! transaction. Both call [`observe`], which compares the task with what its owner was last told and records the events
//! in between. So no step of the workflow names an event, and a change that rolls back tells nothing. The owner's other
//! open tasks are compared too, as their place in the queue or chain moves with this one.
//!
//! An accepted agent turn is such a change: the owner is told the turn (`activeAgent`), and its Conn Server attaches it as
//! a subagent and wakes the owner when it ends. So an event about the end of a turn that was attached is sent without a
//! wake ([`Facts::ended_run`]). The event that tells a turn, and the one that brings its result from a sleeping task
//! instance, wait for their answer whatever follows them ([`turns`]): only the end of the ownership or a cancel takes
//! them back.
//!
//! [`dispatch`] sends the rows. `merged` and `cancelled` are a task's last event: nothing follows them.

mod dispatch;
mod facts;
mod turns;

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
pub(crate) use self::turns::{confirm, threads};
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
    } else {
        turns::forget(task.id).await?;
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
                About::default(),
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
    // Nobody can read the agents' threads in an instance that sleeps, or that the end of the task removes.
    let gone = facts.asleep() || kind == Some(TaskEventKind::Merged);
    if gone && kind != Some(TaskEventKind::Cancelled) {
        // The end of the task cut off the turn that ran when its owner was last told.
        let cut_off = told
            .as_ref()
            .and_then(|told| told.seen.as_ref())
            .filter(|_| ended)
            .and_then(Seen::active_agent);
        let running = facts
            .active_agent()
            .or(cut_off)
            .map(|agent| agent.run_id.as_str());
        for result in turns::take_results(task.id, running).await? {
            let run = result.agent.run_id.clone();
            let about = About {
                turn: Some(&run),
                ..About::default()
            };
            let event = facts.with_result(result);
            enqueue(owner, task, TaskEventKind::StateChanged, event, about).await?;
        }
    }
    let Some(kind) = kind else {
        return Ok(());
    };
    let accepted = match facts.active_agent() {
        Some(agent) if !turns::known(task.id, &agent.run_id).await? => Some(agent),
        _ => None,
    };
    if accepted.is_none() || kind != TaskEventKind::StateChanged {
        let about = About {
            ended: facts.ended_run(kind),
            ..About::default()
        };
        enqueue(owner, task, kind, facts.told(kind), about).await?;
    }
    // After a wake of the same change: a new thread has no run to hold the subagent before it.
    if let Some(agent) = accepted {
        let about = About {
            turn: Some(&agent.run_id),
            ..About::default()
        };
        let event = facts.told(TaskEventKind::StateChanged);
        let sequence = enqueue(owner, task, TaskEventKind::StateChanged, event, about).await?;
        turns::tell(task.id, agent, sequence).await?;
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

/// What an event says about one agent turn.
#[derive(Debug, Clone, Copy, Default)]
struct About<'a> {
    /// It tells this run, or brings its result: see `task_deliveries.turn_run`.
    turn: Option<&'a str>,
    /// It reports the end of this run.
    ended: Option<&'a str>,
}

/// Replace only pending snapshots of this task lifetime, and an earlier event of the same kind. Each wake is an outcome of
/// its own: another one does not replace it, and the sender drops it once it no longer holds. A settlement replaces them
/// all, but only the end of the ownership or a cancel takes back what waits about a turn. Answers the event's sequence.
async fn enqueue(
    owner: &Owner,
    row: &Row,
    kind: TaskEventKind,
    task: DeliveredTask,
    about: About<'_>,
) -> HostResult<i64> {
    enqueue_at(owner, row, kind, task, about, Utc::now()).await
}

async fn enqueue_at(
    owner: &Owner,
    row: &Row,
    kind: TaskEventKind,
    task: DeliveredTask,
    about: About<'_>,
    created_at: DateTime<Utc>,
) -> HostResult<i64> {
    // A node_offline wake replaces a pending stall here, before the sender can discard it.
    if row.node_offline()
        && kind == TaskEventKind::NeedsAttention
        && let Some(queued) = pending_stall(owner, row).await?
    {
        release_obsolete_stall(row, queued).await?;
    }
    sql("DELETE FROM task_deliveries
         WHERE state = 'pending' AND environment_id = ?1 AND thread_id = ?2 AND task_id = ?3 AND created_at >= ?4
           AND (?5 OR kind = 'state_changed' OR kind = ?7) AND (?6 OR turn_run IS NULL)")?
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .bind(row.id)
    .bind(store::ts(row.created_at))
    .bind(matches!(
        kind,
        TaskEventKind::OwnerUnbound | TaskEventKind::Cancelled | TaskEventKind::Merged
    ))
    .bind(matches!(
        kind,
        TaskEventKind::OwnerUnbound | TaskEventKind::Cancelled
    ))
    .bind(kind.as_str())
    .statement()
    .await
    .map_err(store::Error::from)?;
    let text = serde_json::to_string(&task)
        .map_err(|error| crate::database_error(laravel::Error::msg(error.to_string())))?;
    let now = Utc::now();
    let sequence = sql(
        "INSERT INTO task_deliveries
             (task_id, environment_id, thread_id, kind, task, ended_run, turn_run, next_attempt_at, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?8, ?9, ?6, ?7, ?6) RETURNING sequence",
    )?
    .bind(task.task_id)
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .bind(kind.as_str())
    .bind(text)
    .bind(store::ts(now))
    .bind(store::ts(created_at))
    .bind(about.ended)
    .bind(about.turn)
    .scalar::<i64>()
    .await
    .map_err(store::Error::from)?
    .ok_or_else(|| crate::database_error(laravel::Error::msg("missing event sequence")))?;
    let owner = owner.clone();
    laravel::db::after_commit(move || async move {
        dispatch::wake(owner).await;
        Ok(())
    })
    .await
    .map_err(crate::database_error)?;
    Ok(sequence)
}

/// Tells the owner of `task` that it no longer owns the task, in the transaction that deletes it and before it does.
pub(crate) async fn deleting(task: &Row) -> HostResult<()> {
    let told = told(task.id).await?;
    if let Some(owner) = told.map(|told| told.owner).as_ref().or(task.owner.as_ref()) {
        let task_left = Box::pin(Facts::read(task)).await?.unbound();
        enqueue(
            owner,
            task,
            TaskEventKind::OwnerUnbound,
            task_left,
            About::default(),
        )
        .await?;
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
    let about = About::default();
    enqueue_at(owner, &row, TaskEventKind::TurnStalled, event, about, now).await?;
    Ok(())
}

#[cfg(test)]
mod tests;

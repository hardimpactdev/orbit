//! The Conn thread that owns a task, and the one task slot it may hold at a time (`task/start`, `task/slot-release`).
//!
//! A thread steers one task at a time, so a second `todo` task of the same owner waits with [`BUSY`] while another holds
//! a slot: its copy is being made, or its task instance is awake or about to wake. It waits as a blocked start does, with
//! no Instance, host, VM slot or place in a start queue.
//!
//! Nothing polls. Whatever frees a slot also wakes a start queue or ends a task, and both ask [`resume_free`], as does a
//! start that gives up its [`Claim`] without an Instance. The Hub's start resumes every requested start, which asks again.

use std::{
    collections::{BTreeSet, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use orbit_extension::{Host, HostResult, Refusal};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::{
    dependencies, lifecycle,
    model::TaskStatus,
    store::{self, Row, sql},
    tasks,
    validation::Errors,
    wake::{self, Platform},
};

/// The `start_waiting.code` of a start whose owner already holds a task slot, and the refusal of a wake or a new owner for
/// the same.
pub(crate) const BUSY: &str = "tasks.owner_busy";

/// The longest Conn environment or thread ID an owner takes.
const ID_MAX: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub(crate) struct Owner {
    pub environment_id: String,
    pub thread_id: String,
}

impl Owner {
    pub(crate) fn from_columns(
        environment_id: Option<String>,
        thread_id: Option<String>,
    ) -> Option<Self> {
        Some(Self {
            environment_id: environment_id?,
            thread_id: thread_id?,
        })
    }
}

/// Reads the `owner` field: `None` when it is absent, `Some(None)` when it is null, which unbinds the task.
#[expect(
    clippy::option_option,
    reason = "absent and null ask for different things"
)]
pub(crate) fn parse(e: &mut Errors, map: &Map<String, Value>) -> Option<Option<Owner>> {
    let value = map.get("owner")?;
    if value.is_null() {
        return Some(None);
    }
    let Some(owner) = value.as_object() else {
        e.add(
            "owner",
            "must be an object with environment_id and thread_id, or null",
        );
        return None;
    };
    for key in owner.keys() {
        if !matches!(key.as_str(), "environment_id" | "thread_id") {
            e.add(format!("owner.{key}"), "is not an owner field");
        }
    }
    let environment_id = e.required_text(owner, "owner", "environment_id", ID_MAX);
    let thread_id = e.required_text(owner, "owner", "thread_id", ID_MAX);
    Some(Some(Owner {
        environment_id: environment_id?.trim().to_owned(),
        thread_id: thread_id?.trim().to_owned(),
    }))
}

/// What asks for the owner's slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asks {
    /// A new start. It does not overtake a sleeping task that asked for a wake, which is at work.
    Start,
    /// The wake of a parked task.
    Wake,
}

/// The starts whose attempt asks core for its copy now. The attempt's records may still say that the start waits, as they
/// do for a start of the Linux queue until core admits it, so its claim says that it holds its owner's slot.
///
/// A claim is made in the transaction that finds the owner's slot free, and [`holder`] reads it in the transaction that
/// admits any other start, wake or owner. The database runs one of those at a time, so no two of an owner's tasks pass.
#[derive(Debug, Default)]
pub(crate) struct Claims(Mutex<BTreeSet<i64>>);

impl Claims {
    fn tasks(&self) -> MutexGuard<'_, BTreeSet<i64>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// As the JSON list the `holds_slot!` condition reads.
    fn list(&self) -> String {
        store::id_list(&self.tasks().iter().copied().collect::<Vec<_>>())
    }
}

/// One start's claim on its owner's slot, until its records say what became of the start.
#[derive(Debug)]
pub(crate) struct Claim {
    claims: Arc<Claims>,
    task: i64,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.claims.tasks().remove(&self.task);
    }
}

/// Claims the owner's slot for the start of `task`, in the transaction in which [`hold`] found it free.
pub(crate) async fn claim(task: i64) -> Claim {
    let claims = lifecycle::owner_claims().await;
    claims.tasks().insert(task);
    Claim { claims, task }
}

/// Whether open task `t` holds its owner's slot: `?1` are the [`Claims`], and `?2` is true for a new `todo` start
/// (`Asks::Start`), which must also wait behind any pending wake or open published pull request that still needs
/// attention or awaits merge under `auto_merge = 'on'`.
macro_rules! holds_slot {
    () => {
        "FROM tasks t LEFT JOIN task_instances b ON b.task_id = t.id
         LEFT JOIN instances i ON i.id = b.instance_id
         WHERE t.parent_id IS NULL AND t.ended_at IS NULL
           AND (
             CASE WHEN t.id IN (SELECT value FROM json_each(?1)) THEN 1
                  WHEN b.instance_id IS NULL
                  THEN b.active_owner IS NOT NULL AND b.start_requested_at IS NOT NULL
                       AND (b.waiting_code IS NULL OR b.slot_taken_at IS NOT NULL)
                  ELSE i.power <> 'asleep' OR EXISTS (SELECT 1 FROM operations o
                           WHERE o.id = b.wake_operation_id AND o.status IN ('queued', 'running')) END
             OR (?2 AND (
               b.wake_requested_at IS NOT NULL
               OR (
                 EXISTS (SELECT 1 FROM task_publications p WHERE p.task_id = t.id)
                 AND (
                   (t.status = 'waiting_for_review' AND t.merged_at IS NULL
                    AND EXISTS (SELECT 1 FROM task_project_settings s
                                WHERE s.project_id = t.project_id AND s.auto_merge = 'on'))
                   OR (t.attention_reason IS NOT NULL
                       AND t.attention_reason NOT IN (
                           'owner_thread_missing', 'owner_thread_archived', 'owner_environment_missing'
                       ))
                   OR EXISTS (SELECT 1 FROM task_conflict_rounds r
                              WHERE r.task_id = t.id AND r.completed_at IS NULL)
                   OR t.merge_hold IN (
                       'conflict_instance', 'conflict_host', 'conflict_conversation',
                       'conflict_moved', 'conflict_no_base', 'conflict_repeated', 'conflict_refused'
                   )
                   OR EXISTS (SELECT 1 FROM task_workflows w
                              WHERE w.task_id = t.id
                                AND json_extract(w.state, '$.gate.kind') = 'post_publish_attention'
                                AND COALESCE(json_extract(w.state, '$.gate.parked_by_user'), 0) = 0)
                 )
               )
             ))
           ) "
    };
}

/// Another open task of `task`'s owner that holds a slot now, as seen by what `asks` for one. Read in the transaction
/// that admits the start or wake.
pub(crate) async fn holder(task: &Row, asks: Asks) -> HostResult<Option<i64>> {
    let Some(owner) = &task.owner else {
        return Ok(None);
    };
    Ok(sql(concat!(
        "SELECT t.id ",
        holds_slot!(),
        "AND t.owner_environment_id = ?3 AND t.owner_thread_id = ?4 AND t.id <> ?5 ORDER BY t.id LIMIT 1"
    ))?
    .bind(lifecycle::owner_claims().await.list())
    .bind(asks == Asks::Start)
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .bind(task.id)
    .scalar::<i64>()
    .await
    .map_err(store::Error::from)?)
}

/// Refuses the owner `task` takes when `task` holds a slot and another task of that owner does too. Read in the
/// transaction that binds the owner. A start or wake that only waits is checked when it is admitted.
pub(crate) async fn check_slot(task: &Row) -> HostResult<()> {
    let holds = sql(concat!(
        "SELECT EXISTS (SELECT 1 ",
        holds_slot!(),
        "AND t.id = ?3)"
    ))?
    .bind(lifecycle::owner_claims().await.list())
    .bind(false)
    .bind(task.id)
    .scalar::<bool>()
    .await
    .map_err(store::Error::from)?
    .unwrap_or(false);
    if holds && let Some(holder) = holder(task, Asks::Wake).await? {
        return Err(Refusal::conflict(
            BUSY,
            format!(
                "This task holds a task slot, and its new owner already runs task #{holder}. Park one of them, or bind the owner once one parks or ends."
            ),
        ));
    }
    Ok(())
}

fn message(holder: i64) -> String {
    format!(
        "The task's owner is still handling task #{holder}. This start goes on once that task parks, resolves its open pull request, or ends."
    )
}

/// The refusal of a wake while the owner's task `holder` holds its slot.
pub(crate) fn busy(holder: i64) -> Refusal {
    Refusal::conflict(
        BUSY,
        format!(
            "The task's owner already runs task #{holder}. Park that task, or repeat the request once it parks or ends."
        ),
    )
}

/// Holds `task`'s requested start while its owner holds another slot, in the caller's transaction. Answers the wait and
/// the macOS host whose slot the start gave back, if any.
pub(crate) async fn hold(task: &Row) -> HostResult<Option<(String, Option<String>)>> {
    let Some(holder) = holder(task, Asks::Start).await? else {
        return Ok(None);
    };
    let message = message(holder);
    let freed = store::park_start(task.id, BUSY, &message, Utc::now()).await?;
    tasks::publish(tasks::UPDATED, task.id).await?;
    Ok(Some((message, freed)))
}

/// [`hold`] for a start path that has not begun its attempt, in its own transaction. Answers whether the start is held.
pub(crate) async fn held(host: &Arc<dyn Host>, id: i64) -> HostResult<bool> {
    let held = tasks::transaction(async {
        let Some(task) = store::get(id).await? else {
            return Ok(None);
        };
        if task.owner.is_none()
            || tasks::status_of(&task)? != TaskStatus::Todo
            || !store::start_record(id)
                .await?
                .is_some_and(|b| b.requested && b.instance_id.is_none())
        {
            return Ok(None);
        }
        hold(&task).await
    })
    .await?;
    if let Some((_, Some(_))) = held {
        crate::queue::wake(host).await;
    }
    Ok(held.is_some())
}

/// Resumes the wakes, and then the starts, oldest ready first, whose owner holds no slot any more, in the background.
/// Boxed: a start that ends resumes others, so the future types would recurse.
pub(crate) fn resume_free(host: &Arc<dyn Host>) -> BoxFuture<'static, HostResult<()>> {
    Box::pin(resume_waiting(Arc::clone(host), None))
}

/// [`resume_free`] for the queue of `drained`, which has just looked at the wakes of its own platform. The Linux queue must
/// not signal itself for a wake that still waits for its node.
pub(crate) fn resume_beside(
    host: &Arc<dyn Host>,
    drained: Platform,
) -> BoxFuture<'static, HostResult<()>> {
    Box::pin(resume_waiting(Arc::clone(host), Some(drained)))
}

/// After a start or wake of `task` ended without its slot: its owner's other waiting tasks may take it.
pub(crate) async fn released(host: &Arc<dyn Host>, task: i64) {
    let resumed = async {
        if store::get(task)
            .await?
            .is_some_and(|task| task.owner.is_some())
        {
            resume_free(host).await?;
        }
        Ok::<_, Refusal>(())
    };
    if let Err(error) = resumed.await {
        tracing::warn!(
            task,
            code = error.code,
            "Could not look at the owner's other waiting tasks"
        );
    }
}

/// Schedules [`resume_free`] once the caller's transaction commits, when the Hub host is available.
pub(crate) async fn resume_after_commit() -> HostResult<()> {
    laravel::db::after_commit(|| async {
        if let Ok(host) = laravel::resolve::<dyn Host>().await {
            let host: Arc<dyn Host> = host.into();
            if let Err(error) = resume_free(&host).await {
                tracing::warn!(
                    code = error.code,
                    "Could not resume the waiting tasks of a freed owner"
                );
            }
        }
        Ok(())
    })
    .await
    .map_err(crate::database_error)
}

async fn resume_waiting(host: Arc<dyn Host>, drained: Option<Platform>) -> HostResult<()> {
    let mut linux = false;
    let mut linux_owners = HashSet::new();
    let mut mac_wakes = Vec::new();
    for (id, mac) in store::requested_wakes().await? {
        let platform = if mac { Platform::Mac } else { Platform::Linux };
        let waiting_busy = store::wake_waiting_code(id).await?.as_deref() == Some(BUSY);
        // The end of a wake that runs decides about its own request.
        if drained == Some(platform)
            || (mac && !waiting_busy && wake::refused(id).await)
            || wake::running(&*host, id).await?.is_some()
        {
            continue;
        }
        if let Some(task) = store::get(id).await?
            && (task.owner.is_some() || waiting_busy)
            && holder(&task, Asks::Wake).await?.is_none()
        {
            if mac {
                // If an earlier higher-priority Linux wake for the same owner is being drained now, let `drain_linux`
                // try it first; its pass always follows up with `resume_beside(_, Platform::Linux)` for this Mac wake.
                if task
                    .owner
                    .as_ref()
                    .is_some_and(|owner| linux_owners.contains(owner))
                {
                    continue;
                }
                mac_wakes.push(id);
            } else {
                linux = true;
                if let Some(owner) = task.owner {
                    linux_owners.insert(owner);
                }
            }
        }
    }
    if !mac_wakes.is_empty() {
        wake::start_many(mac_wakes).await;
    }
    if linux {
        // One signal: the Linux queue admits its wakes in priority and request order.
        crate::queue::wake_linux(&host).await;
    }
    let waiting: Vec<i64> = sql(
        "SELECT b.task_id FROM task_starts b JOIN tasks t ON t.id = b.task_id
         WHERE t.status = 'todo' AND b.waiting_code = ?1 ORDER BY t.ready_at, t.id",
    )?
    .bind(BUSY)
    .select()
    .await
    .map_err(store::Error::from)?
    .iter()
    .map(|r| r.try_get(0).map_err(store::Error::from))
    .collect::<store::Result<_>>()?;
    if waiting.is_empty() {
        return Ok(());
    }
    lifecycle::spawn_counted(async move {
        // Each start is decided before the next one of its owner is looked at: one that fails or waits for something else
        // leaves the slot to it.
        for id in waiting {
            match free(id).await {
                Ok(true) => {
                    lifecycle::resume_task(Arc::clone(&host), id, lifecycle::Claim::Wait).await;
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(
                        task = id,
                        code = error.code,
                        "Could not look at a start that waits for its owner's slot"
                    );
                }
            }
        }
    })
    .await;
    Ok(())
}

/// Whether the owner of `task`, whose start waits, holds no slot any more.
async fn free(task: i64) -> HostResult<bool> {
    Ok(match store::get(task).await? {
        Some(task) => holder(&task, Asks::Start).await?.is_none(),
        None => false,
    })
}

pub(crate) async fn forget_spawn(id: i64) -> HostResult<()> {
    sql("DELETE FROM task_owner_spawns WHERE task_id = ?1")?
        .bind(id)
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

/// After `task`'s owner changed in the caller's transaction: if the new owner already holds another slot, a requested
/// wake waits for that owner instead of holding a Linux node reservation; after commit, the Linux queue wakes when a
/// reservation was released, and waiting wakes and starts whose owner holds no slot are looked at again.
pub(crate) async fn changed(task: &Row, now: DateTime<Utc>) -> HostResult<()> {
    let id = task.id;
    let resume_start = if task.owner.is_some() && tasks::status_of(task)? == TaskStatus::Todo {
        forget_spawn(id).await?;
        if store::start_record(id)
            .await?
            .and_then(|b| b.waiting)
            .is_some_and(|w| {
                matches!(
                    w.code.as_str(),
                    crate::orchestrator::UNAVAILABLE | crate::orchestrator::UNCONFIGURED
                )
            })
        {
            store::clear_wait(id).await?
        } else {
            false
        }
    } else {
        false
    };
    let reopen_linux = if store::wake_requested(task.id).await?
        && store::teardown(task.id).await?.is_none()
        && let Some(holder) = holder(task, Asks::Wake).await?
    {
        let released = store::wake_waiting_code(task.id).await?.as_deref()
            == Some(orbit_extension::INSTANCE_TASK_CAPACITY_REACHED);
        store::defer_wake(task.id, BUSY, &busy(holder).message, now).await?;
        crate::workflow::gate::note_wake_waiting(task.id).await?;
        released
    } else {
        false
    };
    laravel::db::after_commit(move || async move {
        if let Ok(host) = laravel::resolve::<dyn Host>().await {
            let host: Arc<dyn Host> = host.into();
            if resume_start {
                lifecycle::spawn_counted(lifecycle::resume_task(
                    Arc::clone(&host),
                    id,
                    lifecycle::Claim::Wait,
                ))
                .await;
            }
            if reopen_linux {
                crate::queue::wake_linux(&host).await;
            }
            if let Err(error) = resume_free(&host).await {
                tracing::warn!(
                    code = error.code,
                    "Could not resume the starts of a changed owner"
                );
            }
        }
        Ok(())
    })
    .await
    .map_err(crate::database_error)
}

/// After a task of `owner` ended: starts the owner's next `todo` task whose blockers are resolved.
pub(crate) async fn merged(host: &Arc<dyn Host>, owner: &Owner) -> HostResult<()> {
    let next: Vec<i64> = sql(concat!(
        "SELECT t.id FROM tasks t
         WHERE t.owner_environment_id = ?1 AND t.owner_thread_id = ?2 AND t.parent_id IS NULL AND t.status = 'todo'
           AND NOT EXISTS (SELECT 1 FROM task_dependencies d LEFT JOIN tasks x ON x.id = d.blocker_id
               WHERE d.task_id = t.id AND ",
        store::unresolved_blocker!("t"),
        ")
         ORDER BY t.ready_at, t.id"
    ))?
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .select()
    .await
    .map_err(store::Error::from)?
    .iter()
    .map(|r| r.try_get(0).map_err(store::Error::from))
    .collect::<store::Result<_>>()?;
    for id in next {
        dependencies::reevaluate(host, id, dependencies::Then::Resume).await?;
    }
    resume_free(host).await
}

#[cfg(test)]
mod tests;

//! Task dependencies (`blocked_by`): a top-level task waits for other top-level tasks, in any Project, before it starts.
//!
//! A cross-Project blocker is done once it is `completed` (including an `auto_merge: off` task completed when its ready
//! pull request is published). A same-Project blocker's work must be on the default branch so the dependant's starting
//! commit can be verified against it ([`base_contains`]), so a same-Project blocker that completed on ready pull request
//! publication without merging keeps dependants waiting until GitHub records its merge. A `todo` task with an unresolved
//! blocker does not start: its requested start waits with [`BLOCKED`] and the IDs it waits for, and holds no Instance,
//! host, VM slot or place in a start queue. A blocker that ended `cancelled` or `failed`, or that is deleted
//! individually or with its Project, keeps the task waiting and flags it `blocker_ended`: nothing ever releases a
//! waiting task but its blockers' resolution or a change of its own `blocked_by`.
//!
//! Every start path asks [`gate`] before admission, under the task lock, and [`crate::lifecycle`] asks again in the
//! transaction that binds the copy. The end of a blocker ([`crate::lifecycle::close`]) re-evaluates its dependants once
//! its final status committed ([`released`]), and the Hub's start re-evaluates every dependant ([`recover`]), so a
//! release a restart cut off still happens. Nothing polls.
//!
//! For a blocker in the task's own Project, the task's starting commit must contain the blocker's merge commit
//! ([`base_contains`]). For a blocker in another Project only the order of completion is enforced.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use chrono::{DateTime, Utc};
use orbit_extension::{Host, HostResult, Refusal};
use serde_json::{Value, json};

use crate::{
    lifecycle,
    model::{AttentionReason, TaskStatus},
    store::{self, Row, sql},
    tasks,
    validation::Errors,
};

/// The `start_waiting.code` of a `todo` task whose blockers have not all completed.
pub(crate) const BLOCKED: &str = "tasks.blocked";
/// The `start_waiting.code` of a start whose copy started before a same-Project blocker's merge: it waits for a newer
/// seed and resumes when copy admission may have reopened.
pub(crate) const BASE_BEHIND: &str = "tasks.base_behind_blockers";
/// The refusal of a start whose same-Project blocker's merge cannot be checked against the starting commit.
pub(crate) const UNVERIFIED: &str = "tasks.blocker_unverified";
/// The most blockers one task waits for.
pub(crate) const MAX_BLOCKERS: usize = 50;

/// One blocker of a task, as stored now: `None` fields when it is deleted individually or with its Project.
#[derive(Debug, Clone)]
pub(crate) struct Blocker {
    pub id: i64,
    pub project_id: Option<i64>,
    pub status: Option<TaskStatus>,
    pub merge_commit: Option<String>,
    pub merged: bool,
    pub has_publication: bool,
}

impl Blocker {
    /// Whether this blocker releases a dependant in `project`. A cross-Project blocker releases on `completed`; a
    /// same-Project blocker that published a pull request and completed without a merge (`auto_merge: off`) waits until
    /// GitHub records its merge.
    fn resolved_for(&self, project: i64) -> bool {
        self.status == Some(TaskStatus::Completed)
            && (self.project_id != Some(project)
                || self.merge_commit.is_some()
                || self.merged
                || !self.has_publication)
    }

    fn waiting_merge(&self, project: i64) -> bool {
        self.status == Some(TaskStatus::Completed) && !self.resolved_for(project)
    }

    /// Why this blocker can never complete as recorded: it ended without completing, or it is gone.
    fn ended(&self) -> Option<String> {
        match self.status {
            None => Some(format!(
                "Blocker task #{} no longer exists. The dependency is unresolved; remove it from blocked_by to let this task start.",
                self.id
            )),
            Some(status @ (TaskStatus::Cancelled | TaskStatus::Failed)) => Some(format!(
                "Blocker task #{} ended {status} without completing. This task keeps waiting; remove it from blocked_by to let this task start.",
                self.id
            )),
            _ => None,
        }
    }
}

/// The blockers of `task`, in the order they were given.
pub(crate) async fn blockers(task: i64) -> store::Result<Vec<Blocker>> {
    Ok(of_tasks(&store::id_list(&[task]))
        .await?
        .remove(&task)
        .unwrap_or_default())
}

/// The blockers of each task in the JSON list `ids`, in the order they were given, in one query.
pub(crate) async fn of_tasks(ids: &str) -> store::Result<HashMap<i64, Vec<Blocker>>> {
    let rows = sql(
        "SELECT d.blocker_id, t.project_id, t.status, t.merge_commit_sha, t.merged_at IS NOT NULL,
                EXISTS (SELECT 1 FROM task_publications p WHERE p.task_id = t.id), d.task_id
         FROM task_dependencies d
         LEFT JOIN tasks t ON t.id = d.blocker_id AND d.blocker_deleted_at IS NULL
         WHERE d.task_id IN (SELECT value FROM json_each(?1)) ORDER BY d.task_id, d.position, d.blocker_id",
    )?
    .bind(ids)
    .select()
    .await?;
    let mut tasks = HashMap::<i64, Vec<Blocker>>::new();
    for r in &rows {
        let status: Option<String> = r.try_get(2)?;
        tasks.entry(r.try_get(6)?).or_default().push(Blocker {
            id: r.try_get(0)?,
            project_id: r.try_get(1)?,
            status: status.and_then(|s| s.parse().ok()),
            merge_commit: r.try_get(3)?,
            merged: r.try_get::<Option<bool>>(4)?.unwrap_or(false),
            has_publication: r.try_get::<Option<bool>>(5)?.unwrap_or(false),
        });
    }
    Ok(tasks)
}

/// `blocked_by` as a task shows it: each blocker's ID, Project and current status; a blocker deleted individually or with its Project
/// shows `null` for both.
pub(crate) fn view(blockers: &[Blocker]) -> Value {
    blockers
        .iter()
        .map(|b| json!({"id": b.id, "project_id": b.project_id, "status": b.status}))
        .collect()
}

// ---- the field ----

/// Reads `blocked_by`: a list of task IDs, each a whole number from 1, at most [`MAX_BLOCKERS`] and no ID twice. An
/// empty list clears it.
pub(crate) fn parse(e: &mut Errors, value: Option<&Value>) -> Option<Vec<i64>> {
    let value = value?;
    let Some(items) = value.as_array() else {
        e.add("blocked_by", "must be a list of task IDs");
        return None;
    };
    if items.len() > MAX_BLOCKERS {
        e.add(
            "blocked_by",
            format!("must hold at most {MAX_BLOCKERS} task IDs"),
        );
        return None;
    }
    let mut ids = Vec::with_capacity(items.len());
    let mut ok = true;
    for (i, item) in items.iter().enumerate() {
        match tasks::whole(item).filter(|id| *id >= 1) {
            Some(id) if ids.contains(&id) => {
                e.add(format!("blocked_by.{i}"), format!("names task {id} twice"));
                ok = false;
            }
            Some(id) => ids.push(id),
            None => {
                e.add(
                    format!("blocked_by.{i}"),
                    "must be a task ID, a whole number from 1",
                );
                ok = false;
            }
        }
    }
    ok.then_some(ids)
}

/// Refuses (`422 validation_failed`) a `blocked_by` list for top-level task `task` (`None` while it is being created)
/// that names the task itself, a subtask, an unknown task, or a task that already waits for `task`, directly or
/// through other tasks.
pub(crate) async fn validate(task: Option<i64>, ids: &[i64]) -> HostResult<()> {
    // A blocker the task already waits for that is deleted individually or with its Project may stay in the list, still gone.
    let gone: Vec<i64> = match task {
        Some(task) => sql(
            "SELECT blocker_id FROM task_dependencies WHERE task_id = ?1 AND blocker_deleted_at IS NOT NULL",
        )?
        .bind(task)
        .select()
        .await
        .map_err(store::Error::from)?
        .iter()
        .map(|r| r.try_get(0).map_err(store::Error::from))
        .collect::<store::Result<_>>()?,
        None => Vec::new(),
    };
    let mut e = Errors::default();
    for (i, id) in ids.iter().enumerate() {
        let at = format!("blocked_by.{i}");
        if gone.contains(id) {
            continue;
        }
        if Some(*id) == task {
            e.add(at, "a task cannot wait for itself");
            continue;
        }
        match store::get(*id).await? {
            None => e.add(at, format!("task {id} not found")),
            Some(row) if row.parent_id.is_some() => e.add(
                at,
                format!("task {id} is a subtask; a task waits only for top-level tasks"),
            ),
            Some(_) => {
                if let Some(task) = task
                    && reaches(*id, task).await?
                {
                    e.add(
                        at,
                        format!("task {id} already waits for task {task}: the dependency would make a cycle"),
                    );
                }
            }
        }
    }
    e.finish()
}

/// Whether `from` waits for `to`, directly or through other tasks.
async fn reaches(from: i64, to: i64) -> HostResult<bool> {
    let mut seen = HashSet::from([from]);
    let mut next = vec![from];
    while let Some(id) = next.pop() {
        for blocker in sql("SELECT blocker_id FROM task_dependencies WHERE task_id = ?1 AND blocker_deleted_at IS NULL")?
            .bind(id)
            .select()
            .await
            .map_err(store::Error::from)?
            .iter()
            .map(|r| r.try_get::<i64>(0).map_err(store::Error::from))
        {
            let blocker = blocker?;
            if blocker == to {
                return Ok(true);
            }
            if seen.insert(blocker) {
                next.push(blocker);
            }
        }
    }
    Ok(false)
}

/// Replaces `task`'s blockers with `ids` at `now`, in the caller's transaction, and counts the wait for the old ones
/// first ([`store::count_blocked_wait`]). A deleted blocker that stays in the list stays unresolved, even when a later
/// task took its ID: only removing it from the list resolves it.
pub(crate) async fn set(task: i64, ids: &[i64], now: DateTime<Utc>) -> HostResult<()> {
    store::count_blocked_wait(task, now).await?;
    let gone: Vec<(i64, String)> = sql(
        "SELECT blocker_id, blocker_deleted_at FROM task_dependencies
         WHERE task_id = ?1 AND blocker_deleted_at IS NOT NULL",
    )?
    .bind(task)
    .select()
    .await
    .map_err(store::Error::from)?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect::<store::Result<_>>()?;
    sql("DELETE FROM task_dependencies WHERE task_id = ?1")?
        .bind(task)
        .statement()
        .await
        .map_err(store::Error::from)?;
    for (position, id) in (1_i64..).zip(ids) {
        let deleted = gone
            .iter()
            .find(|(blocker, _)| blocker == id)
            .map(|(_, at)| at.clone());
        sql(
            "INSERT INTO task_dependencies (task_id, blocker_id, position, blocker_deleted_at)
             VALUES (?1, ?2, ?3, ?4)",
        )?
        .bind(task)
        .bind(*id)
        .bind(position)
        .bind(deleted)
        .statement()
        .await
        .map_err(store::Error::from)?;
    }
    Ok(())
}

// ---- the gate ----

/// Whether a `todo` task's start may go ahead now.
/// What a blocked task is waiting for from its blockers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockWait {
    /// At least one blocker has not yet completed.
    Completion,
    /// Every waiting blocker already completed on ready publication and awaits its same-Project pull request merge.
    Merge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Gate {
    /// Every blocker resolved, or the task has none.
    Clear,
    /// The task waits for the blockers in `ids`. `ended` is the flag message of a blocker that can never complete as
    /// recorded.
    Waiting {
        ids: Vec<i64>,
        ended: Option<String>,
        wait: BlockWait,
    },
    /// Every blocker resolved, but a same-Project one has no recorded merge commit to check the starting commit
    /// against: the start does not run its first turn.
    Unverifiable(String),
}

impl Gate {
    pub(crate) fn clear(&self) -> bool {
        matches!(self, Self::Clear)
    }

    fn message(ids: &[i64], wait: BlockWait) -> String {
        let named: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();
        match wait {
            BlockWait::Merge => format!(
                "The task waits for completed blocker task {} to merge before it starts.",
                named.join(", ")
            ),
            BlockWait::Completion => format!(
                "The task waits for task {} to complete before it starts.",
                named.join(", ")
            ),
        }
    }
}

/// The gate of top-level task `task` of Project `project`.
pub(crate) async fn gate(task: i64, project: i64) -> HostResult<Gate> {
    let blockers = blockers(task).await?;
    let waiting: Vec<&Blocker> = blockers
        .iter()
        .filter(|b| !b.resolved_for(project))
        .collect();
    if !waiting.is_empty() {
        let ids: Vec<i64> = waiting.iter().map(|b| b.id).collect();
        let ended = waiting.iter().find_map(|b| b.ended());
        let wait = if waiting.iter().all(|b| b.waiting_merge(project)) {
            BlockWait::Merge
        } else {
            BlockWait::Completion
        };
        return Ok(Gate::Waiting { ids, ended, wait });
    }
    Ok(
        match blockers
            .iter()
            .find(|b| b.project_id == Some(project) && b.merge_commit.is_none())
        {
            Some(b) => Gate::Unverifiable(format!(
                "Blocker task #{} completed without a recorded merge commit, so the task's starting commit cannot be checked for its work; the start ran no turn. Retry with task:start once it can be checked, or remove the blocker from blocked_by.",
                b.id
            )),
            None => Gate::Clear,
        },
    )
}

/// The refusal of a start whose blocker's merge cannot be checked.
pub(crate) fn unverified(message: impl Into<String>) -> Refusal {
    Refusal::conflict(UNVERIFIED, message)
}

/// The refusal of a bind whose task gained a blocker that is not done while its copy was made.
pub(crate) fn blocked() -> Refusal {
    Refusal::conflict(
        BLOCKED,
        "The task waits for other tasks to complete before it starts.",
    )
}

/// Holds `task`'s requested start on gate `gate`, in the caller's transaction: its start stays requested on its reserved
/// Instance record (reserved now if it has none) and waits with [`BLOCKED`], with no host, slot or queue place. A blocker
/// that ended flags the task `blocker_ended`; once none has, that flag goes. Answers the wait and the macOS host whose
/// slot the start gave back, if any.
pub(crate) async fn hold(
    task: &Row,
    ids: &[i64],
    ended: Option<&str>,
    wait: BlockWait,
) -> HostResult<(String, Option<String>)> {
    if store::start_record(task.id).await?.is_none() {
        lifecycle::record_start_request(task.id).await?;
    }
    let message = Gate::message(ids, wait);
    let now = Utc::now();
    let freed = store::park_start(task.id, BLOCKED, &message, now).await?;
    match ended {
        Some(ended) => {
            store::flag(task.id, AttentionReason::BlockerEnded, Some(ended), now).await?;
        }
        None => {
            clear_flag(task).await?;
        }
    }
    tasks::publish(tasks::UPDATED, task.id).await?;
    Ok((message, freed))
}

/// Clears `task`'s `blocker_ended` flag.
async fn clear_flag(task: &Row) -> HostResult<()> {
    if task
        .attention
        .as_ref()
        .is_some_and(|a| a.reason == AttentionReason::BlockerEnded)
    {
        store::clear(task.id, Utc::now()).await?;
    }
    Ok(())
}

/// Holds the requested start of `todo` task `id` if its gate is not clear, in its own transaction, and gives back a VM
/// slot it held. Answers whether the start is held. Each start path asks this under the task lock before it admits the
/// start; a gate that cannot be verified is left to the provisioning attempt, which refuses it.
pub(crate) async fn held(host: &Arc<dyn Host>, id: i64) -> HostResult<bool> {
    let (held, freed) = tasks::transaction(async {
        let Some(task) = store::get(id).await? else {
            return Ok((false, None));
        };
        if tasks::status_of(&task)? != TaskStatus::Todo
            || store::start_record(id)
                .await?
                .is_some_and(|b| b.instance_id.is_some())
        {
            return Ok((false, None));
        }
        match gate(id, task.project_id).await? {
            Gate::Waiting { ids, ended, wait } => {
                let (_, freed) = hold(&task, &ids, ended.as_deref(), wait).await?;
                Ok((true, freed))
            }
            Gate::Clear | Gate::Unverifiable(_) => Ok((false, None)),
        }
    })
    .await?;
    if freed.is_some() {
        crate::queue::wake(host).await;
    }
    Ok(held)
}

// ---- re-evaluation ----

/// What a re-evaluation does once its transaction commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Then {
    /// Starts the released start through the normal start path.
    Resume,
    /// Leaves the released start to the caller's resume (the Hub's start resumes every requested start).
    Leave,
}

/// The work a gate change releases after commit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    Wait,
    WakeMac,
    Resume,
}

/// Looks at `todo` task `id`'s blockers again after one of them ended, its `blocked_by` changed or the Hub started.
/// A task still blocked waits (and is flagged when a blocker ended); a released one loses a resolved `blocker_ended` flag
/// and starts through the normal start path. A task flagged for another reason with no requested start waits for its
/// operator.
pub(crate) async fn reevaluate(host: &Arc<dyn Host>, id: i64, then: Then) -> HostResult<()> {
    match tasks::transaction(reevaluate_in_transaction(id)).await? {
        Some(Next::WakeMac) => crate::queue::wake(host).await,
        Some(Next::Resume) if then == Then::Resume => {
            lifecycle::resume_task(Arc::clone(host), id, lifecycle::Claim::Wait).await;
        }
        _ => {}
    }
    Ok(())
}

/// Apply and publish the saved task's gate, or return None if it has no eligible start.
/// Dispatch a released start or a freed Mac slot only after this transaction commits.
async fn reevaluate_in_transaction(id: i64) -> HostResult<Option<Next>> {
    let Some(task) = store::get(id).await? else {
        return Ok(None);
    };
    if task.parent_id.is_some() || tasks::status_of(&task)? != TaskStatus::Todo {
        return Ok(None);
    }
    let binding = store::start_record(id).await?;
    if binding.as_ref().is_some_and(|b| b.instance_id.is_some()) {
        return Ok(None);
    }
    let requested = binding.as_ref().is_some_and(|b| b.requested);
    let flagged_otherwise = task
        .hold()
        .is_some_and(|a| a.reason != AttentionReason::BlockerEnded);
    if (!requested && flagged_otherwise) || !lifecycle::ready_to_queue(&task).await? {
        return Ok(None);
    }
    match gate(id, task.project_id).await? {
        Gate::Waiting { ids, ended, wait } => {
            let (_, freed) = hold(&task, &ids, ended.as_deref(), wait).await?;
            Ok(Some(if freed.is_some() {
                Next::WakeMac
            } else {
                Next::Wait
            }))
        }
        Gate::Clear | Gate::Unverifiable(_) => {
            clear_flag(&task).await?;
            let was_blocked = binding
                .as_ref()
                .and_then(|b| b.waiting.as_ref())
                .is_some_and(|w| w.code == BLOCKED);
            if !requested {
                lifecycle::record_start_request(id).await?;
            } else if was_blocked {
                store::clear_wait(id).await?;
            }
            tasks::publish(tasks::UPDATED, id).await?;
            // A start that waits in a queue or for the default keeps its place there.
            let idle = binding
                .as_ref()
                .is_none_or(|b| b.waiting.is_none() || was_blocked);
            Ok(Some(if idle { Next::Resume } else { Next::Wait }))
        }
    }
}

/// The `todo` top-level tasks that wait for `blocker`, oldest ready first (`ready_at`, then ID), across Projects.
async fn dependants(blocker: i64) -> HostResult<Vec<i64>> {
    Ok(sql(
        "SELECT t.id FROM task_dependencies d JOIN tasks t ON t.id = d.task_id
         WHERE d.blocker_id = ?1 AND d.blocker_deleted_at IS NULL
           AND t.parent_id IS NULL AND t.status = 'todo'
         ORDER BY t.ready_at, t.id",
    )?
    .bind(blocker)
    .select()
    .await
    .map_err(store::Error::from)?
    .iter()
    .map(|r| r.try_get(0).map_err(store::Error::from))
    .collect::<store::Result<Vec<i64>>>()?)
}

/// After `blocker`'s final status committed ([`lifecycle::close`]): re-evaluates its dependants, oldest ready first,
/// in the background. A completed blocker may release them; a cancelled or failed one flags them.
pub(crate) async fn released(host: &Arc<dyn Host>, blocker: i64) {
    let host = Arc::clone(host);
    lifecycle::spawn_counted(async move {
        let ids = match dependants(blocker).await {
            Ok(ids) => ids,
            Err(error) => {
                tracing::warn!(
                    blocker,
                    code = error.code,
                    "Could not read the tasks that wait for an ended task"
                );
                return;
            }
        };
        for id in ids {
            if let Err(error) = reevaluate(&host, id, Then::Resume).await {
                tracing::warn!(
                    task = id,
                    blocker,
                    code = error.code,
                    "Could not re-evaluate a task whose blocker ended"
                );
            }
        }
    })
    .await;
}

/// Update the wait before task:update reads its response. Only dispatch work after commit.
pub(crate) async fn changed(id: i64) -> HostResult<()> {
    let Some(next) = reevaluate_in_transaction(id).await? else {
        // The edit still needs its update event when the gate did not run.
        return tasks::publish(tasks::UPDATED, id).await;
    };
    if next == Next::Wait {
        return Ok(());
    }
    let host: Arc<dyn Host> = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?
        .into();
    laravel::db::after_commit(move || async move {
        if next == Next::WakeMac {
            crate::queue::wake(&host).await;
        } else {
            lifecycle::spawn_counted(lifecycle::resume_task(host, id, lifecycle::Claim::Wait))
                .await;
        }
        Ok(())
    })
    .await
    .map_err(crate::database_error)
}

/// The Hub's start: re-evaluates every `todo` task with blockers and no Instance, oldest ready first, so a release
/// or a flag a restart cut off still happens. Released starts are left to the requested-start resume that follows.
pub(crate) async fn recover(host: &Arc<dyn Host>) -> HostResult<()> {
    let ids = sql(
        "SELECT t.id FROM tasks t LEFT JOIN task_instances b ON b.task_id = t.id
         WHERE t.parent_id IS NULL AND t.status = 'todo' AND b.instance_id IS NULL
           AND EXISTS (SELECT 1 FROM task_dependencies d WHERE d.task_id = t.id)
         ORDER BY t.ready_at, t.id",
    )?
    .select()
    .await
    .map_err(store::Error::from)?
    .iter()
    .map(|r| r.try_get(0).map_err(store::Error::from))
    .collect::<store::Result<Vec<i64>>>()?;
    for id in ids {
        reevaluate(host, id, Then::Leave).await?;
    }
    Ok(())
}

/// The `todo` tasks in other Projects that wait for a task of `project`, which is being deleted: they are looked at
/// again once the deletion commits, and each finds its blocker gone and is flagged.
pub(crate) async fn project_deleting(project: i64) -> HostResult<()> {
    let now = Utc::now();
    let ids = sql("SELECT DISTINCT d.task_id FROM task_dependencies d
         JOIN tasks b ON b.id = d.blocker_id JOIN tasks t ON t.id = d.task_id
         WHERE b.project_id = ?1 AND t.project_id != ?1 AND t.status = 'todo'
         ORDER BY d.task_id")?
    .bind(project)
    .select()
    .await
    .map_err(store::Error::from)?
    .iter()
    .map(|r| r.try_get(0).map_err(store::Error::from))
    .collect::<store::Result<Vec<i64>>>()?;
    // A blocker that completed turns unresolved again once it is gone, so the wait until now is counted before that.
    for id in &ids {
        store::count_blocked_wait(*id, now).await?;
    }
    // Durable, whatever the dependant's status: the blocker is gone for good, even once a new task takes its ID.
    sql("UPDATE task_dependencies SET blocker_deleted_at = ?2
         WHERE blocker_deleted_at IS NULL
           AND blocker_id IN (SELECT id FROM tasks WHERE project_id = ?1 AND parent_id IS NULL)")?
    .bind(project)
    .bind(store::ts(now))
    .statement()
    .await
    .map_err(store::Error::from)?;
    deleted_after_commit(ids).await
}

pub(crate) async fn task_deleting(task: i64) -> HostResult<()> {
    let ids = dependants(task).await?;
    sql("UPDATE task_dependencies SET blocker_deleted_at = ?2 WHERE blocker_id = ?1 AND blocker_deleted_at IS NULL")?
        .bind(task).bind(store::ts(Utc::now())).statement().await.map_err(store::Error::from)?;
    deleted_after_commit(ids).await
}

async fn deleted_after_commit(ids: Vec<i64>) -> HostResult<()> {
    if ids.is_empty() {
        return Ok(());
    }
    laravel::db::after_commit(move || async move {
        if let Ok(host) = laravel::resolve::<dyn Host>().await {
            let host: Arc<dyn Host> = host.into();
            lifecycle::spawn_counted(async move {
                for id in ids {
                    if let Err(error) = reevaluate(&host, id, Then::Resume).await {
                        tracing::warn!(
                            task = id,
                            code = error.code,
                            "Could not re-evaluate a task whose blocker was deleted"
                        );
                    }
                }
            })
            .await;
        }
        Ok(())
    })
    .await
    .map_err(crate::database_error)
}

// ---- the starting commit ----

/// Whether the task's starting commit holds its same-Project blockers' work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Base {
    /// Every same-Project blocker's merge commit is the starting commit or one of its ancestors.
    Contains,
    /// GitHub answered that the starting commit lacks these blockers' merges: the copy is too old.
    Behind(Vec<i64>),
    /// It cannot be told: no starting commit, no merge commit, or GitHub did not answer.
    Unknown(String),
}

/// Checks `commit`, the starting commit of task `task`'s copy, against the merge commit of each completed blocker in the
/// task's own Project, `project`. Outside any transaction: it may ask GitHub.
pub(crate) async fn base_contains(
    host: &dyn Host,
    task: i64,
    project: i64,
    commit: Option<&str>,
) -> HostResult<Base> {
    let mut behind = Vec::new();
    for blocker in blockers(task).await? {
        if blocker.project_id != Some(project) {
            continue;
        }
        let Some(merge) = blocker.merge_commit.as_deref() else {
            return Ok(Base::Unknown(format!(
                "Blocker task #{} has no recorded merge commit, so the task's starting commit cannot be checked for its work; the start removed the copy and ran no turn.",
                blocker.id
            )));
        };
        let Some(commit) = commit else {
            return Ok(Base::Unknown(
                "The task's copy reported no starting commit to check its blockers' merges against; the start removed the copy and ran no turn.".to_owned(),
            ));
        };
        if merge.eq_ignore_ascii_case(commit) {
            continue;
        }
        match host.commit_is_ancestor(project, merge, commit).await? {
            Some(true) => {}
            Some(false) => behind.push(blocker.id),
            None => {
                return Ok(Base::Unknown(format!(
                    "GitHub could not tell whether blocker task #{}'s merge commit {merge} is in the starting commit {commit}; the start removed the copy and ran no turn.",
                    blocker.id
                )));
            }
        }
    }
    Ok(if behind.is_empty() {
        Base::Contains
    } else {
        Base::Behind(behind)
    })
}

/// The wait of a start whose copy started before blockers `ids` merged.
pub(crate) fn behind_message(ids: &[i64], commit: &str) -> String {
    let named: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();
    format!(
        "The copy started from {commit}, which does not contain the merge of task {}; the start removed it and waits for a newer seed of the Project's default.",
        named.join(", ")
    )
}

#[cfg(test)]
mod tests;

//! Puts a task's task instance to sleep once the task only waits on its open pull request, also as an approved draft
//! whose hosted CI still runs (`task/park-and-wake`), so a waiting task holds no task slot: core counts only awake task
//! instances against a node's `task_slots`, and the sleep's power change wakes the start queue. A stopped Mac VM returns
//! its host slot to the shared pool.
//!
//! The extension looks at parking after each step that can leave a task only
//! waiting: a publication or republication that ends ([`crate::publish::schedule`]), the end of a wake
//! ([`crate::wake`]), a merge round refused because its base was already tried, and once per open task at Hub
//! start. A step that is still running ends at one of these. A manual task that waits at a gate parks once it has been
//! idle for ten minutes (thirty minutes at `post_publish_attention`), on the scheduler's tick ([`idle_gates`]), or at once when its caller asks ([`asked`]).
//!
//! Core stops a Mac VM. On Linux, freeze-only `instance.sleep` freezes the container or leaves it running, so the
//! agents' Conn threads survive for the next round. A sleep that does not happen (the memory does not fit in swap, an
//! Operation holds the task instance, the node is offline or its agent lacks the freeze-only sleep) leaves the task
//! awake on its slot and unflagged; the next of those steps tries again.

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use orbit_extension::{Host, HostResult, OperationFacts, OperationStatus, Refusal};

use crate::{
    SLUG,
    model::TaskStatus,
    store::{self, Row},
    tasks,
    workflow::{self, gate::ParkReason},
};

/// Counts background parks and pull request follow-ups per application so parallel tests wait only for their own work.
pub(crate) struct ParkState {
    pending: tokio::sync::watch::Sender<u64>,
}

impl Default for ParkState {
    fn default() -> Self {
        Self {
            pending: tokio::sync::watch::Sender::new(0),
        }
    }
}

static FALLBACK_STATE: std::sync::LazyLock<Arc<ParkState>> =
    std::sync::LazyLock::new(|| Arc::new(ParkState::default()));

async fn state() -> Arc<ParkState> {
    laravel::resolve::<ParkState>()
        .await
        .map_or_else(|_| Arc::clone(&FALLBACK_STATE), Into::into)
}

/// Include a publication, merge or close follow-up in the same barrier as background parks.
/// Register before spawning so a caller cannot miss a pending lock acquisition.
pub(crate) async fn pending_follow_up() -> impl Drop {
    Pending::enter(state().await)
}

/// Waits for background park checks and pull request follow-ups to release or hand off their task locks.
pub(crate) async fn settled() {
    let state = state().await;
    let _ = state
        .pending
        .subscribe()
        .wait_for(|pending| *pending == 0)
        .await;
}

/// Looks at parking task `task` in the background, after the caller's task lock is released. [`settled`] waits for
/// the part that can take the task lock: the checks and the record of the sleep, not the sleep on the node.
pub(crate) fn schedule(task: i64) -> futures::future::BoxFuture<'static, ()> {
    Box::pin(async move {
        let state = state().await;
        // Construct the RAII guard BEFORE `spawn` so dropping an unpolled future still decrements `pending`.
        let mut pending = Some(Pending::enter(state));
        laravel::task::spawn(async move {
            let result = match laravel::resolve::<dyn Host>().await {
                Ok(host) => {
                    let host: Arc<dyn Host> = host.into();
                    match begin(&host, task, Cause::Waiting).await {
                        Ok(Some((instance, operation))) => {
                            drop(pending.take());
                            finish(&host, task, instance, operation).await
                        }
                        Ok(None) => Ok(false),
                        Err(error) => Err(error),
                    }
                }
                Err(_) => Ok(false),
            };
            drop(pending);
            if let Err(error) = result {
                tracing::warn!(
                    task,
                    code = error.code,
                    "Could not look at parking the task"
                );
            }
        });
    })
}

/// One park or follow-up counted by [`settled`] until it is dropped.
struct Pending {
    state: Arc<ParkState>,
}

impl Pending {
    fn enter(state: Arc<ParkState>) -> Self {
        state.pending.send_modify(|pending| *pending += 1);
        Self { state }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.state.pending.send_modify(|pending| *pending -= 1);
    }
}

/// Who wants the task instance to sleep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// Orbit, because the task only waits.
    Waiting,
    /// The caller of `task:park`.
    Asked,
}

/// How long a park waits for its sleep Operation without the task lock: core's answer timeout for a power order, and a
/// little more.
const SLEEP_WAIT: Duration = Duration::from_secs(6 * 60 + 30);

/// When task `task` only waits, puts its task instance to sleep. Under the task lock it checks the task and starts the
/// sleep Operation, which holds the task instance from then on; then it lets go of the task lock and waits for the
/// sleep without it, as no step waits on a node while it holds a task. A step that comes meanwhile finds the task
/// instance held and goes through the wake (`tasks.wake` waits for the sleep, then wakes it). Answers whether it parked.
/// Errors are the Hub database's only: a sleep that does not happen changes nothing.
pub(crate) async fn consider(host: &Arc<dyn Host>, task: i64) -> HostResult<bool> {
    match begin(host, task, Cause::Waiting).await? {
        Some((instance, operation)) => finish(host, task, instance, operation).await,
        None => Ok(false),
    }
}

/// Looks at parking every task whose gate has been idle for [`workflow::gate::IDLE`]. A task that parked already takes
/// no lock.
pub(crate) async fn idle_gates() -> HostResult<()> {
    for task in workflow::gate::idle(Utc::now()).await? {
        schedule(task).await;
    }
    Ok(())
}

pub(crate) fn busy() -> Refusal {
    Refusal::conflict(
        "tasks.step_in_flight",
        "The task moved on before its task instance could park, or the task instance cannot sleep now.",
    )
}

/// `task:park` can withdraw a pending gate wake. Only an awake instance needs a snapshot and sleep.
pub(crate) async fn asked(host: &Arc<dyn Host>, task: i64) -> HostResult<i64> {
    let lock = host.lock(SLUG, &task.to_string()).await?;
    if store::wake_requested(task).await? {
        let row = tasks::find(task).await?;
        let facts = workflow::gate::park_target(&**host, &row).await?;
        if !facts.restricted
            || facts.production
            || facts.status != "active"
            || !host.extension_enabled(SLUG).await?
        {
            return Err(busy());
        }
        if crate::wake::cancel_gate_wake(host, task).await? && facts.power == "asleep" {
            drop(lock);
            crate::owner::resume_free(host).await?;
            return Ok(facts.id);
        }
    }
    drop(lock);
    let (instance, operation) = begin(host, task, Cause::Asked).await?.ok_or_else(busy)?;
    if finish(host, task, instance, operation).await? {
        Ok(instance)
    } else {
        Err(Refusal::conflict(
            "tasks.park_failed",
            "The task instance did not go to sleep and keeps its slot.",
        ))
    }
}

/// The part of [`consider`] up to the sleep: checks the task, reads usage, captures history and, under the task lock, checks
/// again and starts the sleep. Answers the task instance and its running sleep Operation, or `None` when the task does
/// not park now.
async fn begin(
    host: &Arc<dyn Host>,
    task: i64,
    cause: Cause,
) -> HostResult<Option<(i64, OperationFacts)>> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(None);
    }
    // A first look without the task lock: a task that cannot park takes no lock and reads nothing.
    let Some(instance) = parkable(&**host, task, cause).await? else {
        return Ok(None);
    };
    // Save usage and history while the task instance is awake. A parked completion reads neither.
    // It talks to the task instance, so it runs before the task lock: a `task:start` or `task:complete` that comes now
    // is not refused `extension.busy`. A round that started since would fail the check below, so a parked task's
    // agents did no work after this reading.
    if let Ok(id) = u64::try_from(instance) {
        workflow::complete(&**host, task, id).await?;
        crate::capture::snapshot(
            &**host,
            task,
            id,
            tokio::time::Instant::now() + crate::capture::DEADLINE,
        )
        .await;
    }
    // Under the task lock only the check again and the record of the sleep Operation, which holds the task instance.
    let lock = host.lock(SLUG, &task.to_string()).await?;
    if parkable(&**host, task, cause).await? != Some(instance) {
        return Ok(None);
    }
    let sleep = host.instance_sleep_frozen(instance).await;
    drop(lock);
    match sleep {
        Ok(Some(operation)) => Ok(Some((instance, operation))),
        Ok(None) => Ok(None),
        Err(error) => {
            refused(task, instance, error.code);
            Ok(None)
        }
    }
}

/// The part of [`consider`] after the sleep started, without the task lock: waits for the sleep. Answers whether it
/// parked.
async fn finish(
    host: &Arc<dyn Host>,
    task: i64,
    instance: i64,
    operation: OperationFacts,
) -> HostResult<bool> {
    let failed = match host.wait_operation(operation.id, SLEEP_WAIT).await {
        Ok(ended) if ended.status == OperationStatus::Succeeded => None,
        Ok(ended) => Some(
            ended
                .error_code
                .unwrap_or_else(|| "instance.sleep_failed".into()),
        ),
        Err(error) => Some(error.code.to_owned()),
    };
    // An end of a merged task that this sleep held off runs now (`crate::merged`).
    crate::merged::after_hold(task).await?;
    if let Some(code) = failed {
        refused(task, instance, &code);
        return Ok(false);
    }
    let released = tasks::transaction(async {
        let released = store::release_parked_slot(task, instance).await?;
        if host
            .instance(instance)
            .await?
            .is_some_and(|facts| facts.power == "asleep")
        {
            workflow::gate::note_wake_waiting(task).await?;
        }
        workflow::changed(task).await?;
        Ok(released)
    })
    .await?;
    if released {
        crate::queue::wake(host).await;
    }
    // The owner of the parked task may start its next one, on either platform.
    crate::owner::resume_free(host).await?;
    tracing::info!(task, instance, "Parked the waiting task's task instance");
    Ok(true)
}

fn refused(task: i64, instance: i64, code: &str) {
    tracing::info!(
        task,
        instance,
        code,
        "The waiting task's task instance stays awake"
    );
}

/// Task `task`'s awake task instance when the task only waits on its open pull request, on hosted CI of its approved
/// draft or on human attention with no active turn/check/publication in flight, read under the task lock;
/// `None` when anything is pending or running, or the task must stay awake.
async fn parkable(host: &dyn Host, task: i64, cause: Cause) -> HostResult<Option<i64>> {
    let Some(row) = store::get(task).await? else {
        return Ok(None);
    };
    if row.parent_id.is_some() || row.ended_at.is_some() || row.merged_at.is_some() {
        return Ok(None);
    }
    // Nobody comes to a gate whose owner cannot be reached, so it does not wait out its idle time.
    let unattended = row.owner_unreachable();
    let reason = match cause {
        Cause::Waiting if !unattended => ParkReason::Idle(Utc::now()),
        Cause::Asked | Cause::Waiting => ParkReason::Asked,
    };
    let waiting = if row.mode.is_manual() && workflow::gate::parks(host, task, reason).await? {
        true
    } else if only_waiting(&row)? {
        workflow::waits_on_pull_request(task).await?
    } else if let Some(attention) = row.hold() {
        tasks::status_of(&row)?.active()
            && workflow::parkable_attention(host, task, attention.reason).await?
    } else {
        workflow::approved_draft_awaits_ci(task).await?
    };
    if !waiting {
        return Ok(None);
    }
    let Some(binding) = store::task_instance(task).await? else {
        return Ok(None);
    };
    // A running wake, also one only `task:wake` asked for, keeps the task instance awake until it ends.
    // A pending automatic retry of a stalled, failed, or unsent turn also keeps it awake, so we don't freeze and thaw it.
    if store::wake_requested(task).await?
        || crate::wake::running(host, task).await?.is_some()
        || crate::retries::pending_stalled_turn(task).await?
        || crate::retries::failed_turn_waits(task).await?
        || crate::retries::pending_turn_dispatch(task).await?
    {
        return Ok(None);
    }
    let Some(instance) = binding.instance_id else {
        return Ok(None);
    };
    let Some(facts) = host.instance(instance).await? else {
        return Ok(None);
    };
    let ready = facts.restricted
        && !facts.production
        && facts.status == "active"
        && facts.power == "awake"
        && !facts.busy;
    Ok(ready.then_some(instance))
}

/// Whether `task` is a top-level task that waits for review and is not flagged, except about its owner.
fn only_waiting(task: &Row) -> HostResult<bool> {
    Ok(task.parent_id.is_none()
        && task.ended_at.is_none()
        && task.hold().is_none()
        && tasks::status_of(task)? == TaskStatus::WaitingForReview)
}

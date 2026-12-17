//! Wakes a task's sleeping task instance before a step that needs it (`task/park-and-wake`). Every step that talks to
//! the task instance (an agent turn, the Project check, a merge round's fetch, the publication's export) asks
//! [`ready`] first, so no step is sent to a sleeping task instance and refused.
//!
//! Nothing waits for a wake while it holds the task lock or the task instance: a step that finds its task instance
//! asleep, or held by another Operation, records that it waits for a wake, leaves itself pending and returns, so its
//! caller releases the task lock. The wake runs as its own internal Operation, `tasks.wake`, which holds only the
//! task's wake key. When the wake ends, it takes the task lock again and resumes the pending step, or flags
//! `wake_failed` and keeps the step for `task:start`.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
};

use chrono::Utc;
use orbit_extension::{Host, HostResult, Refusal, task_merge::TaskMergeQueue};

use crate::{
    SLUG,
    model::{AttentionReason, TaskStatus},
    store::{self, Row},
    tasks, workflow,
};

/// The internal Operation that wakes a task's task instance for its waiting steps.
pub(crate) const KIND: &str = "tasks.wake";

/// Per-application wake coordination state: pending background admission count, per-node slot
/// locks, and in-flight wake instance reservations. Scoped per `Application` so parallel tests
/// never share wake counters or reservations across isolated Gateway instances.
pub(crate) struct WakeState {
    pending: tokio::sync::watch::Sender<u64>,
    node_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    in_flight: Mutex<HashMap<String, Vec<i64>>>,
}

impl Default for WakeState {
    fn default() -> Self {
        Self {
            pending: tokio::sync::watch::Sender::new(0),
            node_locks: Mutex::default(),
            in_flight: Mutex::default(),
        }
    }
}

static FALLBACK_STATE: LazyLock<Arc<WakeState>> = LazyLock::new(|| Arc::new(WakeState::default()));

async fn state() -> Arc<WakeState> {
    laravel::resolve::<WakeState>()
        .await
        .map_or_else(|_| Arc::clone(&FALLBACK_STATE), Into::into)
}

struct Pending {
    state: Arc<WakeState>,
}

impl Pending {
    /// Increments the pending counter synchronously BEFORE `spawn`, so even if the spawned future
    /// is dropped before its first poll, `Drop` still runs and decrements the counter.
    fn enter(state: Arc<WakeState>) -> Self {
        state.pending.send_modify(|pending| *pending += 1);
        Self { state }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.state.pending.send_modify(|pending| *pending -= 1);
    }
}

/// Holds one in-flight wake reservation on `node` until `host.instance_wake` settles.
struct WakeSlotGuard {
    state: Arc<WakeState>,
    node: String,
    instance_id: i64,
}

impl Drop for WakeSlotGuard {
    fn drop(&mut self) {
        let mut by_node = self
            .state
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ids) = by_node.get_mut(&self.node) {
            if let Some(pos) = ids.iter().position(|id| *id == self.instance_id) {
                ids.swap_remove(pos);
            }
            if ids.is_empty() {
                by_node.remove(&self.node);
            }
        }
    }
}

enum SlotAdmission {
    Ready(Option<WakeSlotGuard>),
    Deferred,
}

/// Waits until every background wake admission started so far has finished its fast
/// `claim_wake_slot` + `tasks.wake` launch (or deferred due to full `task_slots`), without
/// waiting for the node wake itself to complete.
pub(crate) async fn settled_claims() {
    let state = state().await;
    let _ = state
        .pending
        .subscribe()
        .wait_for(|pending| *pending == 0)
        .await;
}

/// Alias used by `Extension::background_settled`.
pub(crate) async fn settled() {
    settled_claims().await;
}

/// Counts in-flight wake reservations on `node` whose instances are still `asleep` and not yet
/// marked `busy` (i.e. claimed by `wake` before `instance.wake` is recorded in SQLite `operations`,
/// avoiding both under-counting races and double-counting once `operations` records `instance.wake`).
pub(crate) async fn unrecorded_in_flight_on(host: &dyn Host, node: &str) -> HostResult<usize> {
    let state = state().await;
    let ids = state
        .in_flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(node)
        .cloned()
        .unwrap_or_default();
    let mut unrecorded = 0;
    for id in ids {
        if host
            .instance(id)
            .await?
            .is_some_and(|facts| facts.power == "asleep" && !facts.busy)
        {
            unrecorded += 1;
        }
    }
    Ok(unrecorded)
}

/// Retries every deferred task instance wake after Linux task capacity changed.
pub(crate) async fn wake_deferred(host: &Arc<dyn Host>) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    for task in store::requested_wakes().await? {
        start(task).await;
    }
    Ok(())
}

/// A step that cannot run until its task instance is awake: the wake was requested, and the step runs again then.
pub(crate) fn waking() -> Refusal {
    Refusal::conflict(
        "tasks.instance_waking",
        "The task instance is asleep and is being woken; the step runs once it is awake.",
    )
}

/// Whether task `task`'s task instance is ready for a step now. Called with the task lock. A task instance that is
/// awake and that no Operation holds is ready, and clears an earlier `wake_failed`. Otherwise this records that the
/// task waits for a wake, starts the wake without the task lock, and answers `false`: the caller leaves its step
/// pending and returns.
pub(crate) async fn ready(host: &dyn Host, task: i64) -> HostResult<bool> {
    match store::task_instance(task)
        .await?
        .and_then(|binding| binding.instance_id)
    {
        Some(instance) => ready_instance(host, task, instance).await,
        // The step refuses a task without its task instance as before.
        None => Ok(true),
    }
}

/// [`ready`] for task `task`'s known task instance `instance`.
pub(crate) async fn ready_instance(host: &dyn Host, task: i64, instance: i64) -> HostResult<bool> {
    let Some(facts) = host.instance(instance).await? else {
        // The step refuses a task instance that is gone as before.
        return Ok(true);
    };
    // A sleep still running records `asleep` only when it ends, so an Operation that holds the task instance sends the
    // step to the wake too: the wake waits for that Operation, then wakes the task instance only if it sleeps.
    if facts.power == "awake" && !facts.busy {
        clear_flag(task).await?;
        return Ok(true);
    }
    request(task).await?;
    Ok(false)
}

/// Records that `task` waits for a wake and starts the wake in the background.
async fn request(task: i64) -> HostResult<()> {
    tasks::transaction(async { Ok(store::request_wake(task, Utc::now()).await?) }).await?;
    start(task).await;
    Ok(())
}

/// Starts the wake of `task`'s requested wake in the background. One wake runs per task at a time; a later start waits
/// for it and then finds nothing left to wake.
pub(crate) fn start(task: i64) -> futures::future::BoxFuture<'static, ()> {
    Box::pin(async move {
        let state = state().await;
        let pending = Pending::enter(Arc::clone(&state));
        laravel::task::spawn(async move {
            let _pending = pending;
            if let Err(error) = run(state, task).await {
                tracing::warn!(
                    task,
                    code = error.code,
                    "The task instance wake did not start"
                );
            }
        });
    })
}

fn node_wake_lock(state: &WakeState, node: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = state
        .node_locks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(
        locks
            .entry(node.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

/// Enforces `awake_task_copy_count + in_flight < task_slots` before waking a sleeping Linux task
/// instance, so waking parked tasks cannot oversubscribe a full node.
async fn claim_wake_slot(
    state: &Arc<WakeState>,
    host: &dyn Host,
    task: i64,
) -> HostResult<SlotAdmission> {
    let Some(binding) = store::task_instance(task).await? else {
        return Ok(SlotAdmission::Ready(None));
    };
    if binding.host.is_some() {
        return Ok(SlotAdmission::Ready(None));
    }
    let Some(instance) = binding.instance_id else {
        return Ok(SlotAdmission::Ready(None));
    };
    let Some(facts) = host.instance(instance).await? else {
        return Ok(SlotAdmission::Ready(None));
    };
    // Only a sleeping Linux restricted task instance consumes a new slot when waking.
    if !facts.restricted || facts.production || facts.power == "awake" {
        return Ok(SlotAdmission::Ready(None));
    }
    let Some(node) = host.node(&facts.node).await? else {
        return Ok(SlotAdmission::Ready(None));
    };
    let Some(cap) = node.task_slots else {
        return Ok(SlotAdmission::Ready(None));
    };
    let node_lock = node_wake_lock(state, &facts.node);
    let _guard = node_lock.lock().await;
    let occupied = host.awake_task_copy_count(&facts.node).await?;
    let unrecorded = unrecorded_in_flight_on(host, &facts.node).await?;
    if occupied.saturating_add(unrecorded) >= usize::from(cap) {
        tracing::info!(
            task,
            node = %facts.node,
            occupied,
            unrecorded,
            cap,
            "Deferring task instance wake: node is at task_slots capacity"
        );
        return Ok(SlotAdmission::Deferred);
    }
    state
        .in_flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(facts.node.clone())
        .or_default()
        .push(instance);
    Ok(SlotAdmission::Ready(Some(WakeSlotGuard {
        state: Arc::clone(state),
        node: facts.node,
        instance_id: instance,
    })))
}

async fn run(state: Arc<WakeState>, task: i64) -> HostResult<()> {
    let host: Arc<dyn Host> = laravel::resolve::<dyn Host>()
        .await
        .map_err(|_| Refusal::new(500, "internal", "The Gateway Host is unavailable."))?
        .into();
    let lock = host.lock(SLUG, &format!("wake:{task}")).await?;
    if !store::wake_requested(task).await? {
        return Ok(());
    }
    let slot = match claim_wake_slot(&state, &*host, task).await? {
        SlotAdmission::Ready(slot) => slot,
        SlotAdmission::Deferred => return Ok(()),
    };
    let worker = Arc::clone(&host);
    host.start_internal_operation(
        KIND,
        lock,
        Box::pin(async move { wake(&worker, task, slot).await }),
    )
    .await?;
    Ok(())
}

/// The `tasks.wake` Operation: wakes the task instance without the task lock, then takes the lock and resumes the
/// steps that waited, or flags `wake_failed`. An end of a merged task that the wake held off runs once it is over.
async fn wake(host: &Arc<dyn Host>, task: i64, slot: Option<WakeSlotGuard>) -> HostResult<()> {
    let woken = wake_and_resume(host, task, slot).await;
    crate::merged::after_hold(task).await?;
    woken
}

async fn wake_and_resume(
    host: &Arc<dyn Host>,
    task: i64,
    slot: Option<WakeSlotGuard>,
) -> HostResult<()> {
    let instance = store::task_instance(task)
        .await?
        .and_then(|binding| binding.instance_id);
    let woken = match instance {
        Some(instance) => host.instance_wake(instance).await,
        None => Ok(()),
    };
    let had_slot = slot.is_some();
    drop(slot);
    let lock = host.lock(SLUG, &task.to_string()).await?;
    // A cancel or completion that ran meanwhile ended the request with the task.
    if !store::wake_requested(task).await? {
        return Ok(());
    }
    // A merged task that only waits resumes nothing: its end follows the wake.
    let row = tasks::find(task).await?;
    if row.merged_at.is_some() && tasks::status_of(&row)? == TaskStatus::WaitingForReview {
        tasks::transaction(async { Ok(store::clear_wake(task).await?) }).await?;
        return Ok(());
    }
    tasks::transaction(async {
        store::clear_wake(task).await?;
        match &woken {
            Ok(()) => {
                if flagged(&tasks::find(task).await?) {
                    store::clear(task, Utc::now()).await?;
                }
            }
            Err(error) => {
                let message = format!(
                    "The task instance could not be woken: {} Use task:start to retry.",
                    error.message.trim_end()
                );
                store::flag(
                    task,
                    AttentionReason::WakeFailed,
                    Some(&message),
                    Utc::now(),
                )
                .await?;
            }
        }
        workflow::changed(task).await
    })
    .await?;
    if let Err(error) = woken {
        drop(lock);
        if had_slot {
            // `store::clear_wake(task)` has already committed and the task lock is released, so
            // retrying deferred wakes will never self-spawn a duplicate wake for `task`.
            let _ = wake_deferred(host).await;
        }
        tracing::warn!(task, code = error.code, "Could not wake the task instance");
        return Err(error);
    }
    workflow::resume(host, task).await?;
    let waiting = tasks::status_of(&tasks::find(task).await?)? == TaskStatus::WaitingForReview;
    drop(lock);
    // The resumed steps ran above, a conflict round's included; the merge queue looks at the task's pull request again.
    if waiting
        && let Ok(queue) = laravel::resolve::<dyn TaskMergeQueue>().await
        && let Err(error) = queue.task_published(task).await
    {
        tracing::warn!(
            task,
            code = error.code,
            "The merge queue could not look at the woken task"
        );
    }
    // A wake whose step turned out to have nothing left to do, or that the merge queue did not use, parks again.
    if waiting && let Err(error) = crate::park::consider(host, task).await {
        tracing::warn!(
            task,
            code = error.code,
            "Could not look at parking the woken task"
        );
    }
    Ok(())
}

async fn clear_flag(task: i64) -> HostResult<()> {
    tasks::transaction(async {
        if flagged(&tasks::find(task).await?) {
            store::clear(task, Utc::now()).await?;
            workflow::changed(task).await?;
        }
        Ok(())
    })
    .await
}

/// Whether task `task` waits for `task:start` to wake its task instance again.
pub(crate) fn flagged(task: &Row) -> bool {
    task.attention
        .as_ref()
        .is_some_and(|attention| attention.reason == AttentionReason::WakeFailed)
}

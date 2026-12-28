//! Wakes a task's sleeping task instance before a step that needs it (`task/park-and-wake`). Every step that talks to
//! the task instance (an agent turn, the Project check, a merge round's fetch, the publication's export) asks
//! [`ready`] first, so no step is sent to a sleeping task instance and refused.
//!
//! Nothing waits for a wake while it holds the task lock or the task instance: a step that finds its task instance
//! asleep, or held by another Operation, records that it waits for a wake, leaves itself pending and returns, so its
//! caller releases the task lock. The wake runs as its own internal Operation, `tasks.wake`, which holds only the
//! task's wake key. When the wake ends, it takes the task lock again and resumes the pending step, or flags
//! `wake_failed` and keeps the step for `task:start`.
//!
//! `task:wake` (`task/wake`) asks for the same wake on request. It shares the task's one `tasks.wake` Operation: a wake
//! that a step or another request started is answered, never doubled. A wake that only explicit requests asked for
//! resumes no step, clears no flag and parks nothing when it ends. Reads derive `hub.instance_state` here
//! ([`observe`]) from records only, without a lock, a wake or a Conn session.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use chrono::Utc;
use orbit_extension::{
    AdmitOperation, Caller, Host, HostLock, HostResult, InstanceFacts, OperationOutput,
    OperationStatus, Refusal, TaskPageAsk, TaskPageFacts, task_merge::TaskMergeQueue,
};
use orbit_hub_operations::task::TaskInstanceState;
use orbit_proto::instance::INSTANCE_VM_LIMIT_REACHED;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::{
    SLUG, lifecycle,
    model::{AttentionReason, TaskStatus},
    store::{self, Row, TaskInstance},
    tasks, workflow,
};

/// The internal Operation that wakes a task's task instance for its waiting steps.
pub(crate) const KIND: &str = "tasks.wake";

/// Per-application wake coordination state: pending background admission count, per-node slot
/// locks, and in-flight wake instance reservations. Scoped per `Application` so parallel tests
/// never share wake counters or reservations across isolated Hub instances.
pub(crate) struct WakeState {
    pending: tokio::sync::watch::Sender<u64>,
    /// Detached hook work ([`detach`]) that has not ended yet.
    detached: tokio::sync::watch::Sender<u64>,
    node_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    in_flight: Mutex<HashMap<String, Vec<i64>>>,
}

impl Default for WakeState {
    fn default() -> Self {
        Self {
            pending: tokio::sync::watch::Sender::new(0),
            detached: tokio::sync::watch::Sender::new(0),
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

/// Waits until the detached hook work started so far ([`detach`]) and every wake admission it started have ended. Used
/// by `Extension::background_settled`.
pub(crate) async fn settled() {
    let state = state().await;
    let _ = state
        .detached
        .subscribe()
        .wait_for(|detached| *detached == 0)
        .await;
    settled_claims().await;
}

/// One detached piece of hook work, counted until it ends or is dropped.
struct Detached {
    state: Arc<WakeState>,
}

impl Drop for Detached {
    fn drop(&mut self) {
        self.state.detached.send_modify(|detached| *detached -= 1);
    }
}

/// Runs `work` in the background, counted for [`settled`]. A hook that an Operation awaits while it holds node locks
/// detaches the work that can wait for Operations queued behind those locks, such as a deferred wake's
/// `instance.wake`, so that Operation can end and free the nodes.
pub(crate) async fn detach(work: impl std::future::Future<Output = ()> + Send + 'static) {
    let state = state().await;
    state.detached.send_modify(|detached| *detached += 1);
    let detached = Detached { state };
    laravel::task::spawn(async move {
        let _detached = detached;
        work.await;
    });
}

/// Counts in-flight wake reservations on `node` whose instances are still `asleep` and not yet
/// marked `busy` (i.e. claimed by `wake` before `instance.wake` is recorded in SQLite `operations`,
/// avoiding both under-counting races and double-counting once `operations` records `instance.wake`).
pub(crate) async fn unrecorded_in_flight_on(host: &dyn Host, node: &str) -> HostResult<usize> {
    let mut unrecorded = 0;
    for id in claimed_on(node).await {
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

/// The task instances on `node` whose wake holds a slot until it settles, recorded in core or not.
pub(crate) async fn claimed_on(node: &str) -> Vec<i64> {
    state()
        .await
        .in_flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(node)
        .cloned()
        .unwrap_or_default()
}

/// Retries every deferred task instance wake after Linux task capacity changed.
pub(crate) async fn wake_deferred(host: &Arc<dyn Host>) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    for (task, mac) in store::requested_wakes().await? {
        if !mac {
            start(task).await;
        }
    }
    Ok(())
}

/// Admit pinned wakes in request order, waiting only for admission, never for a node.
/// A busy wake already owns its slot. A full host cannot hold up the next host.
pub(crate) async fn drain_mac(host: &Arc<dyn Host>) -> HostResult<()> {
    for (task, mac) in store::requested_wakes().await? {
        if mac {
            // As for task:wake, serialize on the short start key even if an earlier
            // attempt still holds the wake key. Never wait here for a node dispatch.
            let lock = host
                .try_lock(SLUG, &format!("wake:{task}"))
                .unwrap_or_else(|_| HostLock::new(()));
            if let Err(error) = admit_requested(host, task, lock).await {
                // A stale binding must not stall unrelated wakes and starts in the pool.
                tracing::warn!(
                    task,
                    code = error.code,
                    "Could not admit a deferred Mac wake"
                );
            }
        }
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

/// The automatic retry of a failed wake ([`crate::retries`]): the task waits for a wake again, and its end resumes the
/// steps that waited, as `task:start` does.
pub(crate) async fn retry(task: i64) -> HostResult<()> {
    request(task).await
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
        let pending = Pending::enter(state);
        laravel::task::spawn(async move {
            if let Err(error) = run(task, pending).await {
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
async fn claim_linux_slot(
    state: &Arc<WakeState>,
    host: &dyn Host,
    task: i64,
) -> HostResult<SlotAdmission> {
    let Some(binding) = store::task_instance(task).await? else {
        return Ok(SlotAdmission::Ready(None));
    };
    let Some(instance) = binding.instance_id else {
        return Ok(SlotAdmission::Ready(None));
    };
    let Some(facts) = host.instance(instance).await? else {
        return Ok(SlotAdmission::Ready(None));
    };
    if binding.host.is_some() || facts.vm_template.is_some() {
        if binding.host.as_deref() != Some(facts.node.as_str()) || facts.vm_template.is_none() {
            return Err(unavailable());
        }
        // Mac slots are durable and claimed with the Operation in begin.
        return Ok(SlotAdmission::Ready(None));
    }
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

/// Admits task `task`'s requested wake, counted in `pending` until its fast admission ends. A wake that already runs
/// for the task holds its wake key until its node wake settles, which can take as long as the node's queue ahead of
/// it, such as a fleet `node.converge` whose hooks wait in [`settled_claims`]. That wake holds its own slot, so this
/// admission leaves the count before it waits for the key: [`settled_claims`] never waits behind a running wake.
async fn run(task: i64, pending: Pending) -> HostResult<()> {
    let host: Arc<dyn Host> = laravel::resolve::<dyn Host>()
        .await
        .map_err(|_| Refusal::new(500, "internal", "The Hub Host is unavailable."))?
        .into();
    let key = format!("wake:{task}");
    let (lock, _pending) = if let Ok(lock) = host.try_lock(SLUG, &key) {
        (lock, Some(pending))
    } else {
        drop(pending);
        (host.lock(SLUG, &key).await?, None)
    };
    admit_requested(&host, task, lock).await
}

async fn admit_requested(host: &Arc<dyn Host>, task: i64, lock: HostLock) -> HostResult<()> {
    let _start = host.lock(SLUG, &start_key(task)).await?;
    // A wake that `task:wake` started without the wake key runs already: its end resumes the waiting steps.
    if !store::wake_requested(task).await? || running(&**host, task).await?.is_some() {
        return Ok(());
    }
    // Recovery and capacity changes may reach an old queued completion before merge reconciliation.
    if crate::teardown::queued_parked_completion(&**host, task).await? {
        crate::merged::schedule(task);
        return Ok(());
    }
    let slot = match claim_linux_slot(&state().await, &**host, task).await? {
        SlotAdmission::Ready(slot) => slot,
        SlotAdmission::Deferred => return Ok(()),
    };
    match begin(host, task, lock, None, slot).await {
        // A rolled-back admission leaves the original wake request deferred.
        Err(error) if error.code == orbit_extension::INSTANCE_TASK_CAPACITY_REACHED => Ok(()),
        result => result.map(drop),
    }
}

/// Serialize with wake admission so a queued request cannot claim a slot between the check and removal.
/// The task lock already excludes explicit wakes. Leave a running wake or pending cancel to its owner.
pub(crate) async fn finish_parked(host: &Arc<dyn Host>, task: i64) -> HostResult<bool> {
    let _start = host.lock(SLUG, &start_key(task)).await?;
    let pending = store::teardown(task).await?;
    if running(&**host, task).await?.is_some() || pending.as_deref() == Some("cancel") {
        return Ok(false);
    }
    if pending.is_some() || store::wake_requested(task).await? {
        clear_pending_end(host, task).await?;
    }
    Ok(true)
}

/// The short claim under which a wake Operation starts and records itself, so one wake runs per task. Nothing waits for
/// anything else while it holds this claim.
fn start_key(task: i64) -> String {
    format!("wake:{task}:start")
}

/// The `task:wake` request a `tasks.wake` Operation answers: its `request_id` and the task instance it named.
#[derive(Debug, Clone, Copy)]
struct Request {
    id: Uuid,
    instance: i64,
    /// The wake's end retries a `publish_failed` publication.
    retry: bool,
}

impl Request {
    /// Records, in the caller's transaction, that this request on `task` answered `operation`.
    async fn record(self, task: i64, operation: Uuid) -> HostResult<()> {
        // A refused admission leaves every retry intact.
        crate::retries::clear(task).await?;
        // Only an accepted wake waits to retry the publication: written with the Operation, or not at all.
        if self.retry {
            store::request_wake(task, Utc::now()).await?;
        }
        store::record_wake_request(
            &self.id.to_string(),
            task,
            self.instance,
            &operation.to_string(),
            Utc::now(),
        )
        .await?;
        Ok(())
    }
}

/// A Mac wake consumes a durable slot. Check the original host and take the slot
/// inside the same transaction as the wake marker, before dispatch can begin.
async fn claim_wake_slot(host: &dyn Host, task: i64) -> HostResult<()> {
    let Some(binding) = store::task_instance(task).await? else {
        return Ok(());
    };
    if let (Some(name), Some(instance)) = (binding.host, binding.instance_id) {
        let node = host.node(&name).await?.ok_or_else(capacity_reached)?;
        if !store::claim_vm_slot(task, instance, &node).await? {
            return Err(capacity_reached());
        }
    }
    Ok(())
}

/// Starts task `task`'s `tasks.wake` Operation, holding `lock` until it ends. The transaction that records the Operation
/// (and a keyed request's `Idempotency-Key`) also records it as the task's running wake and, for `task:wake`, binds the
/// request to it; only then is the wake dispatched. A failure there rolls all of it back with nothing sent. A wake for
/// `request` wakes only the task instance it named. `slot` is the node's task slot the wake of a sleeping Linux task
/// instance claimed ([`claim_linux_slot`]); it is released once the node wake settles, or when nothing is dispatched.
/// Called with [`start_key`] held, after [`running`] found none.
async fn begin(
    host: &Arc<dyn Host>,
    task: i64,
    lock: HostLock,
    request: Option<Request>,
    slot: Option<WakeSlotGuard>,
) -> HostResult<Uuid> {
    let worker = Arc::clone(host);
    let admission = Arc::clone(host);
    // Runs in the transaction that records the Operation.
    let admit: AdmitOperation = Box::new(move |operation| {
        Box::pin(async move {
            claim_wake_slot(&*admission, task).await?;
            store::set_wake_operation(task, Some(&operation.to_string())).await?;
            if let Some(request) = request {
                request.record(task, operation).await?;
                workflow::changed(task).await?;
            }
            Ok(())
        })
    });
    let operation = host
        .start_admitted_internal_operation_with_input(
            KIND,
            crate::operation_input(task),
            lock,
            admit,
            Box::pin(async move { wake(&worker, task, request, slot).await }),
        )
        .await?;
    Ok(operation.id)
}

/// Task `task`'s `tasks.wake` Operation while it runs. A recorded Operation that ended, or that a
/// Hub restart cut off, is none.
pub(crate) async fn running(host: &dyn Host, task: i64) -> HostResult<Option<Uuid>> {
    let Some(id) = store::wake_operation(task)
        .await?
        .and_then(|id| id.parse::<Uuid>().ok())
    else {
        return Ok(None);
    };
    Ok(host
        .operation(id)
        .await?
        .filter(|op| op.status == OperationStatus::Running)
        .map(|op| op.id))
}

/// The wake fields a page reads together with its instance bindings.
#[derive(Debug, Default)]
pub(crate) struct WakeRecord {
    pub requested: bool,
    pub operation: Option<String>,
}

impl WakeRecord {
    pub(crate) fn operation(&self) -> Option<Uuid> {
        self.operation.as_deref()?.parse().ok()
    }
}

/// The result of a `tasks.wake` Operation.
#[derive(Debug, Serialize)]
struct Output {
    task_id: i64,
    instance_id: Option<i64>,
    outcome: Outcome,
}

/// How a `tasks.wake` Operation ended well.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    /// The wake ran.
    Woken,
    /// The task instance was awake: nothing was sent to the node.
    AlreadyAwake,
}

/// The `tasks.wake` Operation: wakes the task instance without the task lock, then takes the lock and resumes the
/// steps that waited, or flags `wake_failed`. A wake no step waits for (only `task:wake` asked for it, or the task ended
/// meanwhile) changes nothing on the task: its result or error is the whole answer. An end of a merged task that the wake
/// held off runs once it is over.
///
/// A wake that `task:wake` started (`request`) first checks that the task still names the task instance the request
/// named; if it was replaced since, nothing is sent and the Operation fails with `tasks.instance_unavailable`. `slot`
/// holds the node's task slot until the node wake settles.
async fn wake(
    host: &Arc<dyn Host>,
    task: i64,
    request: Option<Request>,
    slot: Option<WakeSlotGuard>,
) -> HostResult<OperationOutput> {
    let mut completion_handled = false;
    let had_slot = slot.is_some();
    let woken = wake_and_resume(host, task, request, slot, &mut completion_handled).await;
    if !completion_handled {
        crate::merged::after_hold(task).await?;
    }
    if had_slot && woken.is_err() {
        // The slot this wake claimed is free. Deferred wakes come first; then a queued start may use it.
        settled_claims().await;
        crate::queue::wake_linux(host).await;
    }
    woken
}

/// The `tasks.wake` job that `task:wake` dispatches for `expected`, without a node slot, for tests of its own checks.
#[cfg(test)]
pub(crate) async fn wake_job(
    host: &Arc<dyn Host>,
    task: i64,
    expected: Option<i64>,
) -> HostResult<OperationOutput> {
    let request = expected.map(|instance| Request {
        id: Uuid::new_v4(),
        instance,
        retry: false,
    });
    wake(host, task, request, None).await
}

async fn wake_and_resume(
    host: &Arc<dyn Host>,
    task: i64,
    request: Option<Request>,
    slot: Option<WakeSlotGuard>,
    completion_handled: &mut bool,
) -> HostResult<OperationOutput> {
    let binding = store::task_instance(task).await?;
    let instance = binding.as_ref().and_then(|binding| binding.instance_id);
    if request.is_some_and(|r| instance != Some(r.instance))
        || binding
            .as_ref()
            .is_some_and(|b| b.host.is_some() && !b.slot_held)
    {
        let had_slot = slot.is_some();
        drop(slot);
        if had_slot {
            let _ = wake_deferred(host).await;
        }
        return replaced(host, task).await;
    }
    // The one safety wake of a teardown has its own short deadline: its end must not wait long for a task instance that
    // cannot wake (`crate::teardown`). It sends no turn, so it leaves the review tools alone.
    let teardown = store::teardown(task).await?.is_some();
    let woken = match instance {
        Some(instance) if teardown => tokio::time::timeout(
            crate::teardown::safety_wake_timeout(),
            host.instance_wake(instance, Vec::new()),
        )
        .await
        .unwrap_or_else(|_| Err(crate::teardown::timed_out())),
        Some(instance) => {
            host.instance_wake(instance, lifecycle::receipt_files())
                .await
        }
        None => Ok(()),
    };
    let had_slot = slot.is_some();
    drop(slot);
    let output = || {
        OperationOutput::new(Output {
            task_id: task,
            instance_id: instance,
            outcome: Outcome::Woken,
        })
    };
    let lock = host.lock(SLUG, &task.to_string()).await?;
    if let Err(error) = &woken
        && error.code == INSTANCE_VM_LIMIT_REACHED
        && let Some(instance) = instance
        && binding.is_some_and(|b| b.host.is_some())
    {
        // Apple refused the start. Keep automatic work (including a safety wake)
        // pending until a real capacity event. Do not signal this release as new capacity.
        tasks::transaction(async {
            store::release_refused_slot(task, instance).await?;
            if request.is_some_and(|r| r.retry) && store::teardown(task).await?.is_none() {
                store::clear_wake(task).await?;
            }
            clear_operation(host, task).await?;
            workflow::changed(task).await
        })
        .await?;
        *completion_handled = teardown;
        return Err(error.clone());
    }
    // A cancel or completion that ran meanwhile ended the request with the task.
    if !store::wake_requested(task).await? {
        tasks::transaction(async { clear_operation(host, task).await }).await?;
        drop(lock);
        if let Err(error) = tasks::transaction(async { workflow::changed(task).await }).await {
            tracing::warn!(task, code = error.code, "Could not announce the wake's end");
        }
        return match woken {
            Ok(()) => output(),
            Err(error) => {
                if had_slot {
                    let _ = wake_deferred(host).await;
                }
                tracing::warn!(task, code = error.code, "Could not wake the task instance");
                Err(error)
            }
        };
    }
    // A teardown that waited for its safety wake runs again now, with the task lock, and reads the unsaved work; a wake
    // that failed or timed out holds it as unknown work. Neither asks for another wake.
    if let Some(end) = store::teardown(task)
        .await?
        .as_deref()
        .and_then(lifecycle::End::parse)
    {
        let failed = woken.is_err();
        let resumed = teardown_resume(host, task, end, lock, woken, output).await;
        // A completion was either held for unknown work or handed the task lock. Only a cancel
        // overtaken by a merge or a failure to start the resumed end still needs the merge hook.
        *completion_handled =
            matches!(end, lifecycle::End::Complete) && (failed || resumed.is_ok());
        if failed && had_slot {
            // The wake that failed released its node's task slot: a deferred wake may use it now.
            let _ = wake_deferred(host).await;
        }
        return resumed;
    }
    // A merged task that only waits resumes nothing: its end follows the wake.
    let row = tasks::find(task).await?;
    if row.merged_at.is_some() && tasks::status_of(&row)? == TaskStatus::WaitingForReview {
        tasks::transaction(async {
            store::clear_wake(task).await?;
            clear_operation(host, task).await?;
            workflow::changed(task).await
        })
        .await?;
        drop(lock);
        return match woken {
            Ok(()) => output(),
            Err(error) => {
                if had_slot {
                    let _ = wake_deferred(host).await;
                }
                tracing::warn!(task, code = error.code, "Could not wake the task instance");
                Err(error)
            }
        };
    }
    // The node of a wake that failed, whose agent's return pulls its automatic retry forward.
    let node = match (&woken, instance) {
        (Err(_), Some(instance)) => host.instance(instance).await?.map(|facts| facts.node),
        _ => None,
    };
    tasks::transaction(async {
        store::clear_wake(task).await?;
        clear_operation(host, task).await?;
        match &woken {
            Ok(()) => {
                if flagged(&tasks::find(task).await?) {
                    store::clear(task, Utc::now()).await?;
                }
                crate::retries::done(task, crate::retries::RetryKind::Wake).await?;
            }
            Err(error) => {
                // A failed publication keeps its flag, so the next wake or start still retries it.
                let reason = if workflow::publication_retry(&tasks::find(task).await?).await? {
                    AttentionReason::PublishFailed
                } else {
                    AttentionReason::WakeFailed
                };
                let message = format!(
                    "The task instance could not be woken: {} Use task:start to retry.",
                    error.message.trim_end()
                );
                store::flag(task, reason, Some(&message), Utc::now()).await?;
                crate::retries::record(
                    task,
                    crate::retries::RetryKind::Wake,
                    &error.message,
                    node.as_deref(),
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
    // A step that fails, such as a publication retry that fails again, still lets the waiting task park below.
    let resumed = workflow::resume(host, task).await;
    let status = tasks::status_of(&tasks::find(task).await?)?;
    // A resumed publication can still be Reviewing with no reviewer dispatched
    // and no CI event forthcoming. Refresh that draft after releasing the lock.
    let refresh = status == TaskStatus::WaitingForReview
        || (status == TaskStatus::Reviewing
            && workflow::draft(task).await?.is_some_and(|d| !d.ready));
    drop(lock);
    if refresh
        && resumed.is_ok()
        && let Ok(queue) = laravel::resolve::<dyn TaskMergeQueue>().await
        && let Err(error) = queue.task_published(task).await
    {
        tracing::warn!(
            task,
            code = error.code,
            "The merge queue could not look at the woken task"
        );
    }
    // Even a running task can be idle after a resume attempt.
    if let Err(error) = crate::park::consider(host, task).await {
        tracing::warn!(
            task,
            code = error.code,
            "Could not look at parking the woken task"
        );
    }
    resumed?;
    output()
}

/// A later sleep can finish after the node wakes but before this task releases
/// its wake claim. Recheck in the transaction clearing the marker.
async fn clear_operation(host: &Arc<dyn Host>, task: i64) -> HostResult<()> {
    store::set_wake_operation(task, None).await?;
    if let Some(binding) = store::task_instance(task).await?
        && binding.host.is_some()
        && binding.slot_held
        && let Some(instance) = binding.instance_id
        && store::release_parked_slot(task, instance).await?
    {
        let host = Arc::clone(host);
        laravel::db::after_commit(move || async move {
            crate::queue::wake(&host).await;
            Ok(())
        })
        .await
        .map_err(crate::database_error)?;
    }
    Ok(())
}

/// Retire the pending end and any slot held for a confirmed stop, whether the wake ran or became unnecessary.
async fn clear_pending_end(host: &Arc<dyn Host>, task: i64) -> HostResult<()> {
    tasks::transaction(async {
        store::clear_wake(task).await?;
        store::clear_teardown(task).await?;
        clear_operation(host, task).await?;
        workflow::changed(task).await
    })
    .await
}

/// The end of a teardown's safety wake, with the task lock: the wake request and the pending teardown go, and the end
/// runs again in its own Operation, which takes over the task lock, or is held when the task instance did not wake.
async fn teardown_resume(
    host: &Arc<dyn Host>,
    task: i64,
    end: lifecycle::End,
    lock: HostLock,
    woken: HostResult<()>,
    output: impl FnOnce() -> HostResult<OperationOutput>,
) -> HostResult<OperationOutput> {
    clear_pending_end(host, task).await?;
    if let Err(error) = woken {
        let held = crate::teardown::wake_failed(task, end, &error).await;
        drop(lock);
        tracing::warn!(
            task,
            code = error.code,
            held = held.code,
            "The teardown's safety wake failed"
        );
        return Err(error);
    }
    // The resumed end runs as its own Operation kind: `tasks.complete` for a completion, `tasks.cancel` for a cancel.
    let kind = end.kind();
    let worker = Arc::clone(host);
    host.start_internal_operation_with_input(
        kind,
        crate::operation_input(task),
        lock,
        Box::pin(async move {
            lifecycle::close(&worker, task, end, crate::teardown::Check::AfterWake).await?;
            crate::recovery::output(task, None).await
        }),
    )
    .await?;
    output()
}

/// Ends a `task:wake` wake whose task instance was replaced before it ran: sends nothing, clears the running wake and,
/// when a step waits for a wake, starts that wake for the task instance the task names now.
async fn replaced(host: &Arc<dyn Host>, task: i64) -> HostResult<OperationOutput> {
    let lock = host.lock(SLUG, &task.to_string()).await?;
    tasks::transaction(async {
        clear_operation(host, task).await?;
        workflow::changed(task).await
    })
    .await?;
    let waiting = store::wake_requested(task).await?;
    drop(lock);
    if waiting {
        start(task).await;
    }
    Err(unavailable())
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

// ---- reads ----

/// What a read reports about a top-level task's task instance: its state, and its facts when they match the task's
/// binding. Records only: no lock, no wake, no Conn session.
pub(crate) struct Observed {
    pub state: TaskInstanceState,
    pub facts: Option<InstanceFacts>,
}

impl Observed {
    /// The verified task instance's ID that the state describes: none for `unknown`, even when its records match.
    pub(crate) fn instance_id(&self) -> Option<i64> {
        self.facts
            .as_ref()
            .filter(|_| self.state != TaskInstanceState::Unknown)
            .map(|facts| facts.id)
    }

    fn unknown() -> Self {
        Self {
            state: TaskInstanceState::Unknown,
            facts: None,
        }
    }
}

/// Whether Instance `facts` is still the task instance that `binding` names for `task`: the same ID, Project, node and
/// name, a restricted copy and not a production Instance.
fn matches(task: &Row, binding: &TaskInstance, id: i64, facts: &InstanceFacts) -> bool {
    facts.id == id && copy_of(task, binding, facts)
}

/// Whether Instance `facts` is the restricted copy reserved for `task` under `binding`'s name, whatever its ID.
pub(crate) fn copy_of(task: &Row, binding: &TaskInstance, facts: &InstanceFacts) -> bool {
    facts.project_id == task.project_id
        && binding.host.as_ref().is_none_or(|node| node == &facts.node)
        && facts.name == binding.name
        && facts.restricted
        && !facts.production
}

/// Derives `hub.instance_state` for top-level task `task` in `status` with its `binding`, from the page's `fleet` facts.
/// Anything unreadable, contradictory or mismatched is `unknown`, which offers nothing.
pub(crate) fn observe(
    fleet: Option<&TaskPageFacts>,
    task: &Row,
    status: TaskStatus,
    binding: Option<&TaskInstance>,
    wake: &WakeRecord,
) -> Observed {
    if status.ended() {
        return Observed::unknown();
    }
    let Some((binding, id)) = binding.and_then(|b| b.instance_id.map(|id| (b, id))) else {
        if let Some(state) = unbound(fleet, task, binding) {
            return Observed { state, facts: None };
        }
        // `provisioned` records the Instance and moves the task on together: a started task without one is contradictory.
        return Observed {
            state: if matches!(status, TaskStatus::Backlog | TaskStatus::Todo) {
                TaskInstanceState::Unassigned
            } else {
                TaskInstanceState::Unknown
            },
            facts: None,
        };
    };
    let Some(fleet) = fleet else {
        return Observed::unknown();
    };
    let Some(facts) = fleet.instances.iter().find(|facts| facts.id == id) else {
        return Observed {
            state: TaskInstanceState::Missing,
            facts: None,
        };
    };
    if !matches(task, binding, id, facts) {
        return Observed::unknown();
    }
    let waking = wake.requested
        || wake
            .operation()
            .is_some_and(|operation| fleet.running.contains(&operation));
    let state = match (facts.status.as_str(), facts.power.as_str()) {
        ("creating", _) => TaskInstanceState::Creating,
        ("failed", _) => TaskInstanceState::Failed,
        ("destroying", _) => TaskInstanceState::Removing,
        ("active", "awake" | "asleep") if waking => TaskInstanceState::Waking,
        ("active", "awake") => TaskInstanceState::Awake,
        ("active", "asleep") => TaskInstanceState::Asleep,
        _ => TaskInstanceState::Unknown,
    };
    Observed {
        state,
        facts: Some(facts.clone()),
    }
}

/// The state of the copy a start reserved under `binding`'s name before `provisioned` recorded its ID: the clone runs,
/// failed or is being rolled back. Read by Project and name for this answer only; it grants nothing, so the read keeps no
/// facts and no ID of it.
fn unbound(
    fleet: Option<&TaskPageFacts>,
    task: &Row,
    binding: Option<&TaskInstance>,
) -> Option<TaskInstanceState> {
    let binding = binding.filter(|binding| binding.instance_id.is_none())?;
    let copy = fleet?
        .instances
        .iter()
        .find(|copy| copy_of(task, binding, copy))?;
    Some(match copy.status.as_str() {
        "creating" | "active" => TaskInstanceState::Creating,
        "failed" => TaskInstanceState::Failed,
        "destroying" => TaskInstanceState::Removing,
        _ => TaskInstanceState::Unknown,
    })
}

/// Whether a read offers `wake`: a sleeping task instance that no Operation holds. The caller's Hub access is
/// checked before.
pub(crate) fn offered(observed: &Observed) -> bool {
    observed.state == TaskInstanceState::Asleep
        && observed.facts.as_ref().is_some_and(|facts| !facts.busy)
}

// ---- task:wake ----

/// The validated body of `task:wake`: the caller's `request_id` and the task instance it read.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Input {
    pub request_id: Uuid,
    pub instance_id: i64,
}

impl Input {
    pub(crate) fn parse(body: &[u8]) -> HostResult<Self> {
        let value: Value = serde_json::from_slice(body).map_err(|_| {
            crate::validation("Send a JSON object with request_id and instance_id.")
        })?;
        let Some(map) = value.as_object() else {
            return Err(crate::validation("body: must be a JSON object"));
        };
        let mut errors = crate::validation::Errors::default();
        for key in map.keys() {
            if key != "request_id" && key != "instance_id" {
                errors.add(key.clone(), "is not a task:wake field");
            }
        }
        let request_id = match map.get("request_id") {
            Some(Value::String(text)) => match Uuid::parse_str(text) {
                Ok(id) if !id.is_nil() => Some(id),
                _ => {
                    errors.add("request_id", "must be a non-nil UUID");
                    None
                }
            },
            None | Some(Value::Null) => {
                errors.add("request_id", "is required");
                None
            }
            Some(_) => {
                errors.add("request_id", "must be a UUID string");
                None
            }
        };
        let instance_id = match map.get("instance_id") {
            Some(Value::Number(number)) => match number.as_i64() {
                Some(id) if id >= 1 => Some(id),
                _ => {
                    errors.add("instance_id", "must be a positive integer");
                    None
                }
            },
            None | Some(Value::Null) => {
                errors.add("instance_id", "is required");
                None
            }
            Some(_) => {
                errors.add("instance_id", "must be a positive integer");
                None
            }
        };
        errors.finish()?;
        let (Some(request_id), Some(instance_id)) = (request_id, instance_id) else {
            unreachable!("a missing field added an error");
        };
        Ok(Self {
            request_id,
            instance_id,
        })
    }

    fn request(self) -> Request {
        Request {
            id: self.request_id,
            instance: self.instance_id,
            retry: false,
        }
    }
}

/// `task:wake` for a sleeping task instance whose node has no free task slot: nothing is woken or recorded.
fn capacity_reached() -> Refusal {
    Refusal::conflict(
        orbit_extension::INSTANCE_TASK_CAPACITY_REACHED,
        "The task instance's node has no available slot. Repeat the request when the node has capacity.",
    )
}

fn unavailable() -> Refusal {
    Refusal::conflict(
        "tasks.instance_unavailable",
        "The task has no task instance that can be woken: it has ended, never had one, or its task instance is being created, failed, is being removed, is missing, cannot be verified or was replaced. Read the task again.",
    )
}

/// The write needs the Hub access of the other task lifecycle commands, which reaches every node and with it the
/// node access `instance:wake` needs. Checked again under the task lock.
async fn authorize(host: &dyn Host, caller: &Caller) -> HostResult<()> {
    if host.hub_access(caller).await? {
        Ok(())
    } else {
        Err(Refusal::new(
            403,
            "node_access.required",
            "Waking a task needs Hub access and node access to its task instance's node.",
        ))
    }
}

/// The Operation `input`'s `request_id` answered before, whatever happened since; a conflict when it named another task
/// or another task instance.
async fn replay(
    host: &dyn Host,
    task: i64,
    input: Input,
) -> HostResult<Option<axum::response::Response>> {
    let Some(recorded) = store::wake_request(&input.request_id.to_string()).await? else {
        return Ok(None);
    };
    if recorded.task != task || recorded.instance != input.instance_id {
        return Err(Refusal::conflict(
            "tasks.idempotency_conflict",
            "This request_id was already used for another task or task instance.",
        ));
    }
    let operation = recorded
        .operation
        .parse()
        .map_err(|_| crate::database_error(laravel::Error::msg("stored wake operation")))?;
    host.accepted_operation(operation)
        .await?
        .map(Some)
        .ok_or_else(|| Refusal::new(500, "internal", "The wake's Operation is missing."))
}

/// A `tasks.wake` Operation that succeeds at once with `outcome`, for a task instance that needs no wake. `request` is
/// bound to it before it is dispatched. Answers once it is recorded as ended, so the caller gets it settled.
async fn answer_without_wake(
    host: &Arc<dyn Host>,
    task: i64,
    request: Request,
    outcome: Outcome,
) -> HostResult<Uuid> {
    let output = OperationOutput::new(Output {
        task_id: task,
        instance_id: Some(request.instance),
        outcome,
    })?;
    // Runs in the transaction that records the Operation.
    let admit: AdmitOperation =
        Box::new(move |operation| Box::pin(async move { request.record(task, operation).await }));
    let operation = host
        .start_admitted_internal_operation_with_input(
            KIND,
            crate::operation_input(task),
            HostLock::new(()),
            admit,
            Box::pin(async move { Ok(output) }),
        )
        .await?;
    host.wait_operation(operation.id, Duration::from_secs(10))
        .await?;
    Ok(operation.id)
}

/// `task:wake`: wakes task `id`'s sleeping task instance on request, sharing the task's one `tasks.wake` Operation, and
/// advances the task only to retry a `publish_failed` publication at the wake's end. Every condition, the task
/// instance's identity included, is read again under the task lock; a refusal records nothing. The request is bound to
/// its Operation before anything is dispatched.
pub(crate) async fn explicit(
    host: Arc<dyn Host>,
    caller: &Caller,
    id: i64,
    input: Input,
) -> HostResult<axum::response::Response> {
    let task = tasks::find(id).await?;
    if task.parent_id.is_some() {
        return Err(Refusal::conflict(
            "tasks.subtask_lifecycle",
            "Wake the top-level task.",
        ));
    }
    authorize(&*host, caller).await?;
    if let Some(answer) = replay(&*host, id, input).await? {
        return Ok(answer);
    }
    // Concurrent deliveries of one request_id, on any task, are serialized; the later one replays the first.
    let _request = host.try_lock(SLUG, &format!("wake-request:{}", input.request_id))?;
    let lock = host.try_lock(SLUG, &id.to_string())?;
    if let Some(answer) = replay(&*host, id, input).await? {
        return Ok(answer);
    }
    authorize(&*host, caller).await?;
    let task = tasks::find(id).await?;
    let binding = store::task_instance(id).await?;
    let ask = TaskPageAsk {
        instances: binding.iter().filter_map(|b| b.instance_id).collect(),
        ..TaskPageAsk::default()
    };
    let observed = observe(
        host.task_page(&ask).await.ok().as_ref(),
        &task,
        tasks::status_of(&task)?,
        binding.as_ref(),
        // A wake in progress is joined below, so it needs no state of its own here.
        &WakeRecord::default(),
    );
    let Some(facts) = observed.facts else {
        return Err(unavailable());
    };
    // A task instance replaced since the caller's read, however consistent, is not the one it asked to wake.
    if facts.id != input.instance_id
        || !matches!(
            observed.state,
            TaskInstanceState::Asleep | TaskInstanceState::Waking | TaskInstanceState::Awake
        )
    {
        return Err(unavailable());
    }
    // A failed publication is retried at the wake's end, as a step waiting for the wake is, also on an awake task
    // instance; the task instance is kept.
    let retry = !store::wake_requested(id).await? && workflow::publication_retry(&task).await?;
    let request = Request {
        retry,
        ..input.request()
    };
    let start = host.lock(SLUG, &start_key(id)).await?;
    let operation = if let Some(running) = running(&*host, id).await? {
        tasks::transaction(async { request.record(id, running).await }).await?;
        running
    } else if retry || store::wake_requested(id).await? || !(facts.busy || facts.power == "awake") {
        // A step waits for a wake that has not started yet, or the task instance sleeps. A step's own start that holds
        // the wake key waits behind this claim and then finds this wake running. Waking a sleeping Linux task instance
        // takes one of its node's task slots, as Orbit's own wake does; a full node refuses the request and records
        // nothing, and the slot is released if nothing is dispatched.
        let slot = match claim_linux_slot(&state().await, &*host, id).await? {
            SlotAdmission::Ready(slot) => slot,
            SlotAdmission::Deferred => return Err(capacity_reached()),
        };
        let wake = host
            .try_lock(SLUG, &format!("wake:{id}"))
            .unwrap_or_else(|_| HostLock::new(()));
        begin(&host, id, wake, Some(request), slot).await?
    } else if facts.busy {
        return Err(Refusal::conflict(
            "instance.lifecycle_busy",
            "Another Operation holds the task instance. Repeat the request once it ends.",
        ));
    } else {
        answer_without_wake(&host, id, request, Outcome::AlreadyAwake).await?
    };
    drop(start);
    drop(lock);
    host.accepted_operation(operation)
        .await?
        .ok_or_else(|| Refusal::new(500, "internal", "The wake's Operation is missing."))
}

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
//! resumes no step, clears no flag and parks nothing when it ends.
//!
//! A sleeping Linux task instance needs its node's `task_slots` to wake. A requested wake that finds too few records why it
//! waits (`wake_waiting`) and reserves its node: [`drain_linux`] admits the wakes of each node in request order, and core
//! places no new copy on a node that [`reserved_nodes`] names. A task instance that is awake when its wake is admitted needs
//! none, but the Operation that holds it may be its sleep. Core never wakes it without slots then: the wake goes back to
//! the queue and takes its turn ([`send_back`]). Every new wake and every retry goes through the one queue
//! [`crate::queue::wake_linux`] signals. Reads derive `hub.instance_state` here
//! ([`observe`]) from records only, without a lock, a wake or a Conn session.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use chrono::Utc;
use orbit_extension::{
    AdmitOperation, Caller, Host, HostLock, HostResult, InstanceFacts, NodeFacts, OperationOutput,
    OperationStatus, Refusal, TaskPageAsk, TaskPageFacts, TaskSlots, task_merge::TaskMergeQueue,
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

/// Per-application wake coordination state: pending background admission count and in-flight wake
/// instance reservations. Scoped per `Application` so parallel tests
/// never share wake counters or reservations across isolated Hub instances.
pub(crate) struct WakeState {
    pending: tokio::sync::watch::Sender<u64>,
    in_flight: Mutex<HashMap<String, Vec<i64>>>,
    /// The tasks whose running Linux wake was admitted without slots ([`Unslotted`]).
    unslotted: Mutex<HashSet<i64>>,
    /// The tasks whose wake a Mac refused at its VM limit, and the Mac capacity epoch it happened in ([`refused`]).
    refused: Mutex<(u64, HashSet<i64>)>,
}

impl Default for WakeState {
    fn default() -> Self {
        Self {
            pending: tokio::sync::watch::Sender::new(0),
            in_flight: Mutex::default(),
            unslotted: Mutex::default(),
            refused: Mutex::default(),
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

/// The running wake of a Linux task instance that needed no slot when it was admitted, until its node wake settles. Should
/// the task instance fall asleep first, the wake counts among those that wait for slots, so nothing younger takes the
/// slots that sleep frees before the wake asks for them.
struct Unslotted {
    state: Arc<WakeState>,
    task: i64,
}

impl Unslotted {
    fn new(state: &Arc<WakeState>, task: i64) -> Self {
        let unslotted = Self {
            state: Arc::clone(state),
            task,
        };
        unslotted.tasks().insert(task);
        unslotted
    }

    fn tasks(&self) -> std::sync::MutexGuard<'_, HashSet<i64>> {
        self.state
            .unslotted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for Unslotted {
    fn drop(&mut self) {
        self.tasks().remove(&self.task);
    }
}

/// What an admitted wake holds until its node wake settles.
enum Hold {
    /// A Mac's slot is durable ([`claim_wake_slot`]).
    Mac,
    Slots(#[expect(dead_code, reason = "held until it drops")] WakeSlotGuard),
    Unslotted(#[expect(dead_code, reason = "held until it drops")] Unslotted),
}

enum SlotAdmission {
    Ready(Hold),
    /// The node cannot take the wake now, and why.
    Deferred(String),
}

/// Waits until every wake admission started so far has finished its fast claim + `tasks.wake` launch (or was deferred due
/// to full `task_slots`), without waiting for the node wake itself to complete. Used by
/// `Extension::background_settled`.
pub(crate) async fn settled_claims() {
    let state = state().await;
    let _ = state
        .pending
        .subscribe()
        .wait_for(|pending| *pending == 0)
        .await;
    crate::queue::linux_wakes_settled().await;
}

/// Records that a Mac refused `task`'s wake at its VM limit.
async fn refuse(task: i64) {
    let epoch = crate::queue::mac_epoch().await;
    let state = state().await;
    let mut refused = state
        .refused
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if refused.0 != epoch {
        *refused = (epoch, HashSet::new());
    }
    refused.1.insert(task);
}

/// Whether a Mac refused `task`'s wake at its VM limit and no Mac capacity changed since. Only the Mac queue tries it
/// again then ([`drain_mac`]): an owner's freed slot is no VM capacity, and two refused wakes of one owner would
/// otherwise start each other without end.
pub(crate) async fn refused(task: i64) -> bool {
    let epoch = crate::queue::mac_epoch().await;
    let state = state().await;
    let refused = state
        .refused
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    refused.0 == epoch && refused.1.contains(&task)
}

/// The task instances on `node` whose wake holds its slots until it settles, recorded in core or not. Core counts each
/// once beside its own records ([`orbit_extension::Extension::claimed_linux_wakes`]).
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

/// A deferred wake that still needs its sleeping task instance's slots on `node`.
struct Sleeper {
    task: i64,
    published: bool,
    requested_at: String,
    node: String,
    needed: usize,
}

/// The Linux wakes that wait for slots while their task instance sleeps, published pull requests first and then in
/// request order: those that were refused them, and those whose task instance fell asleep after they were admitted
/// without ([`Unslotted`]). One that is gone, being removed or already awake needs no slot.
async fn sleepers(host: &dyn Host) -> HostResult<Vec<Sleeper>> {
    let state = state().await;
    let unslotted = |task: i64| {
        state
            .unslotted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&task)
    };
    let mut sleepers = Vec::new();
    for wake in store::linux_wakes().await? {
        if !wake.waiting_for_slots && !unslotted(wake.task) {
            continue;
        }
        let Some(facts) = host.instance(wake.instance).await? else {
            continue;
        };
        if facts.status != "active" || !takes_slot(&facts) {
            continue;
        }
        sleepers.push(Sleeper {
            task: wake.task,
            published: wake.published,
            requested_at: wake.requested_at,
            needed: host.wake_task_slots(wake.instance).await?.needed,
            node: facts.node,
        });
    }
    Ok(sleepers)
}

/// The Linux nodes a deferred wake reserves: online, with `task_slots` that can hold it. Core places no new task copy
/// there until the wake got its slots ([`orbit_extension::Extension::deferred_linux_wake_nodes`]). A wake that needs more
/// than its node's whole `task_slots`, or whose node is offline, reserves nothing: no freed slot could admit it.
pub(crate) async fn reserved_nodes() -> HostResult<Vec<String>> {
    let host: Arc<dyn Host> = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?
        .into();
    let mut reserved: Vec<String> = Vec::new();
    for sleeper in sleepers(&*host).await? {
        if !reserved.contains(&sleeper.node)
            && let Some(node) = host.node(&sleeper.node).await?
            && node.online
            && node
                .task_slots
                .is_some_and(|cap| sleeper.needed <= usize::from(cap))
        {
            reserved.push(sleeper.node);
        }
    }
    Ok(reserved)
}

/// Admits the requested wakes of Linux task instances in request order. Each waits only for its own admission, never for
/// a node, so a node that is full or stalled holds up no other. On one node, a wake that waits for slots keeps the later
/// ones waiting too ([`deferral`]).
pub(crate) async fn drain_linux(host: &Arc<dyn Host>) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    drain(host, Platform::Linux).await
}

/// Admits pinned Mac wakes in request order. A full host cannot hold up the next host.
pub(crate) async fn drain_mac(host: &Arc<dyn Host>) -> HostResult<()> {
    drain(host, Platform::Mac).await
}

/// Where a task instance runs, which decides what its wake waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    Linux,
    Mac,
}

/// Admits the requested wakes of `platform` in request order, waiting only for admission, never for a node.
/// A busy wake already owns its slot.
async fn drain(host: &Arc<dyn Host>, platform: Platform) -> HostResult<()> {
    for (task, mac) in store::requested_wakes().await? {
        if mac == (platform == Platform::Mac) {
            // As for task:wake, serialize on the short start key even if an earlier
            // attempt still holds the wake key. Never wait here for a node dispatch.
            let lock = host
                .try_lock(SLUG, &format!("wake:{task}"))
                .unwrap_or_else(|_| HostLock::new(()));
            if let Err(error) = admit_requested(host, task, lock).await {
                // A stale binding must not stall unrelated wakes and starts.
                tracing::warn!(
                    task,
                    code = error.code,
                    "Could not admit a requested task instance wake"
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
        if stop_waiting(task).await? {
            // Someone else woke it. The steps its own wake was to resume still wait for that wake.
            start(task).await;
        }
        return Ok(true);
    }
    if workflow::offline_recovery(&tasks::find(task).await?).await?
        && host
            .node(&facts.node)
            .await?
            .is_some_and(|node| !node.online)
    {
        return Err(workflow::node_offline());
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

/// Clears the reason `task`'s wake waited and keeps its request. Answers whether it waited.
async fn stop_waiting(task: i64) -> HostResult<bool> {
    tasks::transaction(async {
        let waited = store::clear_wake_waiting(task).await?;
        if waited {
            tasks::publish(tasks::UPDATED, task).await?;
        }
        Ok(waited)
    })
    .await
}

/// Clears `task`'s wake request in the caller's transaction. A wake that still waited for slots gives up its node's
/// reservation: once this commits, the Linux queue looks at the node again.
pub(crate) async fn retire(host: &Arc<dyn Host>, task: i64) -> HostResult<()> {
    if store::clear_wake(task).await? {
        reopen(host).await?;
    }
    Ok(())
}

/// Signals the Linux queue once the caller's transaction commits.
async fn reopen(host: &Arc<dyn Host>) -> HostResult<()> {
    let host = Arc::clone(host);
    laravel::db::after_commit(move || async move {
        crate::queue::wake_linux(&host).await;
        Ok(())
    })
    .await
    .map_err(crate::database_error)
}

/// Starts `task`'s requested wake in the background. One wake runs per task at a time. A Linux wake takes its turn in the
/// Linux queue; a Mac wake that finds another one running waits for it and then finds nothing left to wake.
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

/// Starts `tasks`' requested Mac wakes in priority order in the background, waiting only for each task's fast
/// admission before moving to the next so an owner's published pull request claims its slot ahead of an unpublished wake.
pub(crate) fn start_many(tasks: Vec<i64>) -> futures::future::BoxFuture<'static, ()> {
    Box::pin(async move {
        let state = state().await;
        let pending = Pending::enter(state);
        laravel::task::spawn(async move {
            let _pending = pending;
            let Ok(host) = laravel::resolve::<dyn Host>().await else {
                return;
            };
            let host: Arc<dyn Host> = host.into();
            for task in tasks {
                let key = format!("wake:{task}");
                let Ok(lock) = host.try_lock(SLUG, &key) else {
                    start(task).await;
                    continue;
                };
                if let Err(error) = admit_requested(&host, task, lock).await {
                    tracing::warn!(
                        task,
                        code = error.code,
                        "The task instance wake did not start"
                    );
                }
            }
        });
    })
}

/// Whether waking the Linux task instance `facts` takes `task_slots`: only a sleeping restricted one does.
fn takes_slot(facts: &InstanceFacts) -> bool {
    facts.restricted && !facts.production && facts.power != "awake"
}

/// Why the wake of `task`'s task instance, which asks for `slots`, must wait on Linux node `node` with `cap` `task_slots`;
/// `None` when it may claim them. Called in the transaction that claims them.
///
/// Wakes take a node's slots with published pull requests ahead of unpublished tasks, then in request order: while a
/// higher-priority or older wake waits for slots it can get, a later one waits behind it, even if it would fit. An
/// explicit `task:wake` without a waiting step comes last. A wake that needs more than `cap` can get none, so nothing
/// waits behind it. While the node is offline a wake that waits goes on waiting, instead of failing, also when the node
/// lost its `cap` meanwhile. Without a `cap` nothing else makes a wake wait.
async fn deferral(
    host: &dyn Host,
    task: i64,
    node: &NodeFacts,
    slots: TaskSlots,
) -> HostResult<Option<String>> {
    let TaskSlots { used, needed } = slots;
    let name = &node.name;
    let Some(cap) = node.task_slots else {
        let waits = !node.online
            && sleepers(host)
                .await?
                .iter()
                .any(|sleeper| sleeper.node == *name);
        return Ok(waits.then(|| {
            format!("Linux task node {name} is offline: the wake waits until it comes online.")
        }));
    };
    let whole = usize::from(cap);
    if needed > whole {
        return Ok(Some(format!(
            "Linux task node {name} has {cap} task slots and the wake needs {needed}: it waits until the node's task_slots are raised."
        )));
    }
    let mut waiting = sleepers(host).await?;
    waiting.retain(|sleeper| sleeper.node == *name);
    let first = slots.fit(cap) && waiting.is_empty();
    if !node.online && !first {
        return Ok(Some(format!(
            "Linux task node {name} is offline: the wake waits until it comes online with {needed} free task slots."
        )));
    }
    if !slots.fit(cap) {
        return Ok(Some(format!(
            "Linux task node {name} has {used} of its {cap} task slots taken and the wake needs {needed}."
        )));
    }
    let place = store::wake_place(task).await?;
    let ahead = waiting.iter().find(|sleeper| {
        sleeper.task != task
            && sleeper.needed <= whole
            && place.as_ref().is_none_or(|place| {
                (!sleeper.published, &sleeper.requested_at, sleeper.task)
                    < (!place.published, &place.requested_at, task)
            })
    });
    Ok(ahead.map(|sleeper| {
        let who = if place
            .as_ref()
            .is_some_and(|place| sleeper.published && !place.published)
        {
            "a published pull request wake"
        } else {
            "an older wake"
        };
        format!(
            "Linux task node {name} has {used} of its {cap} task slots taken and {who} waits for the free ones."
        )
    }))
}

/// Whose wake asks for slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asker {
    /// A waiting step's recorded request: a refusal records why it waits.
    Request,
    /// `task:wake`: a refusal records nothing.
    Caller,
}

/// Claims the `task_slots` a sleeping Linux task instance needs on its node before its wake, so waking parked tasks
/// cannot oversubscribe a node. It counts and claims in one transaction, as every other admission does, so no start,
/// transfer or other wake takes the same slots in between. The same transaction records why a requested wake waits.
async fn claim_linux_slot(
    state: &Arc<WakeState>,
    host: &dyn Host,
    task: i64,
    asker: Asker,
) -> HostResult<SlotAdmission> {
    let unslotted = || Hold::Unslotted(Unslotted::new(state, task));
    let Some(binding) = store::task_instance(task).await? else {
        return Ok(SlotAdmission::Ready(unslotted()));
    };
    let Some(instance) = binding.instance_id else {
        return Ok(SlotAdmission::Ready(unslotted()));
    };
    let Some(facts) = host.instance(instance).await? else {
        return Ok(SlotAdmission::Ready(unslotted()));
    };
    if binding.host.is_some() || facts.vm_template.is_some() {
        if binding.host.as_deref() != Some(facts.node.as_str()) || facts.vm_template.is_none() {
            return Err(unavailable());
        }
        // Mac slots are durable and claimed with the Operation in begin.
        return Ok(SlotAdmission::Ready(Hold::Mac));
    }
    if !takes_slot(&facts) {
        return Ok(SlotAdmission::Ready(unslotted()));
    }
    tasks::transaction(async {
        if asker == Asker::Request
            && let Some(holder) = owner_holder(task).await?
        {
            return Err(crate::owner::busy(holder));
        }
        let Some(node) = host.node(&facts.node).await? else {
            return Ok(SlotAdmission::Ready(unslotted()));
        };
        let slots = host.wake_task_slots(instance).await?;
        if let Some(message) = deferral(host, task, &node, slots).await? {
            tracing::info!(
                task,
                node = %facts.node,
                used = slots.used,
                needed = slots.needed,
                cap = node.task_slots,
                "Deferring task instance wake: {message}"
            );
            if asker == Asker::Request {
                let changed = store::defer_wake(
                    task,
                    orbit_extension::INSTANCE_TASK_CAPACITY_REACHED,
                    &message,
                    Utc::now(),
                )
                .await?;
                workflow::gate::note_wake_waiting(task).await?;
                if changed {
                    tasks::publish(tasks::UPDATED, task).await?;
                }
            }
            return Ok(SlotAdmission::Deferred(message));
        }
        if node.task_slots.is_none() {
            return Ok(SlotAdmission::Ready(unslotted()));
        }
        state
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(facts.node.clone())
            .or_default()
            .push(instance);
        Ok(SlotAdmission::Ready(Hold::Slots(WakeSlotGuard {
            state: Arc::clone(state),
            node: facts.node.clone(),
            instance_id: instance,
        })))
    })
    .await
}

/// Admits task `task`'s requested wake, counted in `pending` until its fast admission ends. A Linux wake goes through the
/// Linux queue, so older wakes on its node go first. A Mac wake that already runs
/// for the task holds its wake key until its node wake settles, which can take as long as the node's queue ahead of
/// it, such as a fleet `node.converge` whose hooks wait in [`settled_claims`]. That wake holds its own slot, so this
/// admission leaves the count before it waits for the key: [`settled_claims`] never waits behind a running wake.
async fn run(task: i64, pending: Pending) -> HostResult<()> {
    let host: Arc<dyn Host> = laravel::resolve::<dyn Host>()
        .await
        .map_err(|_| Refusal::new(500, "internal", "The Hub Host is unavailable."))?
        .into();
    if store::task_instance(task)
        .await?
        .is_none_or(|binding| binding.host.is_none())
    {
        crate::queue::wake_linux(&host).await;
        return Ok(());
    }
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
    // A wake that runs already resumes the waiting steps at its end. It clears its record and the request together, so
    // the request is read last: a wake that ends in between leaves none, and is not started again.
    if running(&**host, task).await?.is_some() || !store::wake_requested(task).await? {
        return Ok(());
    }
    // Recovery and capacity changes may reach an old queued completion before merge reconciliation.
    if crate::teardown::queued_parked_completion(&**host, task).await? {
        // Its end needs no wake, and so no slot.
        if stop_waiting(task).await? {
            crate::queue::wake_linux(host).await;
        }
        crate::merged::schedule(task).await;
        return Ok(());
    }
    // While its owner runs another task, the wake waits for that one and keeps no node's slots from others.
    if let Some(holder) = owner_holder(task).await? {
        return defer_requested(host, task, &crate::owner::busy(holder)).await;
    }
    let hold = match claim_linux_slot(&state().await, &**host, task, Asker::Request).await {
        Ok(SlotAdmission::Ready(hold)) => hold,
        Ok(SlotAdmission::Deferred(_)) => return Ok(()),
        Err(error) if error.code == crate::owner::BUSY => {
            return defer_requested(host, task, &error).await;
        }
        Err(error) => return Err(error),
    };
    match begin(host, task, lock, None, hold).await {
        // A rolled-back admission leaves the original wake request deferred.
        Err(error) if error.code == orbit_extension::INSTANCE_TASK_CAPACITY_REACHED => Ok(()),
        Err(error) if matches!(error.code, crate::owner::BUSY | INSTANCE_VM_LIMIT_REACHED) => {
            defer_requested(host, task, &error).await
        }
        result => result.map(drop),
    }
}

/// Record a refusal outside the rolled-back admission. A wake waiting for its owner may have
/// just given up its Linux reservation, so let other wakes and starts use the node immediately.
/// Re-checks the owner inside the transaction so a concurrent unbind or slot release is never
/// overwritten with a stale `tasks.owner_busy` wait.
async fn defer_requested(host: &Arc<dyn Host>, task: i64, reason: &Refusal) -> HostResult<()> {
    let retry = tasks::transaction(async {
        let reason = if reason.code == crate::owner::BUSY {
            let Some(holder) = owner_holder(task).await? else {
                return Ok(true);
            };
            crate::owner::busy(holder)
        } else {
            reason.clone()
        };
        let changed = store::defer_wake(task, reason.code, &reason.message, Utc::now()).await?;
        workflow::gate::note_wake_waiting(task).await?;
        if changed {
            tasks::publish(tasks::UPDATED, task).await?;
            if reason.code == crate::owner::BUSY {
                reopen(host).await?;
            }
        }
        Ok(false)
    })
    .await?;
    if retry {
        if store::task_instance(task)
            .await?
            .is_some_and(|binding| binding.host.is_some())
        {
            start(task).await;
        } else {
            crate::queue::wake_linux(host).await;
        }
    }
    Ok(())
}

/// The other task of `task`'s owner that keeps `task` from waking: an owner may hold one slot only. The safety wake of a
/// teardown runs whatever else the owner runs.
async fn owner_holder(task: i64) -> HostResult<Option<i64>> {
    if store::teardown(task).await?.is_some() {
        return Ok(None);
    }
    crate::owner::holder(&tasks::find(task).await?, crate::owner::Asks::Wake).await
}

/// The caller holds the task lock and verified the gate. Exclude wake admission until the cancellation commits.
pub(crate) async fn cancel_gate_wake(host: &Arc<dyn Host>, task: i64) -> HostResult<bool> {
    let _start = host.lock(SLUG, &start_key(task)).await?;
    if running(&**host, task).await?.is_some() || store::teardown(task).await?.is_some() {
        return Err(crate::park::busy());
    }
    if !store::wake_requested(task).await? {
        return Ok(false);
    }
    tasks::transaction(async {
        retire(host, task).await?;
        crate::retries::done(task, crate::retries::RetryKind::Wake).await?;
        if flagged(&tasks::find(task).await?) {
            store::clear(task, Utc::now()).await?;
        }
        workflow::gate::clear_wake(task).await?;
        workflow::changed(task).await?;
        Ok(true)
    })
    .await
}

/// Retires a queued wake request that is no longer needed because the task now only waits on its pull request
/// (for example after a clean base-branch push cleared an idle red-CI repair round). Caller holds the task lock.
/// Leaves a running wake or pending teardown to its owner.
pub(crate) async fn retire_if_idle(host: &Arc<dyn Host>, task: i64) -> HostResult<bool> {
    let _start = host.lock(SLUG, &start_key(task)).await?;
    if running(&**host, task).await?.is_some()
        || store::teardown(task).await?.is_some()
        || !store::wake_requested(task).await?
        || !workflow::waits_on_pull_request(task).await?
    {
        return Ok(false);
    }
    tasks::transaction(async {
        retire(host, task).await?;
        crate::retries::done(task, crate::retries::RetryKind::Wake).await?;
        workflow::changed(task).await?;
        Ok(true)
    })
    .await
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
/// inside the same transaction as the wake marker, before dispatch can begin. On either platform the task's owner must
/// hold no other slot ([`owner_holder`]).
async fn claim_wake_slot(host: &dyn Host, task: i64) -> HostResult<()> {
    if let Some(holder) = owner_holder(task).await? {
        return Err(crate::owner::busy(holder));
    }
    let Some(binding) = store::task_instance(task).await? else {
        return Ok(());
    };
    if let (Some(name), Some(instance)) = (binding.host, binding.instance_id) {
        let reason = match host.node(&name).await? {
            None => "is unavailable",
            Some(node) if !node.online => "is offline",
            Some(node) if store::claim_vm_slot(task, instance, &node).await? => return Ok(()),
            Some(_) => "has no free VM slot",
        };
        return Err(Refusal::conflict(
            INSTANCE_VM_LIMIT_REACHED,
            format!("The task instance's Mac host {name} {reason}."),
        ));
    }
    Ok(())
}

/// Starts task `task`'s `tasks.wake` Operation, holding `lock` until it ends. The transaction that records the Operation
/// (and a keyed request's `Idempotency-Key`) also records it as the task's running wake and, for `task:wake`, binds the
/// request to it; only then is the wake dispatched. A failure there rolls all of it back with nothing sent. A wake for
/// `request` wakes only the task instance it named. `hold` is what [`claim_linux_slot`] admitted the wake with, such as
/// the node's task slots; it is released once the node wake settles, or when nothing is dispatched.
/// Called with [`start_key`] held, after [`running`] found none.
async fn begin(
    host: &Arc<dyn Host>,
    task: i64,
    lock: HostLock,
    request: Option<Request>,
    hold: Hold,
) -> HostResult<Uuid> {
    let worker = Arc::clone(host);
    let admission = Arc::clone(host);
    // Runs in the transaction that records the Operation.
    let admit: AdmitOperation = Box::new(move |operation| {
        Box::pin(async move {
            if let Err(error) = claim_wake_slot(&*admission, task).await {
                // Explicit requests report the same capacity conflict on both platforms.
                if request.is_some() && error.code == INSTANCE_VM_LIMIT_REACHED {
                    let row = tasks::find(task).await?;
                    let next = if workflow::gate::step_available(&row).await?
                        && !store::wake_requested(task).await?
                    {
                        CapacityNext::StepOrWait
                    } else {
                        CapacityNext::Wait
                    };
                    return Err(refused_slots(&error.message, next));
                }
                return Err(error);
            }
            if store::set_wake_operation(task, Some(&operation.to_string())).await? {
                // The wake got its slots, so its node takes others again.
                tasks::publish(tasks::UPDATED, task).await?;
                reopen(&admission).await?;
            }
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
            Box::pin(async move { wake(&worker, task, request, hold).await }),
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
    /// Why the requested wake waits for capacity or its owner, and since when.
    pub waiting: Option<store::Waiting>,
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
/// named; if it was replaced since, nothing is sent and the Operation fails with `tasks.instance_unavailable`. `hold`
/// keeps the node's task slots until the node wake settles.
async fn wake(
    host: &Arc<dyn Host>,
    task: i64,
    request: Option<Request>,
    hold: Hold,
) -> HostResult<OperationOutput> {
    let mut completion_handled = false;
    let woken = wake_and_resume(host, task, request, hold, &mut completion_handled).await;
    if !completion_handled {
        crate::merged::after_hold(task).await?;
    }
    // Its owner's slot is free again. A wake the Mac refused at its VM limit stays requested and waits for new capacity
    // ([`refused`]), and one core sent back signalled the Linux queue, which looks at the owner's other wakes too.
    if let Err(error) = &woken
        && (error.code == INSTANCE_VM_LIMIT_REACHED
            || matches!(store::wake_requested(task).await, Ok(false)))
    {
        crate::owner::released(host, task).await;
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
    let hold = Hold::Unslotted(Unslotted::new(&state().await, task));
    wake(host, task, request, hold).await
}

async fn wake_and_resume(
    host: &Arc<dyn Host>,
    task: i64,
    request: Option<Request>,
    hold: Hold,
    completion_handled: &mut bool,
) -> HostResult<OperationOutput> {
    let binding = store::task_instance(task).await?;
    let instance = binding.as_ref().and_then(|binding| binding.instance_id);
    if request.is_some_and(|r| instance != Some(r.instance))
        || binding
            .as_ref()
            .is_some_and(|b| b.host.is_some() && !b.slot_held)
    {
        give_back(host, hold).await;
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
    if let Err(error) = &woken
        && error.code == orbit_extension::INSTANCE_TASK_CAPACITY_REACHED
    {
        *completion_handled = teardown;
        return send_back(host, task, request, hold, error).await;
    }
    if woken.is_err() || matches!(hold, Hold::Unslotted(_)) {
        // This task's own wake still runs as far as the queue sees, so it is never doubled.
        give_back(host, hold).await;
    } else {
        drop(hold);
    }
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
        let unneeded = unneeded_waiting_wake(task).await?;
        if !unneeded {
            // Apple refused the start. Keep automatic work (including a safety wake)
            // pending until a real capacity event. Do not signal this release as new capacity.
            refuse(task).await;
        }
        tasks::transaction(async {
            store::release_refused_slot(task, instance).await?;
            if unneeded
                || (request.is_some_and(|r| r.retry) && store::teardown(task).await?.is_none())
            {
                retire(host, task).await?;
            }
            if unneeded {
                crate::retries::done(task, crate::retries::RetryKind::Wake).await?;
            }
            clear_operation(host, task).await?;
            if !unneeded {
                // defer_wake only records a wait if an automatic step still needs the wake.
                store::defer_wake(task, error.code, &error.message, Utc::now()).await?;
                workflow::gate::note_wake_waiting(task).await?;
            }
            workflow::changed(task).await
        })
        .await?;
        *completion_handled = teardown;
        return Err(error.clone());
    }
    // A cancel or completion that ran meanwhile ended the request with the task.
    if !store::wake_requested(task).await? {
        tasks::transaction(async {
            match &woken {
                Ok(()) => {
                    let row = tasks::find(task).await?;
                    if tasks::status_of(&row)?.active()
                        && row.merged_at.is_none()
                        && store::teardown(task).await?.is_none()
                        && !flagged(&row)
                    {
                        workflow::gate::record_woken(task).await?;
                    } else {
                        workflow::gate::touch_in_tx(task).await?;
                    }
                }
                Err(_) => workflow::gate::note_wake_waiting(task).await?,
            }
            clear_operation(host, task).await
        })
        .await?;
        drop(lock);
        if let Err(error) = tasks::transaction(async { workflow::changed(task).await }).await {
            tracing::warn!(task, code = error.code, "Could not announce the wake's end");
        }
        return match woken {
            Ok(()) => output(),
            Err(error) => {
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
        if woken.is_ok() {
            workflow::gate::touch(task).await?;
        }
        let failed = woken.is_err();
        let resumed = teardown_resume(host, task, end, lock, woken, output).await;
        // A completion was either held for unknown work or handed the task lock. Only a cancel
        // overtaken by a merge or a failure to start the resumed end still needs the merge hook.
        *completion_handled =
            matches!(end, lifecycle::End::Complete) && (failed || resumed.is_ok());
        return resumed;
    }
    // A merged task that only waits resumes nothing: its end follows the wake.
    let row = tasks::find(task).await?;
    if row.merged_at.is_some() && tasks::status_of(&row)? == TaskStatus::WaitingForReview {
        tasks::transaction(async {
            if woken.is_ok() {
                workflow::gate::touch_in_tx(task).await?;
            }
            retire(host, task).await?;
            clear_operation(host, task).await?;
            workflow::changed(task).await
        })
        .await?;
        drop(lock);
        return match woken {
            Ok(()) => output(),
            Err(error) => {
                tracing::warn!(task, code = error.code, "Could not wake the task instance");
                Err(error)
            }
        };
    }
    // The node of a wake that failed, whose agent's return pulls its automatic retry forward.
    let offline_recovery = woken.is_err() && workflow::offline_recovery(&row).await?;
    // A wake that started for a red-CI repair round no longer holds anything if a rerun or clean base push already
    // returned the task to waiting on its published pull request.
    let unneeded_wake = woken.is_err() && !offline_recovery && unneeded_waiting_wake(task).await?;
    let node = match (&woken, instance) {
        (Err(_), Some(instance)) if !offline_recovery && !unneeded_wake => {
            host.instance(instance).await?.map(|facts| facts.node)
        }
        _ => None,
    };
    // Keep any suppressed failure silent from retiring the wake request until `workflow::resume` settles it.
    let recovery = if woken.is_ok() {
        Some(crate::deliveries::recovering(task).await)
    } else {
        None
    };
    tasks::transaction(async {
        retire(host, task).await?;
        clear_operation(host, task).await?;
        match &woken {
            Ok(()) => {
                if flagged(&row) {
                    store::clear(task, Utc::now()).await?;
                }
                crate::retries::done(task, crate::retries::RetryKind::Wake).await?;
                if tasks::status_of(&row)?.active() && row.merged_at.is_none() {
                    workflow::gate::record_woken(task).await?;
                } else {
                    workflow::gate::touch_in_tx(task).await?;
                }
            }
            Err(_) if offline_recovery => {
                workflow::gate::note_wake_waiting(task).await?;
            }
            Err(_) if unneeded_wake => {
                crate::retries::done(task, crate::retries::RetryKind::Wake).await?;
            }
            Err(error) => {
                workflow::gate::note_wake_waiting(task).await?;
                // A failed publication keeps its flag, so the next wake or start still retries it.
                let reason = if workflow::publication_retry(&row).await? {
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
        tracing::warn!(task, code = error.code, "Could not wake the task instance");
        return Err(error);
    }
    // A step that fails, such as a publication retry that fails again, still lets the waiting task park below.
    let resumed = workflow::resume(host, task).await;
    if let Err(error) =
        crate::retries::settle_turn_dispatch(task, crate::retries::DispatchAttempt::Final).await
    {
        tracing::warn!(
            task,
            code = error.code,
            "Could not settle turn dispatch retries after wake resumed"
        );
    }
    drop(recovery);
    if let Err(error) = tasks::transaction(crate::deliveries::observe(task)).await {
        tracing::warn!(
            task,
            code = error.code,
            "Could not observe task after wake resumed"
        );
    }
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

/// Lets go of what a Linux wake held without use, so the wakes and then the starts that waited for it are looked at.
async fn give_back(host: &Arc<dyn Host>, hold: Hold) {
    if !matches!(hold, Hold::Mac) {
        drop(hold);
        crate::queue::wake_linux(host).await;
    }
}

/// Whether `task`'s wake is no longer needed because it returned to waiting on its published pull request
/// (for example after a green CI rerun or clean base-branch push cleared an idle red-CI repair round).
async fn unneeded_waiting_wake(task: i64) -> HostResult<bool> {
    if store::teardown(task).await?.is_some() {
        return Ok(false);
    }
    let row = tasks::find(task).await?;
    Ok(row.merged_at.is_none()
        && tasks::status_of(&row)? == TaskStatus::WaitingForReview
        && !workflow::publication_retry(&row).await?
        && !workflow::offline_recovery(&row).await?
        && workflow::waits_on_pull_request(task).await?)
}

/// Ends a wake whose task instance fell asleep after the wake was admitted without slots, so core refused it with `error`
/// and sent nothing. The request goes back to the queue at its old place: from this transaction on it waits for slots as
/// any deferred wake, and the queue admits it in its turn. Only a request that `task:wake` made itself ends with it.
async fn send_back(
    host: &Arc<dyn Host>,
    task: i64,
    request: Option<Request>,
    hold: Hold,
    error: &Refusal,
) -> HostResult<OperationOutput> {
    let lock = host.lock(SLUG, &task.to_string()).await?;
    tasks::transaction(async {
        let unneeded = unneeded_waiting_wake(task).await?;
        if unneeded || (request.is_some_and(|r| r.retry) && store::teardown(task).await?.is_none())
        {
            retire(host, task).await?;
        }
        if unneeded {
            crate::retries::done(task, crate::retries::RetryKind::Wake).await?;
        }
        clear_operation(host, task).await?;
        if !unneeded {
            store::defer_wake(
                task,
                orbit_extension::INSTANCE_TASK_CAPACITY_REACHED,
                "The task instance fell asleep before its wake: the wake waits for its Linux task node's task slots.",
                Utc::now(),
            )
            .await?;
            workflow::gate::note_wake_waiting(task).await?;
        }
        workflow::changed(task).await
    })
    .await?;
    drop(lock);
    give_back(host, hold).await;
    Err(error.clone())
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
        retire(host, task).await?;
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
    if status.ended() && !(status == TaskStatus::Completed && binding.is_some()) {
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

/// What a caller can do after `task:wake` is refused for node capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CapacityNext {
    Wait,
    StepOrWait,
}

/// `task:wake` for a sleeping task instance that cannot have its slots now, because of `why`.
fn refused_slots(why: &str, next: CapacityNext) -> Refusal {
    let guidance = match next {
        CapacityNext::StepOrWait => {
            "Repeat the request when the node has capacity, or submit task:step now to record the step and queue the wake."
        }
        CapacityNext::Wait => "Repeat the request when the node has capacity.",
    };
    Refusal::conflict(
        orbit_extension::INSTANCE_TASK_CAPACITY_REACHED,
        format!("{why} {guidance}"),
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
        // takes its node's task slots, as Orbit's own wake does; a node that is full, or whose free slots an older wake
        // waits for, refuses the request and records nothing, and the slots go back if nothing is dispatched.
        let hold = match claim_linux_slot(&state().await, &*host, id, Asker::Caller).await? {
            SlotAdmission::Ready(hold) => hold,
            SlotAdmission::Deferred(why) => {
                let next = if workflow::gate::step_available(&task).await?
                    && !store::wake_requested(id).await?
                {
                    CapacityNext::StepOrWait
                } else {
                    CapacityNext::Wait
                };
                return Err(refused_slots(&why, next));
            }
        };
        let linux = !matches!(hold, Hold::Mac);
        let wake = host
            .try_lock(SLUG, &format!("wake:{id}"))
            .unwrap_or_else(|_| HostLock::new(()));
        match begin(&host, id, wake, Some(request), hold).await {
            Ok(operation) => operation,
            Err(error) => {
                if linux {
                    // Whoever found the slots taken meanwhile is asked again.
                    crate::queue::wake_linux(&host).await;
                }
                return Err(error);
            }
        }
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

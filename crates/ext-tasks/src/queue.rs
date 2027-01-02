//! The shared FIFO queue of macOS task starts (`task/start`, `task/slot-release`).
//!
//! Apple's Virtualization.framework runs at most two macOS VMs per host, so the Hub holds one slot per task
//! Instance per host (`max_concurrent_vms`, default `2`) and queues a start that finds none free. Queue entries
//! move to `task_instances` when they claim a slot. Existing copies retain their reservations.
//!
//! The Mac pool has one drain worker, parked on a [`Notify`]. Nothing polls and no timer runs: the worker
//! wakes only on a typed [`wake`] that comes after a change commits (a VM removed, a start refused or failed at once, a
//! cap raised, or the Hub starting). A wake that comes while a drain runs stores one permit, so the worker reads the
//! queue again once the drain ends.
//!
//! Linux has one signal, [`wake_linux`], for everything that waits for `task_slots`. It runs in two stages: one worker
//! admits the wakes that wait ([`crate::wake::drain_linux`]), then another drains the starts behind them ([`drain_linux`]).
//! A start's attempt can wait for its node, so the wakes have a worker of their own that never does.

use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use orbit_extension::{Host, HostResult, LinuxTaskNode, NodeFacts};
use orbit_proto::instance::INSTANCE_VM_LIMIT_REACHED;
use tokio::sync::{Notify, watch};

use crate::{SLUG, lifecycle, store, tasks};

/// One queue's wake permit, and how many wakes it has had and how many its worker has handled.
struct HostQueue {
    notify: Notify,
    requested: AtomicU64,
    handled: watch::Sender<u64>,
}

/// One worker per platform, shared by every host.
#[derive(Default)]
pub(crate) struct Queues {
    mac_capacity: AtomicU64,
    mac: Mutex<Option<Arc<HostQueue>>>,
    /// The Linux wakes, and the epoch of every Linux signal.
    linux: Mutex<Option<Arc<HostQueue>>>,
    linux_starts: Mutex<Option<Arc<HostQueue>>>,
    /// The tasks whose lock holder removes their copy now ([`removing`]).
    removals: watch::Sender<HashSet<i64>>,
}

impl Queues {
    fn running(slot: &Mutex<Option<Arc<HostQueue>>>) -> Option<Arc<HostQueue>> {
        slot.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn queue(slot: &Mutex<Option<Arc<HostQueue>>>) -> (Arc<HostQueue>, bool) {
        let mut slot = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(queue) = slot.as_ref() {
            return (Arc::clone(queue), false);
        }
        let queue = Arc::new(HostQueue {
            notify: Notify::new(),
            requested: AtomicU64::new(0),
            handled: watch::Sender::new(0),
        });
        *slot = Some(Arc::clone(&queue));
        (queue, true)
    }

    /// Signals the worker of `slot`, which `run` starts with its first signal.
    fn notify(
        slot: &Mutex<Option<Arc<HostQueue>>>,
        host: &Arc<dyn Host>,
        run: fn(Arc<dyn Host>, Arc<HostQueue>) -> BoxFuture<'static, ()>,
    ) {
        let (queue, created) = Self::queue(slot);
        queue.requested.fetch_add(1, Ordering::SeqCst);
        if created {
            laravel::task::spawn(run(Arc::clone(host), Arc::clone(&queue)));
        }
        queue.notify.notify_one();
    }

    /// Waits until the worker of `slot` has handled every signal sent so far.
    async fn drained(slot: &Mutex<Option<Arc<HostQueue>>>) {
        let Some(queue) = Self::running(slot) else {
            return;
        };
        let wanted = queue.requested.load(Ordering::SeqCst);
        let mut handled = queue.handled.subscribe();
        // The sender lives in the queue this call holds, so the channel never closes.
        let _ = handled.wait_for(|handled| *handled >= wanted).await;
    }
}

/// Sends the typed wake signal for the Mac FIFO. Call it only after the change that may free a slot has committed.
pub(crate) async fn wake(host: &Arc<dyn Host>) {
    notify_mac(host, MacWake::CapacityChanged).await;
}

pub(crate) async fn mac_epoch() -> u64 {
    laravel::resolve::<Queues>()
        .await
        .map_or(0, |queues| queues.mac_capacity.load(Ordering::SeqCst))
}

/// Redrain a missed wake without announcing new capacity to other in-flight attempts.
pub(crate) async fn redrain(host: &Arc<dyn Host>) {
    notify_mac(host, MacWake::Redrain).await;
}

enum MacWake {
    CapacityChanged,
    Redrain,
}

async fn notify_mac(host: &Arc<dyn Host>, reason: MacWake) {
    let Ok(queues) = laravel::resolve::<Queues>().await else {
        tracing::warn!("the task VM queues are not registered");
        return;
    };
    if matches!(reason, MacWake::CapacityChanged) {
        queues.mac_capacity.fetch_add(1, Ordering::SeqCst);
    }
    Queues::notify(&queues.mac, host, run);
}

/// Sends the typed signal that Linux wakes or starts may be admitted: the wakes that wait go first, then the queued
/// starts. It waits for neither. Call only after the change that may reopen Linux task capacity or readiness, or the wake
/// request, has committed.
pub(crate) async fn wake_linux(host: &Arc<dyn Host>) {
    let Ok(queues) = laravel::resolve::<Queues>().await else {
        tracing::warn!("the Linux task queue is not registered");
        return;
    };
    Queues::notify(&queues.linux, host, run_linux_wakes);
}

/// The current wake generation of the Linux FIFO queue, used to detect a wakeup that arrived while
/// a `task:start` refusal was recording its durable wait.
pub(crate) async fn linux_epoch() -> u64 {
    let Ok(queues) = laravel::resolve::<Queues>().await else {
        return 0;
    };
    Queues::running(&queues.linux).map_or(0, |queue| queue.requested.load(Ordering::SeqCst))
}

/// One task in [`Queues::removals`].
struct Removal {
    queues: Arc<Queues>,
    task: i64,
}

impl Drop for Removal {
    fn drop(&mut self) {
        self.queues.removals.send_modify(|tasks| {
            tasks.remove(&self.task);
        });
    }
}

/// Runs `work`, which holds `task`'s lock and removes its copy, which can take as long as the copy's node does. The
/// Linux start worker passes the task over meanwhile, also when it waits for the task already ([`removal_begins`]). The
/// end of `work` signals the queue, so a start that `work` left in the queue is looked at again.
pub(crate) async fn removing<T>(
    host: &Arc<dyn Host>,
    task: i64,
    work: impl Future<Output = T> + Send,
) -> T {
    let Ok(queues) = laravel::resolve::<Queues>().await else {
        return work.await;
    };
    let queues: Arc<Queues> = queues.into();
    queues.removals.send_modify(|tasks| {
        tasks.insert(task);
    });
    let removal = Removal { queues, task };
    let done = work.await;
    drop(removal);
    wake_linux(host).await;
    done
}

/// Waits until `task`'s lock holder removes its copy ([`removing`]), at once if it does now. Never ends otherwise.
pub(crate) async fn removal_begins(task: i64) {
    if let Ok(queues) = laravel::resolve::<Queues>().await {
        let mut removals = queues.removals.subscribe();
        if removals
            .wait_for(|tasks| tasks.contains(&task))
            .await
            .is_ok()
        {
            return;
        }
    }
    std::future::pending::<()>().await;
}

/// Waits until every Linux signal sent so far has had the waiting wakes admitted or deferred again.
pub(crate) async fn linux_wakes_settled() {
    if let Ok(queues) = laravel::resolve::<Queues>().await {
        Queues::drained(&queues.linux).await;
    }
}

/// Waits until every wake sent so far (the Mac FIFO and the Linux FIFO queue) has been
/// drained. Tests use it to know a drain ended.
pub(crate) async fn settled() {
    let Ok(queues) = laravel::resolve::<Queues>().await else {
        return;
    };
    Queues::drained(&queues.mac).await;
    // The first stage signals the second before it counts a signal as handled.
    Queues::drained(&queues.linux).await;
    Queues::drained(&queues.linux_starts).await;
}

/// Wakes the Mac FIFO and the Linux FIFO queue if any start is queued or any requested wake waits: the Hub just
/// started, so a wake it lost still runs.
pub(crate) async fn wake_queued(host: &Arc<dyn Host>) -> HostResult<()> {
    let wakes = store::requested_wakes().await?;
    if store::has_mac_queued_starts().await? || wakes.iter().any(|&(_, mac)| mac) {
        wake(host).await;
    }
    if store::has_linux_queued_starts().await? || wakes.iter().any(|&(_, mac)| !mac) {
        wake_linux(host).await;
    }
    Ok(())
}

/// The Mac worker. Boxed: a drain starts provisioning that wakes queues again, so the future types would recurse.
fn run(host: Arc<dyn Host>, queue: Arc<HostQueue>) -> BoxFuture<'static, ()> {
    Box::pin(async move {
        loop {
            queue.notify.notified().await;
            let wanted = queue.requested.load(Ordering::SeqCst);
            if let Err(error) = drain(&host).await {
                tracing::warn!(code = error.code, "a task VM queue did not drain");
            }
            queue
                .handled
                .send_modify(|handled| *handled = (*handled).max(wanted));
        }
    })
}

/// Claim the oldest compatible start, skipping templates with no free host.
pub(crate) async fn take_next(
    nodes: &[NodeFacts],
    tried: &[i64],
    now: DateTime<Utc>,
) -> HostResult<Option<i64>> {
    for (task, queued, runner) in store::mac_waiters().await? {
        if tried.contains(&task) {
            continue;
        }
        let row = tasks::find(task).await?;
        if !lifecycle::ready_to_queue(&row).await? {
            continue;
        }
        if let Some(runner) = runner {
            // A template refresh requested earlier goes first on its Mac.
            let excluded = store::refreshes_ahead(&runner, nodes, &queued).await?;
            let Some(host) = store::select_mac_task_placement(&runner, nodes, &excluded).await?
            else {
                continue;
            };
            store::reserve_queued(task).await?;
            store::take_slot(task, host, now).await?;
        }
        return Ok(Some(task));
    }
    Ok(None)
}

/// Records what each start still queued waits for, after a pass found none to claim: the Mac pool may have changed it,
/// such as a template that stopped running. FIFO places and waiting times stay. Answers the starts whose message changed.
pub(crate) async fn reword_waits(nodes: &[NodeFacts]) -> HostResult<Vec<i64>> {
    let mut changed = Vec::new();
    for (task, queued, runner) in store::mac_waiters().await? {
        let Some(runner) = runner else {
            continue;
        };
        let position = store::queued_ahead(INSTANCE_VM_LIMIT_REACHED, &queued, task).await? + 1;
        if store::reword_queued_wait(task, &runner.queued_wait(nodes, position)).await? {
            changed.push(task);
        }
    }
    Ok(changed)
}

/// Starts compatible queued tasks, oldest first, while a slot is free. Each start is tried once per drain: one the host
/// refuses at once (`instance.vm_limit_reached`) goes back to its place and waits for the next wake.
async fn drain(host: &Arc<dyn Host>) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    crate::wake::drain_mac(host).await?;
    crate::owner::resume_beside(host, crate::wake::Platform::Mac).await?;
    let mut tried = Vec::new();
    loop {
        let next = tasks::transaction(async {
            let nodes = host.mac_task_nodes().await?;
            let next = take_next(&nodes, &tried, Utc::now()).await?;
            if next.is_none() {
                for task in reword_waits(&nodes).await? {
                    tasks::publish(tasks::UPDATED, task).await?;
                }
            }
            Ok(next)
        })
        .await?;
        let Some(task) = next else {
            return Ok(());
        };
        tried.push(task);
        if let Err(error) = lifecycle::start_queued(host, task).await {
            // The start did not begin, so its slot goes back; it keeps its place until the next wake.
            tasks::transaction(async { Ok(store::give_back_slot(task).await?) }).await?;
            return Err(error);
        }
    }
}

/// The first Linux stage: admits the wakes that wait, then hands the signal to the starts.
fn run_linux_wakes(host: Arc<dyn Host>, queue: Arc<HostQueue>) -> BoxFuture<'static, ()> {
    Box::pin(async move {
        loop {
            queue.notify.notified().await;
            let wanted = queue.requested.load(Ordering::SeqCst);
            if let Err(error) = crate::wake::drain_linux(&host).await {
                tracing::warn!(code = error.code, "the Linux task wakes did not drain");
            }
            if let Ok(queues) = laravel::resolve::<Queues>().await {
                Queues::notify(&queues.linux_starts, &host, run_linux_starts);
            }
            queue
                .handled
                .send_modify(|handled| *handled = (*handled).max(wanted));
        }
    })
}

/// The single Linux FIFO start worker. Event-driven on [`Notify`] with zero timers or polling.
fn run_linux_starts(host: Arc<dyn Host>, queue: Arc<HostQueue>) -> BoxFuture<'static, ()> {
    Box::pin(async move {
        loop {
            queue.notify.notified().await;
            let wanted = queue.requested.load(Ordering::SeqCst);
            if let Err(error) = drain_linux(&host).await {
                tracing::warn!(code = error.code, "the Linux task queue did not drain");
            }
            queue
                .handled
                .send_modify(|handled| *handled = (*handled).max(wanted));
        }
    })
}

/// Whether `node` is an eligible Linux `app-dev` task node under core's `any_opted_in` rule:
/// once any Linux `app-dev` node sets `task_instances = Some(true)`, only those nodes are
/// eligible; otherwise (unconfigured legacy fleet) any Linux `app-dev` node with
/// `task_instances != Some(false)` is eligible.
pub(crate) fn is_eligible_linux_task_node(nodes: &[LinuxTaskNode], node: &str) -> bool {
    let any_opted_in = nodes.iter().any(|n| n.task_instances == Some(true));
    nodes.iter().any(|n| {
        n.name == node
            && if any_opted_in {
                n.task_instances == Some(true)
            } else {
                n.task_instances != Some(false)
            }
    })
}

/// Admits the wakes that wait, then drains nested fleets before other Linux starts, FIFO within each group, without
/// head-of-line blocking: each task's core admission completes before the next task is checked,
/// while a task that still waits keeps its original `queued_at` and lets later tasks for other
/// Projects or eligible nodes proceed in the same pass.
///
/// Core decides for each start in turn, with a read-only check that starts no Operation while the start must wait. No
/// fleet-wide shortcut comes first: which nodes take a copy depends on the Project, so it could pass over an older start
/// and let a younger one take its slot. A slot can also get free after an older start was passed over in this pass. So
/// before a start goes, the older ones that waited are asked again, and one that need not wait any more goes first.
///
/// A start whose task is held by someone who removes its copy is passed over: that can take as long as a node does
/// ([`removing`]). A start behind any other holder is waited for, so it keeps its place.
pub(crate) async fn drain_linux(host: &Arc<dyn Host>) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    // A wake may have come to wait since the first stage looked, while an earlier pass was still at its starts.
    crate::wake::drain_linux(host).await?;
    crate::owner::resume_beside(host, crate::wake::Platform::Linux).await?;
    let mut waited = Vec::new();
    for task in store::linux_queued_starts().await? {
        if waits(host, task).await {
            waited.push(task);
            continue;
        }
        for older in std::mem::take(&mut waited) {
            if waits(host, older).await || start_linux(host, older).await {
                waited.push(older);
            }
        }
        // It checks again under its lock: an older start may have taken the slot.
        if start_linux(host, task).await {
            waited.push(task);
        }
    }
    Ok(())
}

/// [`lifecycle::linux_start_waits`]; a check that fails leaves the decision to the start's own attempt.
async fn waits(host: &Arc<dyn Host>, task: i64) -> bool {
    lifecycle::linux_start_waits(host, task)
        .await
        .unwrap_or(false)
}

/// Starts queued `task`. Answers whether it still waits.
async fn start_linux(host: &Arc<dyn Host>, task: i64) -> bool {
    lifecycle::start_linux_queued(host, task)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(
                task,
                code = error.code,
                "a queued Linux task start did not resume"
            );
            false
        })
}

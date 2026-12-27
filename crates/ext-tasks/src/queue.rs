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

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use orbit_extension::{Host, HostResult, LinuxTaskNode, NodeFacts};
use tokio::sync::{Notify, watch};

use crate::{SLUG, failover, lifecycle, store, tasks};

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
    linux: Mutex<Option<Arc<HostQueue>>>,
}

impl Queues {
    fn linux_slot(&self) -> std::sync::MutexGuard<'_, Option<Arc<HostQueue>>> {
        self.linux
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    let (queue, created) = Queues::queue(&queues.mac);
    queue.requested.fetch_add(1, Ordering::SeqCst);
    if created {
        laravel::task::spawn(run(Arc::clone(host), Arc::clone(&queue)));
    }
    queue.notify.notify_one();
}

/// Sends the typed wake signal for the Linux FIFO task queue. Call only after the change that may
/// reopen Linux task capacity or readiness has committed.
pub(crate) async fn wake_linux(host: &Arc<dyn Host>) {
    let Ok(queues) = laravel::resolve::<Queues>().await else {
        tracing::warn!("the Linux task queue is not registered");
        return;
    };
    let (queue, created) = Queues::queue(&queues.linux);
    queue.requested.fetch_add(1, Ordering::SeqCst);
    if created {
        laravel::task::spawn(run_linux(Arc::clone(host), Arc::clone(&queue)));
    }
    queue.notify.notify_one();
}

/// The current wake generation of the Linux FIFO queue, used to detect a wakeup that arrived while
/// a `task:start` refusal was recording its durable wait.
pub(crate) async fn linux_epoch() -> u64 {
    let Ok(queues) = laravel::resolve::<Queues>().await else {
        return 0;
    };
    queues
        .linux_slot()
        .as_ref()
        .map_or(0, |queue| queue.requested.load(Ordering::SeqCst))
}

/// Waits until every wake sent so far (the Mac FIFO and the Linux FIFO queue) has been
/// drained. Tests use it to know a drain ended.
pub(crate) async fn settled() {
    let Ok(queues) = laravel::resolve::<Queues>().await else {
        return;
    };
    let mac = queues
        .mac
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let linux = queues.linux_slot().clone();
    for queue in [mac, linux].into_iter().flatten() {
        let wanted = queue.requested.load(Ordering::SeqCst);
        let mut handled = queue.handled.subscribe();
        // The sender lives in the queue this call holds, so the channel never closes.
        let _ = handled.wait_for(|handled| *handled >= wanted).await;
    }
}

/// Wakes the Mac FIFO and the Linux FIFO queue if any start is queued: the Hub just
/// started, so a wake it lost still runs.
pub(crate) async fn wake_queued(host: &Arc<dyn Host>) -> HostResult<()> {
    if store::has_mac_queued_starts().await?
        || store::requested_wakes().await?.iter().any(|&(_, mac)| mac)
    {
        wake(host).await;
    }
    if store::has_linux_queued_starts().await? {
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

/// Starts compatible queued tasks, oldest first, while a slot is free. Each start is tried once per drain: one the host
/// refuses at once (`instance.vm_limit_reached`) goes back to its place and waits for the next wake.
async fn drain(host: &Arc<dyn Host>) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    crate::wake::drain_mac(host).await?;
    let mut tried = Vec::new();
    loop {
        let next = tasks::transaction(async {
            take_next(&host.mac_task_nodes().await?, &tried, Utc::now()).await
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

/// The single Linux FIFO drain worker. Event-driven on [`Notify`] with zero timers or polling.
fn run_linux(host: Arc<dyn Host>, queue: Arc<HostQueue>) -> BoxFuture<'static, ()> {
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

/// Whether any eligible online Linux `app-dev` node currently has a free task slot, accounting for
/// both SQLite-counted awake/waking task Instances (`occupied_slots`) and in-flight wake
/// reservations not yet recorded in SQLite `operations`.
pub(crate) async fn has_free_linux_task_slot(host: &dyn Host) -> HostResult<bool> {
    let nodes = host.linux_task_nodes().await?;
    let any_opted_in = nodes.iter().any(|n| n.task_instances == Some(true));
    for node in nodes {
        if !node.online {
            continue;
        }
        let cap = if any_opted_in {
            if node.task_instances != Some(true) {
                continue;
            }
            let Some(cap) = node.task_slots.filter(|&slots| slots >= 1) else {
                continue;
            };
            cap
        } else {
            if node.task_instances == Some(false) {
                continue;
            }
            match node.task_slots {
                None => return Ok(true),
                Some(0) => continue,
                Some(cap) => cap,
            }
        };
        let unrecorded = crate::wake::unrecorded_in_flight_on(host, &node.name).await?;
        if node.occupied_slots.saturating_add(unrecorded) < usize::from(cap) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Drains waiting Linux task starts in strict `(queued_at ASC, task_id ASC)` FIFO order without
/// head-of-line blocking: each task's core admission completes before the next task is checked,
/// while a task that still waits keeps its original `queued_at` and lets later tasks for other
/// Projects or eligible nodes proceed in the same pass.
async fn drain_linux(host: &Arc<dyn Host>) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    let queued = store::linux_queued_starts().await?;
    if queued.is_empty() {
        return Ok(());
    }
    // Avoid creating doomed `tasks.provision` Operations when every eligible Linux task node is
    // already at or above `task_slots` (including in-flight wakes).
    let mut free = true;
    for task in queued {
        free = free && has_free_linux_task_slot(&**host).await?;
        // A start that left a node waits for the others only. Losing the last of them ends it, whatever the slots say. Its
        // own read-only check decides that. It counts wakes as `free` does, so it admits nothing on a full node.
        if !free && failover::excluded_node(task).await?.is_none() {
            continue;
        }
        if let Err(error) = lifecycle::start_linux_queued(host, task).await {
            tracing::warn!(
                task,
                code = error.code,
                "a queued Linux task start did not resume"
            );
        }
    }
    Ok(())
}

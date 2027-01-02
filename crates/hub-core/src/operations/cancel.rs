//! Coordinates cancellation with the runner. A job keeps its holds until it and its cleanup have settled.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use orbit_proto::{ActionResult, Order, rpc};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::time::Instant;
use uuid::Uuid;

use super::{JobError, STEPS};
use crate::AppState;
use crate::bus_orders::{self, Stopped};
use crate::db::order_transports::Open;
use crate::presence::Transport;

tokio::task_local! {
    static SETTLING: ();
}

/// Readback and recovery must finish even when the caller tries to cancel during them.
pub async fn settling<T>(future: impl Future<Output = T>) -> T {
    SETTLING.scope((), future).await
}

/// Whether the current task runs inside [`settling`].
fn is_settling() -> bool {
    SETTLING.try_with(|()| ()).is_ok()
}

#[derive(Default)]
pub struct Runs(Mutex<HashMap<Uuid, Arc<Run>>>);

#[derive(Default)]
pub(super) struct Run {
    requested: watch::Sender<bool>,
    stopped: AtomicBool,
}

impl Runs {
    pub(super) fn register(self: &Arc<Self>, id: Uuid) -> Guard {
        let run = Arc::new(Run::default());
        self.0
            .lock()
            .expect("operation runs")
            .insert(id, Arc::clone(&run));
        Guard {
            runs: Arc::clone(self),
            id,
            run,
        }
    }

    /// Signals the registered runner and returns as soon as the request is recorded in memory.
    pub fn request(&self, id: Uuid) -> bool {
        let runs = self.0.lock().expect("operation runs");
        let Some(run) = runs.get(&id) else {
            return false;
        };
        run.requested.send_replace(true);
        true
    }

    /// Wait for the runner to finish its post-commit hooks, which can outlive its locks.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub async fn wait_for_exit(&self, id: Uuid) {
        let receiver = self
            .0
            .lock()
            .expect("operation runs")
            .get(&id)
            .map(|run| run.requested.subscribe());
        if let Some(mut receiver) = receiver {
            // Only channel closure signals exit. A cancellation request can arrive earlier.
            while receiver.changed().await.is_ok() {}
        }
    }
}

pub(super) struct Guard {
    runs: Arc<Runs>,
    id: Uuid,
    pub run: Arc<Run>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.runs.0.lock().expect("operation runs").remove(&self.id);
    }
}

pub(super) fn stopped() -> bool {
    STEPS
        .try_with(|s| s.run.stopped.load(Ordering::Acquire))
        .unwrap_or(false)
}

async fn requested(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|requested| *requested).await;
}

/// A wait that makes no changes can stop as soon as cancellation is requested. Inside [`settling`] it runs to its
/// end: the readback or recovery it belongs to must finish.
pub async fn wait<T>(future: impl Future<Output = Result<T, JobError>>) -> Result<T, JobError> {
    let Ok(run) = STEPS.try_with(|s| Arc::clone(&s.run)) else {
        return future.await;
    };
    if is_settling() {
        return future.await;
    }
    tokio::select! {
        biased;
        () = requested(run.requested.subscribe()) => {
            run.stopped.store(true, Ordering::Release);
            Err(rpc::cancelled())
        }
        result = future => result,
    }
}

/// Whether somebody asked to cancel the job and nothing heeded it yet. Inside [`settling`] nothing does.
pub(super) fn pending() -> bool {
    !is_settling()
        && STEPS
            .try_with(|s| *s.run.requested.borrow() && !s.run.stopped.load(Ordering::Acquire))
            .unwrap_or(false)
}

/// Takes a cancellation to the orders `open` that the job sent before the Hub restarted, each over the transport it is pinned to,
/// before the job sends anything. The job only counts as cancelled once their nodes said that none of them runs. When one
/// ended otherwise, or the agent has to settle it, the job goes on: it sends the order again and gets that result. So does one
/// with an order on NATS, which takes the cancellation when the job sends it again.
///
/// # Errors
/// `operation.cancelled`, or that a node could not be asked: then its action may still run, and the job is not cancelled.
pub(super) async fn stop_open(state: &AppState, open: &[Open]) -> Result<(), JobError> {
    let stops = open.iter().map(async |order| {
        let node = &order.node;
        if order.transport == Transport::Nats {
            return Ok(Stopped::Interrupted);
        }
        crate::bus_link::shows_up(state, node).await;
        if !state.presence.is_online(node) {
            return Err(super::offline(node));
        }
        let call = rpc::CancelOrder {
            id: order.id.clone(),
            kind: order.kind.clone(),
        };
        // As long as the job would wait for the order.
        let left = order.until.saturating_sub(chrono::Utc::now().timestamp());
        let left = Duration::from_secs(u64::try_from(left).unwrap_or_default());
        let give_up = Instant::now() + left.max(crate::bus::NO_RESPONDERS_RETRY_BUDGET);
        bus_orders::stop(&state.bus_link, node, &call, CANCEL_CALL, give_up)
            .await
            .map_err(|why| JobError::coded("operation.timed_out", why))
    });
    let mut cancelled = true;
    for stopped in futures::future::join_all(stops).await {
        cancelled &= stopped? == Stopped::Cancelled;
    }
    if !cancelled {
        return Ok(());
    }
    let _ = STEPS.try_with(|s| s.run.stopped.store(true, Ordering::Release));
    Err(rpc::cancelled())
}

/// Outcome of sending an order with cancellation coordination, distinguishing an Orbit Agent-proven
/// pre-start fence (`CancelOrderReply::Fenced`) from a delivered receipt.
#[derive(Debug, Clone)]
pub enum OrderReceiptOutcome {
    /// The Orbit Agent executed or recalled the order and returned this authoritative receipt.
    Receipt(ActionResult),
    /// Cancellation was requested before the order started and the Orbit Agent replied
    /// `CancelOrderReply::Fenced`, proving no worker was created and journaling a permanent fence
    /// against future delivery.
    FencedPreStart,
}

/// An order ready for the transport it is pinned to. Nothing sends it, or its cancellation, over the other one.
#[derive(Debug)]
pub(super) enum Dispatch<'a> {
    /// Sealed to `recipient`, the node's public seal key, for the token that `open` holds until it ended.
    Nats {
        recipient: String,
        order: Order,
        open: crate::node_wire::Held,
    },
    Bus(bus_orders::Ready<'a>),
}

impl Dispatch<'_> {
    fn cancellation(&self) -> rpc::CancelOrder {
        let (id, kind) = match self {
            Self::Nats { order, .. } => (&order.id, &order.kind),
            Self::Bus(bus_orders::Ready { order, .. }) => (&order.id, &order.kind),
        };
        rpc::CancelOrder {
            id: id.clone(),
            kind: kind.clone(),
        }
    }

    async fn send(
        &self,
        state: &AppState,
        node: &str,
        timeout: Duration,
        resend: &AsyncMutex<()>,
    ) -> Result<ActionResult, JobError> {
        match self {
            Self::Nats { order, open, .. } => {
                let sent = state.bus.send(node, &open.token, order, timeout).await;
                super::own_result(node, &open.token, sent)
            }
            Self::Bus(ready) => {
                let sent = bus_orders::send(&state.bus_link, node, ready, timeout, resend).await;
                super::own_result(node, &ready.order.node, sent)
            }
        }
    }
}

/// How long one try to cancel an order may take.
const CANCEL_CALL: Duration = Duration::from_secs(5);

/// The job that runs here, while a cancellation of it goes to the order that it sends.
fn cancellable() -> Option<Arc<Run>> {
    let run = STEPS.try_with(|s| Arc::clone(&s.run)).ok()?;
    // Let the job's existing failure path finish its cleanup after it observes cancellation.
    (!is_settling() && !run.stopped.load(Ordering::Acquire)).then_some(run)
}

/// The outcome of an order that ended with `receipt` before it was to be sent again. Nobody is asked to cancel it.
pub(super) fn answered(receipt: ActionResult) -> OrderReceiptOutcome {
    match cancellable() {
        Some(run) => settled(&run, receipt),
        None => OrderReceiptOutcome::Receipt(receipt),
    }
}

pub(super) async fn send_outcome(
    state: &AppState,
    node: &str,
    order: &Dispatch<'_>,
    timeout: Duration,
    cancel_retry_budget: Duration,
) -> Result<OrderReceiptOutcome, JobError> {
    let deadline = Instant::now() + timeout;
    let resend = AsyncMutex::new(());
    let send = order.send(state, node, timeout, &resend);
    let Some(run) = cancellable() else {
        return send.await.map(OrderReceiptOutcome::Receipt);
    };
    tokio::pin!(send);
    let result = tokio::select! {
        biased;
        () = requested(run.requested.subscribe()) => {
            let call = order.cancellation();
            let reply = match order {
                Dispatch::Nats { recipient, open, .. } => {
                    let calls = state.bus.call_retrying(node, &open.token, recipient, &call, CANCEL_CALL, cancel_retry_budget);
                    calls.await
                }
                // The Hub itself sends the order again when it lost the answer, so it may not give the cancellation up first:
                // the node would start what was cancelled. An answer to the call that is still open counts meanwhile.
                Dispatch::Bus(_) => {
                    let cancel = async {
                        let _held = resend.lock().await;
                        let left = deadline.saturating_duration_since(Instant::now());
                        bus_orders::cancel(&state.bus_link, node, &call, CANCEL_CALL, left).await
                    };
                    tokio::select! {
                        biased;
                        reply = cancel => reply,
                        result = &mut send => return Ok(settled(&run, result?)),
                    }
                }
            };
            match reply {
                Ok(rpc::CancelOrderReply::Fenced) => {
                    run.stopped.store(true, Ordering::Release);
                    return Ok(OrderReceiptOutcome::FencedPreStart);
                }
                Ok(rpc::CancelOrderReply::Signaled | rpc::CancelOrderReply::Finished | rpc::CancelOrderReply::Recovering) => {}
                Err(error) => {
                    tracing::warn!(order = %call.id, error = %orbit_redact::redact_credentials(&error), "could not signal order cancellation");
                }
            }
            // A signal can arrive during an atomic action. Always use its actual receipt.
            send.await?
        }
        result = &mut send => result?,
    };
    Ok(settled(&run, result))
}

/// The receipt of an order, which may say that the job was cancelled.
fn settled(run: &Run, result: ActionResult) -> OrderReceiptOutcome {
    if result.error_code.as_deref() == Some(rpc::CANCELLED) {
        run.stopped.store(true, Ordering::Release);
    }
    OrderReceiptOutcome::Receipt(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::Steps;

    /// Runs `work` as a job whose cancellation was already requested.
    async fn cancelled_job<T>(work: impl Future<Output = T>) -> T {
        let run = Arc::new(Run::default());
        run.requested.send_replace(true);
        STEPS
            .scope(
                Steps {
                    operation: Uuid::new_v4(),
                    sent: Mutex::default(),
                    run,
                },
                work,
            )
            .await
    }

    #[tokio::test]
    async fn a_wait_stops_at_a_cancel_request() {
        let result = cancelled_job(wait(async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok::<_, JobError>("finished")
        }))
        .await;
        assert_eq!(result.unwrap_err().code(), rpc::CANCELLED);
    }

    #[tokio::test]
    async fn a_wait_inside_settling_runs_to_its_end() {
        let (result, stopped) = cancelled_job(async {
            let result = settling(wait(async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok::<_, JobError>("finished")
            }))
            .await;
            (result, stopped())
        })
        .await;
        assert_eq!(result.unwrap(), "finished");
        assert!(!stopped, "a settling wait must not mark the job stopped");
    }
}

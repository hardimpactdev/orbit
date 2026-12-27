//! Coordinates cancellation with the runner. A job keeps its holds until it and its cleanup have settled.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use orbit_proto::{ActionResult, Order, rpc};
use tokio::sync::watch;
use uuid::Uuid;

use super::{JobError, STEPS};
use crate::bus::Bus;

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

pub(super) async fn send_outcome(
    bus: &Bus,
    node: &str,
    recipient: &str,
    order: &Order,
    timeout: Duration,
    cancel_retry_budget: Duration,
) -> Result<OrderReceiptOutcome, JobError> {
    let send = bus.send(node, order, timeout);
    let Ok(run) = STEPS.try_with(|s| Arc::clone(&s.run)) else {
        return send.await.map(OrderReceiptOutcome::Receipt);
    };
    // Let the job's existing failure path finish its cleanup after it observes cancellation.
    if is_settling() || run.stopped.load(Ordering::Acquire) {
        return send.await.map(OrderReceiptOutcome::Receipt);
    }
    tokio::pin!(send);
    let result = tokio::select! {
        biased;
        () = requested(run.requested.subscribe()) => {
            let call = rpc::CancelOrder { id: order.id.clone(), kind: order.kind.clone() };
            match bus.call_retrying(node, recipient, &call, Duration::from_secs(5), cancel_retry_budget).await {
                Ok(rpc::CancelOrderReply::Fenced) => {
                    run.stopped.store(true, Ordering::Release);
                    return Ok(OrderReceiptOutcome::FencedPreStart);
                }
                Ok(rpc::CancelOrderReply::Signaled | rpc::CancelOrderReply::Finished | rpc::CancelOrderReply::Recovering) => {}
                Err(error) => {
                    tracing::warn!(order = %order.id, error = %orbit_redact::redact_credentials(&error), "could not signal order cancellation");
                }
            }
            // A signal can arrive during an atomic action. Always use its actual receipt.
            send.await?
        }
        result = &mut send => result?,
    };
    if result.error_code.as_deref() == Some(rpc::CANCELLED) {
        run.stopped.store(true, Ordering::Release);
    }
    Ok(OrderReceiptOutcome::Receipt(result))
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

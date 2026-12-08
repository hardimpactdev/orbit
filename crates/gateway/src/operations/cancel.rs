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
pub(super) async fn settling<T>(future: impl Future<Output = T>) -> T {
    SETTLING.scope((), future).await
}

#[derive(Default)]
pub(crate) struct Runs(Mutex<HashMap<Uuid, Arc<Run>>>);

#[derive(Default)]
pub(super) struct Run {
    requested: watch::Sender<bool>,
    done: watch::Sender<bool>,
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

    pub(crate) async fn request(&self, id: Uuid) -> bool {
        let run = self.0.lock().expect("operation runs").get(&id).cloned();
        let Some(run) = run else { return false };
        let mut done = run.done.subscribe();
        run.requested.send_replace(true);
        let _ = done.wait_for(|done| *done).await;
        true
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
        self.run.done.send_replace(true);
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

/// A wait that makes no changes can stop as soon as cancellation is requested.
pub(super) async fn wait<T>(
    future: impl Future<Output = Result<T, JobError>>,
) -> Result<T, JobError> {
    let Ok(run) = STEPS.try_with(|s| Arc::clone(&s.run)) else {
        return future.await;
    };
    tokio::select! {
        biased;
        () = requested(run.requested.subscribe()) => {
            run.stopped.store(true, Ordering::Release);
            Err(rpc::cancelled())
        }
        result = future => result,
    }
}

pub(super) async fn send(
    bus: &Bus,
    node: &str,
    recipient: &str,
    order: &Order,
    timeout: Duration,
) -> Result<ActionResult, JobError> {
    let send = bus.send(node, order, timeout);
    let Ok(run) = STEPS.try_with(|s| Arc::clone(&s.run)) else {
        return Ok(send.await?);
    };
    // Let the job's existing failure path finish its cleanup after it observes cancellation.
    if SETTLING.try_with(|()| ()).is_ok() || run.stopped.load(Ordering::Acquire) {
        return Ok(send.await?);
    }
    tokio::pin!(send);
    let result = tokio::select! {
        biased;
        () = requested(run.requested.subscribe()) => {
            let call = rpc::CancelOrder { id: order.id.clone(), kind: order.kind.clone() };
            match bus.call(node, recipient, &call, Duration::from_secs(5)).await {
                Ok(rpc::CancelOrderReply::Fenced) => {
                    run.stopped.store(true, Ordering::Release);
                    return Err(rpc::cancelled());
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
    Ok(result)
}

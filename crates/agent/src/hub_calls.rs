//! What the Hub asks this node over the message bus besides its orders, the same on Linux and macOS.
//!
//! A call on `node.<node>.rpc` is one [`rpc::Request`]. The platform's [`rpc::Handler`] decides the answer, the one that also
//! answers over NATS ([`rpc::serve`]). A live log on `node.<node>.log` is opened by the platform's [`Logs`], and each of its
//! frames is what the node would publish on NATS. Its reader takes it at its own pace, and holds up nobody else: each log has a
//! stream and a task of its own. Once the reader left, or the connection is lost, the log is dropped, and its source ends with it.
//!
//! Both may be secret. Nothing here logs one or puts one into a refusal.
//!
//! The agent serves this once it is on the bus, before anything else of it goes there.

use std::future::Future;
use std::sync::Arc;

use orbit_bus_client::client::{Request, Serving};
use orbit_bus_client::proto::{Principal, Refusal, code, fleet};
use orbit_bus_client::{Client, Error};
use orbit_proto::rpc;
use tokio::sync::{Semaphore, oneshot};
use tokio_util::bytes::Bytes;

/// The node serves as many logs as it may.
pub const LOG_LIMIT: &str = "log.limit";
/// The refusals of a log that the Hub tells its clients apart.
const TOLD_APART: [&str; 2] = [LOG_LIMIT, "process.target_inactive"];
/// Every other one.
const LOG_FAILED: &str = "log.source_failed";

/// Opens the live logs of this node.
pub trait Logs: Send + Sync + 'static {
    type Log: Log;

    /// Opens the log that `request` names: `{"lines": <n>, "source": {...}}`, as `log.streams_apply` lists it. Says why not in
    /// the same words as there, which hold no secret.
    fn open(&self, request: Bytes) -> impl Future<Output = Result<Self::Log, String>> + Send;
}

/// One open log. Dropped, its source ends.
pub trait Log: Send {
    /// The next frame, once there is one. None after the last.
    fn next(&mut self) -> impl Future<Output = Option<Vec<u8>>> + Send;
}

/// Only the Hub reads a node. The bus lets nobody else in here.
fn of_the_hub(request: &Request) -> Result<(), Refusal> {
    if request.from == Principal::Hub {
        return Ok(());
    }
    Err(Refusal::new(
        code::FORBIDDEN,
        "only the Hub asks a node something",
    ))
}

/// Answers the Hub's calls to `node`, its identity, until the answer is dropped, on every connection that `client` makes. At most
/// [`rpc::SLOTS`] run at once. What became of an order is told beside them: that only looks, may wait for a long order, and would
/// hold up the calls that do something.
///
/// # Errors
/// The bus refused it, or the client ended.
pub async fn serve_calls<H: rpc::Handler>(
    client: &Client,
    node: &str,
    handler: Arc<H>,
) -> Result<Serving, Error> {
    let slots = Arc::new(Semaphore::new(rpc::SLOTS));
    let subject = fleet::to_node(node, fleet::RPC);
    client
        .serve_calls(&subject, move |request| {
            let (slots, handler) = (Arc::clone(&slots), Arc::clone(&handler));
            async move {
                of_the_hub(&request)?;
                if rpc::asks_outcome(&request.payload) {
                    // It ends in the time that it names, whether or not its caller stays.
                    return Ok(rpc::answer_request(handler, &request.payload).await.into());
                }
                // A caller that gives up while it waits here asked nothing.
                let slot = slots.acquire_owned().await;
                let (answers, answer) = oneshot::channel();
                // A call that began goes on without its caller, as over NATS, and holds its slot for as long as it runs.
                tokio::spawn(async move {
                    let _slot = slot;
                    let _ = answers.send(rpc::answer_request(handler, &request.payload).await);
                });
                answer
                    .await
                    .map(Bytes::from)
                    .map_err(|_| Refusal::new(code::INTERNAL, "the call ended without an answer"))
            }
        })
        .await
}

/// Serves the live logs of `node`, its identity, until the answer is dropped, on every connection that `client` makes. A log
/// that opened begins with an empty frame, so the Hub can tell it from one that is refused.
///
/// # Errors
/// As [`serve_calls`].
pub async fn serve_logs<L: Logs>(
    client: &Client,
    node: &str,
    logs: Arc<L>,
) -> Result<Serving, Error> {
    let subject = fleet::to_node(node, fleet::LOG);
    client
        .serve_logs(&subject, move |request, reader| {
            let logs = Arc::clone(&logs);
            async move {
                of_the_hub(&request)?;
                let mut log = logs.open(request.payload).await.map_err(refused)?;
                let mut frame = Vec::new();
                loop {
                    // It waits until the reader has room, and nothing more is taken from the log meanwhile.
                    if reader.send(frame.into()).await.is_err() {
                        return Ok(());
                    }
                    match log.next().await {
                        Some(next) => frame = next,
                        None => return Ok(()),
                    }
                }
            }
        })
        .await
}

/// Why a log was not opened. The Hub tells its clients the reasons in [`TOLD_APART`] by their codes, and every other one in the
/// node's words.
fn refused(reason: String) -> Refusal {
    match reason.split_once(": ") {
        Some((code, why)) if TOLD_APART.contains(&code) => Refusal::new(code, why),
        _ => Refusal::new(LOG_FAILED, reason),
    }
}

#[cfg(test)]
#[path = "hub_calls_tests.rs"]
mod tests;

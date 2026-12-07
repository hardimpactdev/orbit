//! The agent on NATS JetStream (Orbit's ADR 0271, without signed orders or the receipt plan): it
//! pulls this node's orders from its durable consumer, runs each whole action, publishes the
//! receipt and acknowledges the order only after JetStream stored the receipt. An order that is
//! never acknowledged comes back after the consumer's acknowledgement wait, and the journal answers
//! it. While an action runs the agent sends progress acknowledgements, so a long step is never
//! sent again while it still runs. An order to a node that is down waits in the stream until its
//! agent pulls it, unless it expired first.

use std::sync::Arc;
use std::time::Duration;

use async_nats::jetstream::{self, AckKind};
use chrono::Utc;
use futures::StreamExt as _;
use orbit_proto::{ActionRequest, ActionResult, Order, Receipt, action, stream, subject};
use uuid::Uuid;

use super::{Context, agent_install, dispatch, journal::Journal, node_remove};

/// How often a running action tells JetStream it still works on the order.
const PROGRESS_EVERY: Duration = Duration::from_secs(5);
/// How long the agent waits before it looks for its consumer again; the Gateway makes it.
const CONSUMER_WAIT: Duration = Duration::from_secs(2);
/// Orders running at once.
const SLOTS: usize = 8;

/// Where this node reads orders and writes receipts.
#[derive(Clone)]
pub struct Bus {
    pub client: async_nats::Client,
    pub prefix: String,
    pub node: String,
    pub journal: Journal,
    /// Wakes the observer after each action, so the node's state is read again at once.
    pub changed: Arc<tokio::sync::Notify>,
}

/// Pulls and runs orders until the connection ends.
pub async fn run(bus: Bus, ctx: Context) -> anyhow::Result<()> {
    let ctx = Arc::new(ctx);
    let js = jetstream::new(bus.client.clone());
    let consumer_name = stream::node_consumer(&bus.node);
    let orders = stream::orders(&bus.prefix);
    let mut waited = false;
    let consumer: jetstream::consumer::PullConsumer = loop {
        match js.get_consumer_from_stream(&consumer_name, &orders).await {
            Ok(consumer) => break consumer,
            Err(err) => {
                if !waited {
                    tracing::info!(%err, consumer = %consumer_name, "waiting for the Gateway to make this node's consumer");
                    waited = true;
                }
                tokio::time::sleep(CONSUMER_WAIT).await;
            }
        }
    };
    tracing::info!(consumer = %consumer_name, "pulling orders");
    let slots = Arc::new(tokio::sync::Semaphore::new(SLOTS));
    // One message per pull: an order is taken only when a slot can run it.
    let mut messages = consumer
        .stream()
        .max_messages_per_batch(1)
        .messages()
        .await?;
    loop {
        let permit = Arc::clone(&slots).acquire_owned().await?;
        let Some(message) = messages.next().await else {
            break;
        };
        let message = message.map_err(|e| anyhow::anyhow!("pull orders: {e}"))?;
        let (bus, js, ctx) = (bus.clone(), js.clone(), Arc::clone(&ctx));
        tokio::spawn(async move {
            handle(&bus, &js, &ctx, message).await;
            drop(permit);
        });
    }
    anyhow::bail!("order stream ended")
}

async fn handle(
    bus: &Bus,
    js: &jetstream::Context,
    ctx: &Arc<Context>,
    message: jetstream::Message,
) {
    let order: Order = match serde_json::from_slice(&message.payload) {
        Ok(order) => order,
        Err(err) => {
            // Without an id no receipt can name the order; it would only come back.
            tracing::warn!(%err, "unreadable order dropped");
            let _ = message.ack_with(AckKind::Term).await;
            return;
        }
    };
    if !orbit_proto::is_order_id(&order.id) {
        tracing::warn!(id = %order.id, "order with an invalid id dropped");
        let _ = message.ack_with(AckKind::Term).await;
        return;
    }
    let (result, fresh, swap) = if let Some(stored) = bus.journal.get(&order.id) {
        tracing::info!(id = %order.id, kind = %order.kind, "order answered from the journal");
        (stored, false, None)
    } else if Utc::now() > order.expires_at {
        tracing::info!(id = %order.id, kind = %order.kind, "expired order refused");
        let refused = ActionResult::failure(Uuid::nil(), "order expired before the node ran it");
        (refused, false, None)
    } else {
        tracing::info!(id = %order.id, kind = %order.kind, "order");
        let (result, swap) = execute(ctx, &message, &order).await;
        if let Err(err) = bus.journal.put(&order.id, &result) {
            // Without the journal a resend would run the action again; leave the order unacknowledged.
            tracing::error!(%err, id = %order.id, "journal write failed");
            return;
        }
        (result, true, swap)
    };
    let receipt = Receipt {
        order: order.id.clone(),
        result: result.clone(),
    };
    if !publish_receipt(bus, js, &receipt, fresh).await {
        tracing::warn!(id = %order.id, "receipt not stored; the order comes back and the journal answers it");
        start_swap(bus, ctx, swap).await;
        return;
    }
    if let Err(err) = message.double_ack().await {
        tracing::warn!(%err, id = %order.id, "order ack failed");
    }
    start_swap(bus, ctx, swap).await;
    if fresh {
        bus.changed.notify_one();
    }
    // Work that must happen after the Gateway has the answer.
    if fresh && order.kind == action::NODE_REMOVE && result.ok {
        let _ = bus.client.flush().await;
        let ctx = Arc::clone(ctx);
        let _ = tokio::task::spawn_blocking(move || node_remove::stop_self(&ctx)).await;
    }
}

/// Starts the agent Tool's swap an action prepared, after its answer is in the journal and its receipt was sent. The swap
/// restarts the agent; an order that comes back after that gets the journal's answer, never a second swap.
async fn start_swap(bus: &Bus, ctx: &Arc<Context>, swap: Option<agent_install::swap::Plan>) {
    if let Some(plan) = swap {
        let _ = bus.client.flush().await;
        let ctx = Arc::clone(ctx);
        let _ = tokio::task::spawn_blocking(move || agent_install::start(&ctx, &plan)).await;
    }
}

/// Runs the action on a blocking thread and keeps the order alive with progress acknowledgements. Also returns the swap
/// an agent Tool write prepared on that thread.
async fn execute(
    ctx: &Arc<Context>,
    message: &jetstream::Message,
    order: &Order,
) -> (ActionResult, Option<agent_install::swap::Plan>) {
    let req = ActionRequest {
        id: Uuid::new_v4(),
        kind: order.kind.clone(),
        params: order.params.clone(),
    };
    let ctx = Arc::clone(ctx);
    let mut work =
        tokio::task::spawn_blocking(move || (dispatch(&ctx, &req), agent_install::take_pending()));
    let mut progress = tokio::time::interval(PROGRESS_EVERY);
    progress.tick().await;
    loop {
        tokio::select! {
            done = &mut work => {
                return done.unwrap_or_else(|err| {
                    (ActionResult::failure(Uuid::nil(), format!("action panicked: {err}")), None)
                });
            }
            _ = progress.tick() => {
                if let Err(err) = message.ack_with(AckKind::Progress).await {
                    tracing::warn!(%err, id = %order.id, "progress ack failed");
                }
            }
        }
    }
}

/// Publishes the receipt and waits until JetStream stored it. Only the first answer carries the
/// order id as its message id: an answer from the journal must not be dropped as a duplicate of a
/// receipt the Gateway already took.
async fn publish_receipt(
    bus: &Bus,
    js: &jetstream::Context,
    receipt: &Receipt,
    fresh: bool,
) -> bool {
    let Ok(body) = serde_json::to_vec(receipt) else {
        return false;
    };
    let subject = subject::receipts(&bus.prefix, &bus.node);
    let published = if fresh {
        let mut headers = async_nats::HeaderMap::new();
        headers.insert("Nats-Msg-Id", receipt.order.as_str());
        js.publish_with_headers(subject, headers, body.into()).await
    } else {
        js.publish(subject, body.into()).await
    };
    match published {
        Ok(ack) => ack.await.is_ok(),
        Err(_) => false,
    }
}

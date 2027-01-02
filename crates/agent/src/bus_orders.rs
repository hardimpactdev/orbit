//! The orders that reach this node over the message bus, the same on Linux and macOS.
//!
//! An order is a call on `node.<node>.order` that the Hub signed ([`orbit_bus_client::proto::order`]), and its answer is the
//! order's [`ActionResult`]. The node checks it with the Hub key that it pinned before it writes anything down: one that
//! somebody changed, that is for another node, that has expired or that the Hub did not sign is refused, and leaves no trace in
//! the journal.
//!
//! What the order does is up to the platform's [`OrderHandler`], the one that also serves the orders from NATS
//! ([`crate::orders`]). Both ways share its claim on the running orders and one [`Journal`]. So an order that the
//! Hub sends again, over the same way or the other, is answered from the journal once it ran, and joined while it runs.
//!
//! An action belongs to no call. It goes on when its caller leaves, or when the connection is lost or replaced, and the Hub
//! calls again with the same order.
//!
//! A `node.remove` that worked ends the agent and deletes its journal, the only other copy of the result. Nothing in a call says
//! that its answer reached the Hub: the bus passes it on, and may be gone by then. So the result goes to a [`ReceiptSink`]
//! first ([`BusReceipts`]), and the agent ends only once that confirmed it. Until then the order is unavailable. The Hub may send it
//! again, or never do so, as when it has the receipt and only its answer was lost. So the agent also offers the receipt again by
//! itself ([`BusOrders::confirm_later`]). Whoever gets it confirmed first ends the agent, once.
//!
//! An order's parameters are in it in the clear, and may be secret. Nothing here logs one or puts one into a refusal.
//!
//! The agent serves this once it is on the bus, before anything else of it goes there.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_nats::jetstream::AckKind;
use chrono::{DateTime, Utc};
use orbit_bus_client::client;
use orbit_bus_client::proto::{MAX_PAYLOAD, Refusal, code, fleet, order};
use orbit_bus_client::{Client, Error};
use orbit_proto::jetstream::{ACK_WAIT, Acknowledge};
use orbit_proto::{
    ActionResult, ORDER_UNAVAILABLE, Order, Receipt, ask, is_action_code, is_order_id,
};
use serde_json::Value;
use tokio::sync::{Semaphore, oneshot};
use tokio_util::bytes::Bytes;
use tokio_util::sync::{CancellationToken, DropGuard};
use zeroize::Zeroizing;

use crate::journal::{Journal, Recall, perform};
use crate::lane::HubKey;
use crate::orders::{
    ClaimBusy, ORDER_SLOTS, OrderDelivery, OrderHandler, ReceiptSink, should_stop_self,
};

/// How often a call looks whether the order it joined still runs. The order may have come over NATS, so only its claim tells.
const JOIN_POLL: Duration = Duration::from_millis(250);
/// How long the last receipt of an agent may take to be confirmed, before it is left for the next time.
const RECEIPT_WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });
/// The first and the longest pause before the agent offers that receipt again by itself.
const RECEIPT_AGAIN: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 1000 });
const RECEIPT_AGAIN_MAX: Duration = Duration::from_secs(60);
/// How long an agent whose last receipt is confirmed stays for its answer to leave, so that the Hub need not look for the
/// receipt. Nothing depends on it.
const PARTING: Duration = Duration::from_secs(1);
/// The refusal of a result that fits no message of the bus. The Hub would only ask for it again.
const ANSWER_TOO_LARGE: &str = "order.answer_too_large";

/// Stores receipts with the Hub over the message bus ([`ask::RECEIPT`]), as the node that `client` is there.
#[derive(Clone)]
pub struct BusReceipts {
    client: Client,
    subject: String,
}

impl BusReceipts {
    /// The receipts of `node`, its identity (`nodes.id`).
    #[must_use]
    pub fn new(client: Client, node: &str) -> Self {
        let subject = fleet::to_hub(ask::RECEIPT, node);
        Self { client, subject }
    }
}

impl ReceiptSink for BusReceipts {
    /// True only when the Hub itself said that it stored the receipt. A node that the bus or the Hub does not know may be one that
    /// is to come back: its key or its identity changes, and the Hub has no receipt.
    async fn publish_receipt(&self, receipt: &Receipt) -> bool {
        let Ok(body) = serde_json::to_vec(receipt) else {
            return false;
        };
        let stored = self.client.call(&self.subject, body.into(), RECEIPT_WAIT);
        let Err(error) = stored.await else {
            return true;
        };
        // The other end can say anything.
        let why = match error.code() {
            Some(code) if is_action_code(code) => code,
            Some(_) => "refused",
            None => "no answer",
        };
        tracing::warn!(id = %receipt.order, %why, "the Hub did not confirm a receipt");
        false
    }
}

/// The orders of a node, as long as it serves them ([`BusOrders::serve`]). Dropped, it serves them no more, and offers no receipt to
/// the Hub any more, also while a call for an order is still open. An action goes on.
pub struct Serving {
    /// What the handler cannot hold: an open call keeps that.
    _offers: DropGuard,
    _calls: client::Serving,
}

/// Checks the orders for one node and carries them out.
pub struct BusOrders<H, R> {
    node: String,
    hub_key: HubKey,
    journal: Journal,
    handler: H,
    /// Takes the result of an order that ends the agent. It confirms only what the Hub finds there without this node.
    receipts: R,
    /// Bounds the actions that run at once. Those that came over NATS have a bound of their own.
    slots: Semaphore,
    last: Mutex<Last>,
}

/// The orders that end the agent.
#[derive(Default)]
struct Last {
    /// Those whose receipt is offered again ([`BusOrders::confirm_later`]), each with what ends that.
    again: HashMap<String, CancellationToken>,
    /// Those whose receipt is confirmed. Each ends the agent once. Only who holds the order's claim looks here or adds one.
    confirmed: HashSet<String>,
}

/// An order that counts, with its parameters read.
struct Checked {
    order: Order,
    params: Value,
}

/// A bus order has no delivery to keep alive: its call stays open, and the connection shows by itself that it lives.
struct Call;

impl Acknowledge for Call {
    async fn acknowledge(&self, _: AckKind) -> Result<(), async_nats::Error> {
        Ok(())
    }

    async fn acknowledge_confirmed(&self) -> Result<(), async_nats::Error> {
        Ok(())
    }
}

impl OrderDelivery for Call {
    fn payload(&self) -> &[u8] {
        &[]
    }
}

/// The Hub sends the same order again.
fn unavailable(why: &str) -> Refusal {
    Refusal::new(ORDER_UNAVAILABLE, why)
}

impl<H: OrderHandler, R: ReceiptSink + 'static> BusOrders<H, R> {
    /// The orders for `node`, its identity (`nodes.id`). `journal` and the claims of `handler` are the ones that the orders from
    /// NATS use. `receipts` confirms a result only once it is stored where the Hub finds it without this node.
    pub fn new(
        node: &str,
        hub_key: HubKey,
        journal: Journal,
        handler: H,
        receipts: R,
    ) -> Arc<Self> {
        Arc::new(Self {
            node: node.to_owned(),
            hub_key,
            journal,
            handler,
            receipts,
            slots: Semaphore::new(ORDER_SLOTS),
            last: Mutex::default(),
        })
    }

    /// Answers the node's orders on `client` until the answer is dropped, on every connection that the client makes. Until then it
    /// also offers a receipt again that was not confirmed.
    ///
    /// # Errors
    /// The bus refused it, or the client ended.
    pub async fn serve(self: &Arc<Self>, client: &Client) -> Result<Serving, Error> {
        let orders = Arc::clone(self);
        let subject = fleet::to_node(&self.node, fleet::ORDER);
        let over = CancellationToken::new();
        let offers = over.clone().drop_guard();
        let calls = client.serve_calls(&subject, move |request| {
            let (orders, over) = (Arc::clone(&orders), over.clone());
            async move { orders.answer(&request.payload, over).await }
        });
        Ok(Serving {
            _offers: offers,
            _calls: calls.await?,
        })
    }

    /// The result of the order in `signed`, once it has one. Dropping the future leaves an action that began alone. `over` is
    /// cancelled once nobody serves the orders any more.
    ///
    /// # Errors
    /// The order does not count, or [`ORDER_UNAVAILABLE`] when it has no result now and may be sent again.
    async fn answer(
        self: &Arc<Self>,
        signed: &[u8],
        over: CancellationToken,
    ) -> Result<Bytes, Refusal> {
        let checked = self.check(signed).inspect_err(|refusal| {
            tracing::warn!(%refusal, "an order from the message bus was refused");
        })?;
        let (answers, answer) = oneshot::channel();
        // A task of its own: this future ends with the call, and the action must not. It also holds the order's claim, which
        // must stay for as long as the action runs.
        tokio::spawn(Arc::clone(self).carry_out(checked, answers, over));
        let result = answer
            .await
            .unwrap_or_else(|_| Err(unavailable("the order ended without a result")))?;
        serde_json::to_vec(&result)
            .ok()
            .filter(|body| body.len() <= MAX_PAYLOAD)
            .map(Bytes::from)
            .ok_or_else(|| Refusal::new(ANSWER_TOO_LARGE, "the result fits no message of the bus"))
    }

    /// The order in `signed`, when the Hub signed it for this node and its time is not over.
    fn check(&self, signed: &[u8]) -> Result<Checked, Refusal> {
        let invalid = |why: &str| Refusal::new(code::ORDER_INVALID, why);
        let hub = self
            .hub_key
            .get()
            .ok_or_else(|| unavailable("this node pinned no Hub key"))?;
        let order = order::Order::verify(signed, &hub, &self.node, Utc::now().timestamp())?;
        let bytes = Zeroizing::new(order.params);
        if !is_order_id(&order.order_id) {
            return Err(invalid("the order's id is malformed"));
        }
        // The parser's own words may quote a parameter.
        let params =
            serde_json::from_slice(&bytes).map_err(|_| invalid("the parameters are no JSON"))?;
        let expires_at = DateTime::from_timestamp(order.expires_at, 0)
            .ok_or_else(|| invalid("the order's time is out of range"))?;
        let order = Order {
            id: order.order_id,
            kind: order.kind,
            // For the platform's hooks, which read what the order is. Its parameters go to the action alone.
            sealed: String::new(),
            expires_at,
        };
        Ok(Checked { order, params })
    }

    /// Whether the result of the order `id` is stored where the Hub finds it without this node.
    async fn confirmed(&self, id: &str, result: &ActionResult) -> bool {
        let receipt = Receipt {
            order: id.to_owned(),
            result: result.clone(),
        };
        let stored = self.receipts.publish_receipt(&receipt);
        tokio::time::timeout(RECEIPT_WAIT, stored)
            .await
            .unwrap_or(false)
    }

    fn last(&self) -> std::sync::MutexGuard<'_, Last> {
        self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes that the receipt of the order `id` is confirmed, so nobody offers it again. The caller holds the order's claim, and ends
    /// the agent.
    fn note_confirmed(&self, id: &str) {
        let mut last = self.last();
        last.confirmed.insert(id.to_owned());
        if let Some(again) = last.again.remove(id) {
            again.cancel();
        }
    }

    /// Offers the receipt of `order` to the Hub again until it is confirmed, and ends the agent then. Nothing of the order runs
    /// again, and the Hub need not send it again. It goes on until `over` is cancelled, which ends it at once, and only once for each
    /// order.
    fn confirm_later(self: &Arc<Self>, order: Order, over: &CancellationToken) {
        let stop = over.child_token();
        {
            let mut last = self.last();
            let runs = last
                .again
                .get(&order.id)
                .is_some_and(|stop| !stop.is_cancelled());
            if runs || over.is_cancelled() {
                return;
            }
            last.again.insert(order.id.clone(), stop.clone());
        }
        let orders = Arc::clone(self);
        tokio::spawn(async move {
            let confirmed = stop
                .run_until_cancelled(orders.offer(&order))
                .await
                .flatten();
            // From here on nothing stops it: the agent ends, which may well end `over` first.
            if let Some((claim, result)) = confirmed {
                orders.note_confirmed(&order.id);
                orders
                    .handler
                    .on_settled(&order, &result, false, false, None)
                    .await;
                drop(claim);
            }
            stop.cancel();
            // Another one may have begun for the order since this one was stopped.
            let mut last = orders.last();
            if last
                .again
                .get(&order.id)
                .is_some_and(CancellationToken::is_cancelled)
            {
                last.again.remove(&order.id);
            }
        });
    }

    /// Offers the result of `order` in the journal until the receipt is confirmed. Answers with that and with the order's claim;
    /// none when there is nothing to do any more.
    async fn offer(&self, order: &Order) -> Option<(H::Claim, ActionResult)> {
        let mut pause = RECEIPT_AGAIN;
        loop {
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(RECEIPT_AGAIN_MAX);
            // Another call for the order has it, or the agent is about to restart.
            let Ok(claim) = self.handler.claim(&order.id) else {
                continue;
            };
            if self.last().confirmed.contains(&order.id) {
                return None;
            }
            let entry = match self.journal.get(&order.id) {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::error!(%error, id = %order.id, "the journal cannot be read");
                    continue;
                }
            };
            let result = entry
                .filter(|entry| entry.kind == order.kind)
                .and_then(|entry| entry.result)
                .filter(|result| should_stop_self(&order.kind, result))?;
            if self.confirmed(&order.id, &result).await {
                return Some((claim, result));
            }
        }
    }

    /// Runs the order, or finds its result, and gives it to whoever waits for `answers`.
    async fn carry_out(
        self: Arc<Self>,
        Checked { order, params }: Checked,
        answers: oneshot::Sender<Result<ActionResult, Refusal>>,
        over: CancellationToken,
    ) {
        let (id, kind) = (&*order.id, &*order.kind);
        let mut joined = false;
        let claim = loop {
            match self.handler.claim(id) {
                Ok(claim) => break claim,
                Err(ClaimBusy::Running) => {
                    if !joined {
                        tracing::info!(%id, %kind, "order already running; waiting for its result");
                    }
                    joined = true;
                    tokio::time::sleep(JOIN_POLL).await;
                    if answers.is_closed() {
                        return;
                    }
                }
                Err(ClaimBusy::Draining) => {
                    tracing::info!(%id, %kind, "order left for after the agent's restart");
                    let _ = answers.send(Err(unavailable("the agent is about to restart")));
                    return;
                }
            }
        };
        // Only under the claim: an order that started and has no result was interrupted then.
        let recall = match self.journal.recall(id, kind) {
            Ok(recall) => recall,
            Err(error) => {
                tracing::error!(%error, %id, "journal recall failed");
                let _ = answers.send(Err(unavailable("the journal cannot be read")));
                return;
            }
        };
        let (result, fresh, mut after) = match recall {
            Recall::Answer(result) => (result, false, None),
            Recall::New | Recall::Resume => {
                // Nobody closes it.
                let _slot = self.slots.acquire().await;
                if Utc::now() >= order.expires_at {
                    tracing::info!(%id, %kind, "expired order refused");
                    let expired = "the order expired before the node ran it";
                    let _ = answers.send(Err(Refusal::new(code::ORDER_EXPIRED, expired)));
                    return;
                }
                let resuming = recall == Recall::Resume;
                let run = |request| {
                    self.handler.execute(
                        &Call,
                        &claim,
                        resuming,
                        order.expires_at,
                        request,
                        ACK_WAIT,
                    )
                };
                match perform(&self.journal, id, kind, resuming, params, run).await {
                    Some(answered) => (answered.result, answered.fresh, answered.after),
                    None => {
                        let _ = answers.send(Err(unavailable("the journal cannot be written")));
                        return;
                    }
                }
            }
        };
        if should_stop_self(kind, &result) {
            // The claim stays, so that nobody else ends the agent for the order meanwhile.
            if self.last().confirmed.contains(id) {
                let _ = answers.send(Ok(result));
                return;
            }
            // Once nobody serves the orders, the agent's next run takes it up. What was confirmed before that still ends this one.
            let confirmed = over.run_until_cancelled(self.confirmed(id, &result));
            if confirmed.await != Some(true) {
                tracing::warn!(%id, %kind, "receipt not confirmed; the agent stays, and offers it again");
                drop(claim);
                self.handler.on_receipt_failed(after).await;
                let _ = answers.send(Err(unavailable("the receipt is not stored yet")));
                self.confirm_later(order, &over);
                return;
            }
            self.note_confirmed(id);
            let told = answers.send(Ok(result.clone())).is_ok();
            tokio::time::sleep(PARTING).await;
            self.handler
                .on_settled(&order, &result, fresh, told, after)
                .await;
            return;
        }
        self.handler.before_release(after.as_mut());
        drop(claim);
        // The journal has the result: whoever left before it came finds it there.
        let told = answers.send(Ok(result.clone())).is_ok();
        if joined && !fresh {
            // The run that this one waited for settles the order.
            return;
        }
        self.handler
            .on_settled(&order, &result, fresh, told, after)
            .await;
    }
}

#[cfg(test)]
#[path = "bus_orders_tests.rs"]
mod tests;

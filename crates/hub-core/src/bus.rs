//! The Hub on NATS JetStream (Orbit's ADR 0271, without signed orders or the receipt plan).
//! An action is one order on the node's subject of the orders stream; the agent answers with one
//! receipt on the receipts stream. Both streams keep a message until it is acknowledged, so an
//! order waits for a node that is down and a receipt waits for a Hub that restarts.
//!
//! A fast read that changes nothing on the node is a call instead ([`Bus::call`], [`orbit_proto::rpc`]): Core NATS
//! request/reply on `<prefix>.agent.<node>.rpc`, nothing stored.
//!
//! The Hub reads every receipt through one durable consumer and hands it to the job waiting
//! for that order. A receipt nobody waits for yet, because the Hub restarted and the job of
//! its running Operation has not asked again, goes back to the stream and comes again shortly.
//!
//! That consumer is [`stream::HUB_RECEIPTS`]. A Hub from before the rename reads [`stream::LEGACY_HUB_RECEIPTS`] and
//! cannot start while the other holds the work queue, so a started Hub keeps the one it finds. It moves the receipts
//! only once no release can switch back ([`Bus::read_receipts_from`]).

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use async_nats::jetstream::{self, consumer, stream as js_stream};
use futures::StreamExt as _;
use orbit_proto::jetstream::{
    ACK_WAIT, Acknowledge, ConsumerPullStream, PullBackoff, Verdict, settle as settle_delivery,
};
use orbit_proto::{ActionResult, Order, Receipt, rpc, stream, subject};
use tokio::sync::{oneshot, watch};

/// How long the stream keeps an order no agent pulled.
const ORDER_AGE: Duration = Duration::from_secs(24 * 3600);
/// How long a move of the receipts waits for JetStream to confirm the last acknowledgement.
const CONFIRM_WAIT: Duration = Duration::from_secs(5);
/// How soon a send tries again to store an order NATS did not take.
const STORE_RETRY: Duration = Duration::from_secs(1);
/// Maximum retry budget for transient `NoResponders` on a node that is online or undergoing a
/// node-level operation (such as an `orbit-agent` self-update swap).
pub const NO_RESPONDERS_RETRY_BUDGET: Duration = Duration::from_secs(15);
/// Initial backoff after `NoResponders` before retrying a sealed RPC.
const NO_RESPONDERS_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
/// Cap on the base backoff delay between `NoResponders` retries.
const NO_RESPONDERS_MAX_BACKOFF: Duration = Duration::from_secs(2);
/// When a receipt nobody waits for comes back.
const UNCLAIMED_RETRY: Duration = Duration::from_secs(2);
/// The longest wait before a receipt whose Operation could not be read comes back.
const TRANSIENT_RETRY_MAX: Duration = Duration::from_secs(60);

/// What becomes of a receipt nobody waits for, by the Operation its order names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptFate {
    /// The Operation is queued or runs: the job that resumes it will wait for the receipt, so it
    /// goes back to the stream and comes again shortly.
    Keep,
    /// The Operation ended, is gone, or the order id names none: nobody will ever wait for it.
    Drop,
    /// The Operation could not be read now (a database error): the receipt comes back later,
    /// never dropped on a transient error.
    Retry,
}

impl ReceiptFate {
    /// The fate of a receipt whose order names an Operation, from reading it.
    pub fn of<E: std::fmt::Display>(
        order: &str,
        operation: Result<Option<crate::db::Status>, E>,
    ) -> Self {
        match operation {
            Ok(Some(status)) if status.is_open() => Self::Keep,
            Ok(_) => Self::Drop,
            Err(err) => {
                tracing::warn!(%err, %order, "could not read the receipt's Operation; it comes back later");
                Self::Retry
            }
        }
    }
}

/// What the router answers a receipt with.
/// `fate` is asked only of a receipt nobody waits for; one missing there is treated as unreadable.
fn verdict(delivery: Delivery, fate: Option<ReceiptFate>, delivered: i64) -> Verdict {
    match delivery {
        Delivery::Taken => Verdict::Ack,
        Delivery::WrongNode => Verdict::Term,
        Delivery::Unclaimed => match fate {
            Some(ReceiptFate::Keep) => Verdict::Nak(UNCLAIMED_RETRY),
            Some(ReceiptFate::Drop) => Verdict::Ack,
            Some(ReceiptFate::Retry) | None => Verdict::Nak(transient_retry(delivered)),
        },
    }
}

/// The wait before a receipt whose Operation could not be read comes back: doubling from
/// [`UNCLAIMED_RETRY`] with each delivery, at most [`TRANSIENT_RETRY_MAX`].
fn transient_retry(delivered: i64) -> Duration {
    let doublings = u32::try_from(delivered.saturating_sub(1).clamp(0, 16)).unwrap_or(16);
    UNCLAIMED_RETRY
        .saturating_mul(1 << doublings)
        .min(TRANSIENT_RETRY_MAX)
}

struct Waiter {
    node: String,
    tx: oneshot::Sender<ActionResult>,
}

/// The Hub's end of the orders and receipts streams.
pub struct Bus {
    client: async_nats::Client,
    js: jetstream::Context,
    prefix: String,
    waiters: Mutex<HashMap<String, Waiter>>,
    consumers: Mutex<HashSet<String>>,
    /// The durable consumer the receipts are to be read from, and the one the router reads now.
    receipts_wanted: watch::Sender<&'static str>,
    receipts_read: watch::Sender<Option<&'static str>>,
    /// Tests: the agent that takes every order in place of JetStream.
    #[cfg(any(test, feature = "test-fixtures"))]
    agent: Option<std::sync::Arc<fake::Agent>>,
    #[cfg(any(test, feature = "test-fixtures"))]
    call_delay: Duration,
}

impl Bus {
    pub fn new(client: async_nats::Client, prefix: &str) -> Self {
        Self {
            js: jetstream::new(client.clone()),
            client,
            prefix: prefix.to_owned(),
            waiters: Mutex::default(),
            consumers: Mutex::default(),
            receipts_wanted: watch::Sender::new(stream::HUB_RECEIPTS),
            receipts_read: watch::Sender::new(None),
            #[cfg(any(test, feature = "test-fixtures"))]
            agent: None,
            #[cfg(any(test, feature = "test-fixtures"))]
            call_delay: Duration::ZERO,
        }
    }

    /// Tests: `agent` takes every order this bus stores and answers it at once.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn with_agent(mut self, agent: std::sync::Arc<fake::Agent>) -> Self {
        self.agent = Some(agent);
        self
    }

    /// Tests: simulates an agent that needs time before it replies to a call.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn with_call_delay(mut self, delay: Duration) -> Self {
        self.call_delay = delay;
        self
    }

    /// Stops holding receipts on the fake agent and delivers any receipts that arrived while held.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn release_held(&self) {
        if let Some(agent) = &self.agent {
            agent.hold(false);
            for (node, receipt) in agent.drain_pending() {
                self.deliver(&node, receipt);
            }
        }
    }

    /// Delivers a single held receipt matching `order_id` while leaving all other held receipts
    /// in flight.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn release_order(&self, order_id: &str) -> bool {
        if let Some(agent) = &self.agent
            && let Some((node, receipt)) = agent.take_pending(order_id)
        {
            self.deliver(&node, receipt);
            return true;
        }
        false
    }

    /// Drops a held receipt and its waiter to simulate a lost Orbit Agent reply without waiting
    /// for the full order timeout.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn lose_order_reply(&self, order_id: &str) -> bool {
        if let Some(agent) = &self.agent {
            let _ = agent.take_pending(order_id);
        }
        self.waiters
            .lock()
            .expect("waiters")
            .remove(order_id)
            .is_some()
    }

    /// Delivers a synthetic receipt directly to an active receipt waiter (e.g. `wait_receipt`).
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn deliver_receipt(&self, node: &str, receipt: Receipt) -> bool {
        matches!(self.deliver(node, receipt), Delivery::Taken)
    }

    /// Tests: the agent [`Bus::with_agent`] set.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn agent(&self) -> Option<&std::sync::Arc<fake::Agent>> {
        self.agent.as_ref()
    }

    /// Makes the orders and receipts streams and the Hub's receipts consumer, or keeps them. A receipts consumer
    /// under its former name is kept too: the release that started this Hub may still switch back to one that reads it.
    pub async fn setup(&self) -> anyhow::Result<jetstream::consumer::PullConsumer> {
        let work_queue = |name: String, subjects: String| js_stream::Config {
            name,
            subjects: vec![subjects],
            retention: js_stream::RetentionPolicy::WorkQueue,
            storage: js_stream::StorageType::File,
            max_age: ORDER_AGE,
            duplicate_window: Duration::from_secs(120),
            ..Default::default()
        };
        self.js
            .get_or_create_stream(work_queue(
                stream::orders(&self.prefix),
                subject::orders_all(&self.prefix),
            ))
            .await
            .map_err(|e| anyhow::anyhow!("orders stream: {e}"))?;
        self.js
            .get_or_create_stream(js_stream::Config {
                name: stream::conn_observations(&self.prefix),
                subjects: vec![orbit_proto::conn::observation_subject(&self.prefix, "*")],
                retention: js_stream::RetentionPolicy::Limits,
                storage: js_stream::StorageType::File,
                max_age: ORDER_AGE,
                max_bytes: 256 * 1024 * 1024,
                duplicate_window: Duration::from_secs(15 * 60),
                ..Default::default()
            })
            .await
            .map_err(|e| anyhow::anyhow!("Conn observations stream: {e}"))?;
        let receipts = self
            .js
            .get_or_create_stream(work_queue(
                stream::receipts(&self.prefix),
                subject::receipts_all(&self.prefix),
            ))
            .await
            .map_err(|e| anyhow::anyhow!("receipts stream: {e}"))?;
        let name = match receipts.consumer_info(stream::LEGACY_HUB_RECEIPTS).await {
            Ok(_) => stream::LEGACY_HUB_RECEIPTS,
            Err(e) if missing_consumer(&e) => stream::HUB_RECEIPTS,
            Err(e) => anyhow::bail!("receipts consumer: {e}"),
        };
        let consumer = receipts_consumer(&receipts, name).await?;
        self.receipts_wanted.send_replace(name);
        Ok(consumer)
    }

    /// Has the router read the receipts from the durable consumer `name` ([`stream::HUB_RECEIPTS`] or
    /// [`stream::LEGACY_HUB_RECEIPTS`]), and waits until it does. Nothing happens when it already does. A router that has
    /// not started yet starts with the move.
    ///
    /// # Errors
    ///
    /// The move failed or took too long. The router goes on with the consumer there is.
    pub async fn read_receipts_from(&self, name: &'static str) -> Result<(), String> {
        let mut read = self.receipts_read.subscribe();
        self.receipts_wanted.send_replace(name);
        if read.borrow().is_none() {
            return Ok(());
        }
        let mut wanted = self.receipts_wanted.subscribe();
        let moved = async {
            tokio::select! {
                biased;
                read = read.wait_for(|read| *read == Some(name)) => read.is_ok(),
                // The router gave the move up, or another caller asked for the other one.
                _ = wanted.wait_for(|wanted| *wanted != name) => false,
            }
        };
        match tokio::time::timeout(ACK_WAIT, moved).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!("the receipts could not be moved to {name}")),
            Err(_) => Err(format!("receipts are not read from {name} yet")),
        }
    }

    /// Moves the receipts from the durable consumer `from` to `to` after the router stopped reading `from`. `settled`
    /// is the last receipt it acknowledged.
    ///
    /// The work queue refuses a second consumer, so `from` goes first. JetStream applies acknowledgements in the order
    /// they were sent: once it confirms `settled` again, every receipt a job took has left the stream. What stays there
    /// is unsettled, and `to` delivers all of it. A Hub that stops in between makes the missing consumer at its start.
    async fn move_receipts(
        &self,
        from: &str,
        to: &str,
        settled: Option<impl Acknowledge>,
    ) -> anyhow::Result<jetstream::consumer::PullConsumer> {
        if let Some(settled) = settled {
            // Unconfirmed, a settled receipt may only come once more, to nobody who waits for it.
            match tokio::time::timeout(CONFIRM_WAIT, settled.acknowledge_confirmed()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => tracing::warn!(%err, from, "receipt acknowledgement not confirmed"),
                Err(_) => tracing::warn!(from, "receipt acknowledgement not confirmed in time"),
            }
        }
        let receipts = self
            .js
            .get_stream(stream::receipts(&self.prefix))
            .await
            .map_err(|e| anyhow::anyhow!("receipts stream: {e}"))?;
        receipts
            .delete_consumer(from)
            .await
            .map_err(|e| anyhow::anyhow!("delete receipts consumer {from}: {e}"))?;
        let consumer = receipts_consumer(&receipts, to).await?;
        tracing::info!(from, to, "receipts moved to another durable consumer");
        Ok(consumer)
    }

    /// The one consumer to go on with after a move from `from` to `to` that failed: `from` while it exists, else `to`.
    /// Asks until the broker answers, as a pull does, for without receipts no Operation can finish.
    async fn recover_receipts(
        &self,
        from: &'static str,
        to: &'static str,
    ) -> (jetstream::consumer::PullConsumer, &'static str) {
        let mut backoff = PullBackoff::default_pull();
        loop {
            let found = async {
                let receipts = self
                    .js
                    .get_stream(stream::receipts(&self.prefix))
                    .await
                    .map_err(|e| anyhow::anyhow!("receipts stream: {e}"))?;
                let name = match receipts.consumer_info(from).await {
                    Ok(_) => from,
                    Err(e) if missing_consumer(&e) => to,
                    Err(e) => anyhow::bail!("receipts consumer {from}: {e}"),
                };
                anyhow::Ok((receipts_consumer(&receipts, name).await?, name))
            };
            match found.await {
                Ok(found) => return found,
                Err(err) => {
                    let delay = backoff.next_delay();
                    tracing::warn!(%err, ?delay, "could not find the receipts consumer; retrying");
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    /// Makes the durable consumer the node's agent pulls its orders from, once per node.
    pub async fn ensure_node(&self, node: &str) -> Result<(), String> {
        if self.consumers.lock().expect("consumers").contains(node) {
            return Ok(());
        }
        let orders = self
            .js
            .get_stream(stream::orders(&self.prefix))
            .await
            .map_err(|e| format!("orders stream: {e}"))?;
        let name = stream::node_consumer(node);
        orders
            .get_or_create_consumer(
                &name,
                consumer::pull::Config {
                    durable_name: Some(name.clone()),
                    filter_subject: subject::orders(&self.prefix, node),
                    ack_policy: consumer::AckPolicy::Explicit,
                    ack_wait: ACK_WAIT,
                    max_ack_pending: stream::ORDER_ACK_PENDING,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| format!("consumer for node {node}: {e}"))?;
        self.consumers
            .lock()
            .expect("consumers")
            .insert(node.to_owned());
        Ok(())
    }

    /// How many orders `node`'s consumer still has to deliver, and how many its agent took and has not finished. None
    /// without a consumer.
    pub async fn unfinished_orders(&self, node: &str) -> Result<(u64, u64), String> {
        let name = stream::node_consumer(node);
        let orders = self
            .js
            .get_stream(stream::orders(&self.prefix))
            .await
            .map_err(|e| format!("orders stream: {e}"))?;
        match orders.consumer_info(&name).await {
            Ok(info) => Ok((info.num_pending, info.num_ack_pending as u64)),
            Err(e) if missing_consumer(&e) => Ok((0, 0)),
            Err(e) => Err(format!("consumer {name}: {e}")),
        }
    }

    /// Deletes the stored orders of `node`, so that no agent takes them any more.
    pub async fn drop_orders(&self, node: &str) -> Result<(), String> {
        let subject = subject::orders(&self.prefix, node);
        self.js
            .get_stream(stream::orders(&self.prefix))
            .await
            .map_err(|e| format!("orders stream: {e}"))?
            .purge()
            .filter(&subject)
            .await
            .map_err(|e| format!("purge {subject}: {e}"))?;
        Ok(())
    }

    /// Deletes what the broker keeps under the name of a node that no longer has it: its orders and their consumer, its
    /// two object buckets and its reported state. What is not there is skipped; any other failure is reported, so that
    /// a repeat finishes the rest.
    pub async fn forget_node(&self, client: &async_nats::Client, node: &str) -> Result<(), String> {
        let name = stream::node_consumer(node);
        let orders = self
            .js
            .get_stream(stream::orders(&self.prefix))
            .await
            .map_err(|e| format!("orders stream: {e}"))?;
        match orders.consumer_info(&name).await {
            Ok(_) => {
                orders
                    .delete_consumer(&name)
                    .await
                    .map_err(|e| format!("delete consumer {name}: {e}"))?;
            }
            Err(e) if missing_consumer(&e) => {}
            Err(e) => return Err(format!("consumer {name}: {e}")),
        }
        for bucket in [
            orbit_proto::object::in_bucket(&self.prefix, node),
            orbit_proto::object::out_bucket(&self.prefix, node),
        ] {
            // The object store's own lookup hides why it failed, so ask for its stream.
            match self.js.get_stream(format!("OBJ_{bucket}")).await {
                Ok(_) => {
                    self.js
                        .delete_object_store(&bucket)
                        .await
                        .map_err(|e| format!("delete object bucket {bucket}: {e}"))?;
                }
                Err(e) if missing_stream(&e) => {}
                Err(e) => return Err(format!("object bucket {bucket}: {e}")),
            }
        }
        self.drop_orders(node).await?;
        crate::presence::purge_node_state_on(client, &self.prefix, node)
            .await
            .map_err(|e| format!("{e:#}"))
    }

    /// Publishes `order` to `node` and waits up to `wait` for its receipt.
    pub async fn send(
        &self,
        node: &str,
        order: &Order,
        wait: Duration,
    ) -> Result<ActionResult, orbit_proto::ActionError> {
        let deadline = tokio::time::Instant::now() + wait;
        let rx = self.wait_for(node, &order.id);
        let _forget = Forget(self, &order.id);
        let msg_id = send_msg_id(&order.id);
        // While the Hub cannot reach NATS the order is not stored yet; it keeps trying until
        // the action's deadline, as a request waited for its answer.
        loop {
            match self.store(node, order, &msg_id).await {
                Ok(()) => break,
                Err(err) if tokio::time::Instant::now() + STORE_RETRY < deadline => {
                    tracing::debug!(%err, %node, order = %order.id, "order not stored yet");
                    tokio::time::sleep(STORE_RETRY).await;
                }
                Err(err) => return Err(err.into()),
            }
        }
        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(_)) => Err("the receipt waiter was dropped".into()),
            Err(_) => Err(orbit_proto::ActionError::coded(
                "operation.timed_out",
                format_args!("node {node} did not answer within {}s", wait.as_secs()),
            )),
        }
    }

    /// Waits up to `wait` for a receipt of an already-published `order_id` from `node` without
    /// publishing or replaying an order.
    pub async fn wait_receipt(
        &self,
        node: &str,
        order_id: &str,
        wait: Duration,
    ) -> Result<ActionResult, orbit_proto::ActionError> {
        let rx = self.wait_for(node, order_id);
        let _forget = Forget(self, order_id);
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(_)) => Err("the receipt waiter was dropped".into()),
            Err(_) => Err(orbit_proto::ActionError::coded(
                "operation.timed_out",
                format_args!("node {node} did not answer within {}s", wait.as_secs()),
            )),
        }
    }

    /// Sends `call` to `node`, sealed to `recipient` (the node's public seal key), and waits up to `wait` for its
    /// answer. Nothing is stored: a node that is down answers at once that no agent listens.
    pub async fn call<C: rpc::Call>(
        &self,
        node: &str,
        recipient: &str,
        call: &C,
        wait: Duration,
    ) -> Result<C::Reply, String> {
        self.call_retrying(node, recipient, call, wait, Duration::ZERO)
            .await
    }

    /// Sends `call` to `node`, retrying transient [`rpc::CallError::NoResponders`] within
    /// `retry_budget` (capped by `wait`) using short jittered backoff (`250ms -> 500ms -> 1s -> 2s`).
    ///
    /// `NoResponders` guarantees NATS delivered the request to zero subscribers, so retrying is
    /// safe for every RPC kind. Timeouts, transport failures, and agent errors are never retried.
    pub async fn call_retrying<C: rpc::Call>(
        &self,
        node: &str,
        recipient: &str,
        call: &C,
        wait: Duration,
        retry_budget: Duration,
    ) -> Result<C::Reply, String> {
        match self
            .call_answer_retrying(node, recipient, call, wait, retry_budget)
            .await
        {
            Ok(answer) => answer.into_result(),
            Err(rpc::CallError::NoResponders) => {
                Err(format!("node {node} has no agent that answers calls"))
            }
            Err(rpc::CallError::TimedOut) => Err(format!(
                "node {node} did not answer within {}s",
                wait.as_secs()
            )),
            Err(rpc::CallError::Failed(err)) => {
                Err(format!("call {} on node {node}: {err}", C::KIND))
            }
        }
    }

    /// Sends a sealed call, keeping transport errors distinct from answers from the agent.
    pub async fn call_answer<C: rpc::Call>(
        &self,
        node: &str,
        recipient: &str,
        call: &C,
        wait: Duration,
    ) -> Result<rpc::Answer<C::Reply>, rpc::CallError> {
        self.call_answer_retrying(node, recipient, call, wait, Duration::ZERO)
            .await
    }

    /// Sends a sealed call, retrying [`rpc::CallError::NoResponders`] within `retry_budget`
    /// (capped by `wait`) and never exceeding `wait`.
    pub async fn call_answer_retrying<C: rpc::Call>(
        &self,
        node: &str,
        recipient: &str,
        call: &C,
        wait: Duration,
        retry_budget: Duration,
    ) -> Result<rpc::Answer<C::Reply>, rpc::CallError> {
        let expires_at = chrono::Utc::now()
            + chrono::Duration::from_std(wait).unwrap_or_else(|_| chrono::Duration::days(1));
        let request = rpc::request(call, node, recipient, expires_at).map_err(|err| {
            rpc::CallError::Failed(format!("seal the call for node {node}: {err}"))
        })?;
        #[cfg(any(test, feature = "test-fixtures"))]
        if let Some(agent) = &self.agent {
            let req = &request;
            return retry_no_responders(
                wait,
                retry_budget,
                jittered_backoff,
                |remaining| async move {
                    if agent.take_call_no_responders() {
                        return Err(rpc::CallError::NoResponders);
                    }
                    tokio::time::timeout(remaining, async {
                        if !self.call_delay.is_zero() {
                            // Pause only while the call waits. SQLite needs live time to acquire connections.
                            struct ResumeClock;
                            impl Drop for ResumeClock {
                                fn drop(&mut self) {
                                    tokio::time::resume();
                                }
                            }
                            tokio::time::pause();
                            let _clock = ResumeClock;
                            tokio::time::sleep(self.call_delay).await;
                        }
                        rpc::Answer::from(agent.call::<C>(node, req))
                    })
                    .await
                    .map_err(|_| rpc::CallError::TimedOut)
                },
            )
            .await;
        }
        retry_no_responders(wait, retry_budget, jittered_backoff, |remaining| {
            rpc::send::<C>(&self.client, &self.prefix, node, &request, remaining)
        })
        .await
    }

    /// Stores the order on the orders stream under `msg_id`, so a retry of this store whose first
    /// try JetStream did take is dropped as a duplicate.
    async fn store(&self, node: &str, order: &Order, msg_id: &str) -> Result<(), String> {
        #[cfg(any(test, feature = "test-fixtures"))]
        if let Some(agent) = &self.agent {
            if let Some(result) = agent.take(node, order) {
                self.deliver(
                    node,
                    Receipt {
                        order: order.id.clone(),
                        result,
                    },
                );
            }
            return Ok(());
        }
        self.ensure_node(node).await?;
        let body = serde_json::to_vec(order).map_err(|e| format!("encode order: {e}"))?;
        let mut headers = async_nats::HeaderMap::new();
        headers.insert("Nats-Msg-Id", msg_id);
        if order.kind == orbit_proto::action::INSTANCE_CREATE {
            tracing::info!(order = %order.id, "create dispatch");
        }
        self.js
            .publish_with_headers(subject::orders(&self.prefix, node), headers, body.into())
            .await
            .map_err(|e| format!("publish order: {e}"))?
            .await
            .map_err(|e| format!("order not stored: {e}"))?;
        Ok(())
    }

    fn wait_for(&self, node: &str, order: &str) -> oneshot::Receiver<ActionResult> {
        let (tx, rx) = oneshot::channel();
        self.waiters.lock().expect("waiters").insert(
            order.to_owned(),
            Waiter {
                node: node.to_owned(),
                tx,
            },
        );
        rx
    }

    /// Hands one receipt to its waiter. Answers whether a waiter took it.
    fn deliver(&self, node: &str, receipt: Receipt) -> Delivery {
        let mut waiters = self.waiters.lock().expect("waiters");
        match waiters.get(&receipt.order) {
            // The subject names the node; a receipt for another node's order is refused.
            Some(w) if w.node != node => Delivery::WrongNode,
            Some(_) => {
                let w = waiters.remove(&receipt.order).expect("present");
                let _ = w.tx.send(receipt.result);
                Delivery::Taken
            }
            None => Delivery::Unclaimed,
        }
    }

    /// Reads receipts until the consumer ends fatally. Transient JetStream pull stream errors log,
    /// back off and recreate the stream instead of ending the router. `fate` answers, from the
    /// Operation an order id names, what becomes of a receipt nobody waits for yet
    /// ([`ReceiptFate`]): one for a queued or running Operation is kept for the job that resumes
    /// it, and one whose Operation could not be read comes back later.
    ///
    /// When [`Bus::read_receipts_from`] asks for the other durable consumer, it settles the receipt at hand, moves the
    /// rest there and reads on. A move that fails never ends it: it goes on with the consumer there is.
    pub async fn route_receipts<F, Fut>(
        &self,
        mut consumer: jetstream::consumer::PullConsumer,
        fate: F,
    ) -> anyhow::Result<()>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = ReceiptFate>,
    {
        let mut reading = if consumer.cached_info().name == stream::LEGACY_HUB_RECEIPTS {
            stream::LEGACY_HUB_RECEIPTS
        } else {
            stream::HUB_RECEIPTS
        };
        // Set after a failed move: JetStream may still carry out a deletion whose answer was lost.
        let mut unsure = false;
        loop {
            self.receipts_read.send_replace(Some(reading));
            let mut asked = self.receipts_wanted.subscribe();
            let interrupted = Box::pin(async move {
                let asked = asked.wait_for(|name| *name != reading);
                if unsure {
                    let _ = tokio::time::timeout(ACK_WAIT, asked).await;
                } else {
                    let _ = asked.await;
                }
            });
            let messages = ConsumerPullStream::from_consumer(consumer).take_until(interrupted);
            let routed = self.route_receipt_stream(messages, &fate).await;
            let to = *self.receipts_wanted.borrow();
            let failed = match routed {
                Ok(settled) if to != reading => {
                    match self.move_receipts(reading, to, settled).await {
                        Ok(moved) => {
                            (consumer, reading, unsure) = (moved, to, false);
                            continue;
                        }
                        Err(err) => Some(err),
                    }
                }
                // The second look after a failed move.
                Ok(_) if unsure => None,
                Ok(_) => anyhow::bail!("receipt consumer ended"),
                Err(err) if unsure => Some(err),
                Err(err) => return Err(err),
            };
            unsure = failed.is_some();
            if let Some(err) = failed {
                tracing::warn!(%err, from = reading, "receipts were not moved; looking for their consumer");
            }
            (consumer, reading) = self
                .recover_receipts(reading, other_receipts(reading))
                .await;
            // Tells the caller which one it is, and asks for no other move by itself.
            self.receipts_read.send_replace(Some(reading));
            self.receipts_wanted.send_replace(reading);
        }
    }

    /// Routes receipt deliveries from `messages` until they end, settling each through [`settle_delivery`]. Answers the
    /// last one it acknowledged.
    async fn route_receipt_stream<S, M, E, F, Fut>(
        &self,
        mut messages: S,
        fate: F,
    ) -> anyhow::Result<Option<M>>
    where
        S: futures::Stream<Item = Result<M, E>> + Unpin,
        M: ReceiptDelivery,
        E: std::fmt::Display,
        F: Fn(String) -> Fut,
        Fut: Future<Output = ReceiptFate>,
    {
        let mut acknowledged = None;
        while let Some(message) = messages.next().await {
            let message = message.map_err(|e| anyhow::anyhow!("receipts: {e}"))?;
            let Some(node) =
                subject::receipt_node(&self.prefix, message.subject()).map(str::to_owned)
            else {
                settle_receipt(&message, Verdict::Term, "").await;
                continue;
            };
            let receipt: Receipt = match serde_json::from_slice(message.payload()) {
                Ok(r) => r,
                Err(err) => {
                    tracing::warn!(%err, %node, "unreadable receipt dropped");
                    settle_receipt(&message, Verdict::Term, "").await;
                    continue;
                }
            };
            let order = receipt.order.clone();
            let delivery = self.deliver(&node, receipt);
            if matches!(delivery, Delivery::WrongNode) {
                tracing::warn!(%node, %order, "receipt from a node the order was not for");
            }
            let fate = match delivery {
                Delivery::Unclaimed => Some(fate(order.clone()).await),
                Delivery::Taken | Delivery::WrongNode => None,
            };
            let verdict = verdict(delivery, fate, message.delivered());
            settle_receipt(&message, verdict, &order).await;
            if verdict == Verdict::Ack {
                acknowledged = Some(message);
            }
        }
        Ok(acknowledged)
    }
}

/// The other name of the receipts consumer.
fn other_receipts(name: &str) -> &'static str {
    if name == stream::HUB_RECEIPTS {
        stream::LEGACY_HUB_RECEIPTS
    } else {
        stream::HUB_RECEIPTS
    }
}

/// Makes the durable consumer `name` of the receipts stream, or keeps it.
async fn receipts_consumer(
    receipts: &js_stream::Stream,
    name: &str,
) -> anyhow::Result<jetstream::consumer::PullConsumer> {
    receipts
        .get_or_create_consumer(
            name,
            consumer::pull::Config {
                durable_name: Some(name.to_owned()),
                ack_policy: consumer::AckPolicy::Explicit,
                ack_wait: ACK_WAIT,
                ..Default::default()
            },
        )
        .await
        .map_err(|e| anyhow::anyhow!("receipts consumer {name}: {e}"))
}

/// What the receipt router reads from one JetStream delivery.
trait ReceiptDelivery: Acknowledge {
    fn subject(&self) -> &str;
    fn payload(&self) -> &[u8];
    fn delivered(&self) -> i64;
}

impl ReceiptDelivery for jetstream::Message {
    fn subject(&self) -> &str {
        self.subject.as_str()
    }

    fn payload(&self) -> &[u8] {
        &self.payload
    }

    fn delivered(&self) -> i64 {
        self.info().map_or(1, |info| info.delivered)
    }
}

async fn settle_receipt(message: &impl Acknowledge, verdict: Verdict, order: &str) {
    if let Err(err) = settle_delivery(message, verdict).await {
        tracing::warn!(%err, ?verdict, %order, "receipt acknowledgement failed");
    }
}

/// Adds 0..25% jitter on top of `base` so concurrent callers retrying during an agent swap do not
/// stampede the agent at the exact same millisecond.
fn jittered_backoff(base: Duration) -> Duration {
    let max_jitter_ms = (base.as_millis() / 4) as u64;
    if max_jitter_ms == 0 {
        return base;
    }
    let sample = (uuid::Uuid::new_v4().as_u128() & 0xffff_ffff_ffff_ffff) as u64;
    base + Duration::from_millis(sample % (max_jitter_ms + 1))
}

/// Retries `send` on [`rpc::CallError::NoResponders`] with jittered exponential backoff
/// (`250ms -> 500ms -> 1s -> 2s`, capped at [`NO_RESPONDERS_MAX_BACKOFF`]) within
/// `retry_budget.min(wait)`, never exceeding `wait`.
///
/// `NoResponders` guarantees NATS delivered the request to zero subscribers, so retrying is safe
/// for every RPC kind. Timeouts, transport failures, and agent answers return immediately.
async fn retry_no_responders<T, F, Fut>(
    wait: Duration,
    retry_budget: Duration,
    mut backoff_with_jitter: impl FnMut(Duration) -> Duration,
    mut send: F,
) -> Result<rpc::Answer<T>, rpc::CallError>
where
    F: FnMut(Duration) -> Fut,
    Fut: Future<Output = Result<rpc::Answer<T>, rpc::CallError>>,
{
    let start = tokio::time::Instant::now();
    let call_deadline = start + wait;
    let retry_deadline = start + retry_budget.min(wait);
    let mut base_delay = NO_RESPONDERS_INITIAL_BACKOFF;
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        let remaining = call_deadline.saturating_duration_since(tokio::time::Instant::now());
        if attempt > 1 && remaining.is_zero() {
            return Err(rpc::CallError::NoResponders);
        }
        match send(remaining).await {
            Err(rpc::CallError::NoResponders) => {
                let retry_remaining =
                    retry_deadline.saturating_duration_since(tokio::time::Instant::now());
                if retry_remaining.is_zero() {
                    return Err(rpc::CallError::NoResponders);
                }
                let sleep_for = backoff_with_jitter(base_delay).min(retry_remaining);
                tracing::debug!(
                    attempt,
                    delay_ms = sleep_for.as_millis(),
                    retry_remaining_ms = retry_remaining.as_millis(),
                    "NATS RPC got NoResponders; retrying within agent swap window"
                );
                if !sleep_for.is_zero() {
                    tokio::time::sleep(sleep_for).await;
                }
                base_delay = base_delay.saturating_mul(2).min(NO_RESPONDERS_MAX_BACKOFF);
            }
            other => return other,
        }
    }
}

/// The message id of one [`Bus::send`]: the order id and a nonce. A retry of the store within one
/// send keeps it, so JetStream stores the order once. A later send of the same order, as when a
/// resumed job sends its step again after a restart, gets a new one: with the order id alone
/// JetStream would drop that send as a duplicate of the order the agent already took and
/// acknowledged, and the agent's journal would never answer it.
fn missing_stream(error: &jetstream::context::GetStreamError) -> bool {
    matches!(
        error.kind(),
        jetstream::context::GetStreamErrorKind::JetStream(e)
            if e.error_code() == jetstream::ErrorCode::STREAM_NOT_FOUND
    )
}

fn missing_consumer(error: &jetstream::context::ConsumerInfoError) -> bool {
    matches!(
        error.kind(),
        jetstream::context::ConsumerInfoErrorKind::NotFound
    )
}

fn send_msg_id(order: &str) -> String {
    format!("{order}-{}", uuid::Uuid::new_v4().simple())
}

enum Delivery {
    Taken,
    WrongNode,
    Unclaimed,
}

/// Forgets the waiter when [`Bus::send`] returns, whatever the outcome.
struct Forget<'a>(&'a Bus, &'a str);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.0.waiters.lock().expect("waiters").remove(self.1);
    }
}

/// Tests: an agent that opens each order with the node's seal key and keeps a results journal, as the real agent
/// does, so an order sent again is answered from the journal and never runs twice.
#[cfg(any(test, feature = "test-fixtures"))]
pub mod fake {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use orbit_proto::seal::SealKey;
    use orbit_proto::{ActionResult, Order};
    use serde_json::Value;
    use tokio::sync::Notify;

    /// One order as it travelled on the wire before the agent opened it.
    #[derive(Debug, Clone)]
    pub struct WireOrder {
        pub node: String,
        pub order: Order,
    }

    /// One order the agent carried out.
    #[derive(Debug, Clone)]
    pub struct Run {
        pub node: String,
        pub order: String,
        pub kind: String,
        pub params: Value,
    }

    /// Each action's output, or its error.
    pub type Answer = fn(&str, &Value) -> Result<Value, orbit_proto::ActionError>;

    type Handler = dyn Fn(&str, &str, &Value) -> ActionResult + Send + Sync;

    pub struct Agent {
        answer: Box<Handler>,
        keys: Mutex<HashMap<String, SealKey>>,
        /// Carry orders out but send no receipt, as when the Hub is gone before the receipt arrives.
        hold: AtomicBool,
        /// As `hold`, for orders of these kinds only.
        hold_kinds: Mutex<Vec<String>>,
        /// As `hold`, for the Nth (1-based) run of a given action kind.
        hold_nth_kinds: Mutex<HashMap<String, usize>>,
        /// Each order's kind and result, by id.
        journal: Mutex<HashMap<String, (String, ActionResult)>>,
        wire: Mutex<Vec<WireOrder>>,
        runs: Mutex<Vec<Run>>,
        resent: Mutex<Vec<String>>,
        pending: Mutex<Vec<(String, super::Receipt)>>,
        receipt_held: Notify,
        /// Each object the Hub moved between buckets, as `<from> -> <to>: <name>` ([`crate::objects`]).
        objects: Mutex<Vec<String>>,
        /// In-memory object bytes keyed by `(bucket, name)` for offline transfer tests.
        object_store: Mutex<HashMap<(String, String), Vec<u8>>>,
        /// Remaining RPC calls to answer with `CallError::NoResponders` before replying normally.
        call_no_responders: AtomicUsize,
        /// The branch and HEAD of each Instance's clean task checkout, by Instance ID ([`Agent::checked_out`]).
        checkouts: Mutex<HashMap<u64, (String, String)>>,
        /// The firewall of each node that keeps one ([`Agent::keep_firewall`]).
        firewalls: Mutex<HashMap<String, crate::firewall::fake::Node>>,
    }

    /// An empty reply to a call of `kind`.
    fn empty_reply(kind: &str) -> Value {
        use orbit_proto::rpc::kind;
        match kind {
            kind::PROCESS_LOGS => serde_json::json!({"unit": "unit", "output": ""}),
            kind::TOOL_SCAN => serde_json::json!({"managers": []}),
            kind::FIREWALL_LIST => serde_json::json!({
                "table": "orbit_firewall", "present": true, "in_sync": true, "rules": [], "live": []
            }),
            kind::DATABASE_QUERY => {
                serde_json::json!({"columns": [], "row_count": 0, "rows": [], "truncated": false})
            }
            // A Conn Server whose task checkout is clean: a test that ends a task reads no unsaved work unless it says so.
            kind::TASK_WORK => serde_json::json!({
                "readAt": "2026-01-01T00:00:00.000Z",
                "state": "clean",
                "truncated": false,
                "checkouts": [{
                    "path": orbit_proto::INSTANCE_WORKSPACE,
                    "projectId": "conn-project",
                    "threadIds": [],
                    "reason": null,
                    "work": {
                        "state": "clean", "branch": "task", "headCommit": null, "hasRemote": true,
                        "hasUpstream": false, "aheadOfUpstream": 0, "behindUpstream": 0, "stashes": 0,
                        "unpushed": {"count": 0, "head": 0, "branches": [], "commits": [], "truncated": false},
                        "uncommitted": {"files": 0, "insertions": 0, "deletions": 0, "paths": [], "truncated": false}
                    }
                }]
            }),
            _ => serde_json::json!({"tables": []}),
        }
    }

    impl Agent {
        pub fn new(
            answer: impl Fn(&str, &Value) -> Result<Value, orbit_proto::ActionError>
            + Send
            + Sync
            + 'static,
        ) -> Arc<Self> {
            Self::new_with_node(move |_node, kind, params| answer(kind, params))
        }

        pub fn new_with_node(
            answer: impl Fn(&str, &str, &Value) -> Result<Value, orbit_proto::ActionError>
            + Send
            + Sync
            + 'static,
        ) -> Arc<Self> {
            Self::new_with_receipt(move |node, kind, params| match answer(node, kind, params) {
                Ok(output) => ActionResult::success(uuid::Uuid::nil(), output),
                Err(error) => ActionResult::failure(uuid::Uuid::nil(), error),
            })
        }

        /// Builds a fake agent returning full [`ActionResult`] receipts (including structured
        /// failure `output` payloads such as `ci.scaleset_run` verified-cleanup evidence).
        pub fn new_with_receipt(
            answer: impl Fn(&str, &str, &Value) -> ActionResult + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                answer: Box::new(answer),
                keys: Mutex::default(),
                hold: AtomicBool::new(false),
                hold_kinds: Mutex::default(),
                hold_nth_kinds: Mutex::default(),
                journal: Mutex::default(),
                wire: Mutex::default(),
                runs: Mutex::default(),
                resent: Mutex::default(),
                pending: Mutex::default(),
                receipt_held: Notify::new(),
                objects: Mutex::default(),
                object_store: Mutex::default(),
                call_no_responders: AtomicUsize::new(0),
                checkouts: Mutex::default(),
                firewalls: Mutex::default(),
            })
        }

        /// The task checkout of Instance `instance` is clean on `branch`: the empty `task.work` reply names it at `head`,
        /// the commit its agent delivered. Without one it stays where it was, first at a commit of the copy itself.
        pub fn checked_out(&self, instance: u64, branch: String, head: Option<String>) {
            let mut checkouts = self.checkouts.lock().expect("fake agent lock poisoned");
            let at = head
                .or_else(|| checkouts.get(&instance).map(|(_, head)| head.clone()))
                .unwrap_or_else(|| "e".repeat(40));
            checkouts.insert(instance, (branch, at));
        }

        /// [`empty_reply`] to a call of `kind` with `params`.
        fn empty_reply(&self, kind: &str, params: &Value) -> Value {
            let mut reply = empty_reply(kind);
            if kind == orbit_proto::rpc::kind::TASK_WORK
                && let Some(instance) = params["instance_id"].as_u64()
                && let Some((branch, head)) = self
                    .checkouts
                    .lock()
                    .expect("fake agent lock poisoned")
                    .get(&instance)
            {
                reply["checkouts"][0]["work"]["branch"] = branch.as_str().into();
                reply["checkouts"][0]["work"]["headCommit"] = head.as_str().into();
            }
            reply
        }

        /// Makes the next `count` RPC calls return `CallError::NoResponders` before normal replies,
        /// simulating a brief `orbit-agent` restart/swap window.
        pub fn fail_next_calls_with_no_responders(&self, count: usize) {
            self.call_no_responders.store(count, Ordering::SeqCst);
        }

        pub(super) fn take_call_no_responders(&self) -> bool {
            self.call_no_responders
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
        }

        /// Stores object `name` in `bucket` inside the fake agent's in-memory object store.
        pub fn put_object(&self, bucket: &str, name: &str, bytes: Vec<u8>) {
            self.object_store
                .lock()
                .expect("fake agent lock poisoned")
                .insert((bucket.to_owned(), name.to_owned()), bytes);
        }

        /// Reads a clone of object `name` from `bucket` without removing it.
        pub fn get_object(&self, bucket: &str, name: &str) -> Option<Vec<u8>> {
            self.object_store
                .lock()
                .expect("fake agent lock poisoned")
                .get(&(bucket.to_owned(), name.to_owned()))
                .cloned()
        }

        /// Removes and returns object `name` from `bucket`.
        pub fn take_object(&self, bucket: &str, name: &str) -> Option<Vec<u8>> {
            self.object_store
                .lock()
                .expect("fake agent lock poisoned")
                .remove(&(bucket.to_owned(), name.to_owned()))
        }

        /// Deletes object `name` from `bucket` in the fake agent's in-memory object store.
        pub fn delete_object(&self, bucket: &str, name: &str) {
            self.object_store
                .lock()
                .expect("fake agent lock poisoned")
                .remove(&(bucket.to_owned(), name.to_owned()));
        }

        /// Whether object `name` currently exists in `bucket`.
        pub fn has_object(&self, bucket: &str, name: &str) -> bool {
            self.object_store
                .lock()
                .expect("fake agent lock poisoned")
                .contains_key(&(bucket.to_owned(), name.to_owned()))
        }

        /// Returns the number of objects currently stored across all buckets.
        pub fn stored_object_count(&self) -> usize {
            self.object_store
                .lock()
                .expect("fake agent lock poisoned")
                .len()
        }

        /// Records an object move between buckets in place of the object store.
        pub fn object_moved(&self, entry: String) {
            self.objects
                .lock()
                .expect("fake agent lock poisoned")
                .push(entry);
        }

        /// The object moves so far, as [`Self::object_moved`] recorded them.
        pub fn object_moves(&self) -> Vec<String> {
            self.objects
                .lock()
                .expect("fake agent lock poisoned")
                .clone()
        }

        /// The node's public seal key, made on first use, as the agent's first start makes it.
        pub fn seal_key(&self, node: &str) -> String {
            self.keys
                .lock()
                .expect("fake agent lock poisoned")
                .entry(node.to_owned())
                .or_insert_with(SealKey::generate)
                .public()
        }

        /// Opens what the Hub sealed to `node`, for a test that runs another part of that node itself.
        pub fn open_sealed(&self, node: &str, sealed: &str) -> Option<Vec<u8>> {
            let keys = self.keys.lock().expect("fake agent lock poisoned");
            keys.get(node)?.open_sealed(sealed).ok()
        }

        /// Holds every receipt, or (false) none.
        pub fn hold(&self, hold: bool) {
            self.hold.store(hold, Ordering::SeqCst);
            if !hold {
                self.hold_kinds
                    .lock()
                    .expect("fake agent lock poisoned")
                    .clear();
                self.hold_nth_kinds
                    .lock()
                    .expect("fake agent lock poisoned")
                    .clear();
            }
        }

        /// Holds the receipts of orders of `kind`, until `hold(false)`.
        pub fn hold_kind(&self, kind: &str) {
            self.hold_kinds
                .lock()
                .expect("fake agent lock poisoned")
                .push(kind.to_owned());
        }

        /// Holds the receipt of the `nth` (1-based) order of `kind`, until `hold(false)`.
        pub fn hold_nth_kind(&self, kind: &str, nth: usize) {
            self.hold_nth_kinds
                .lock()
                .expect("fake agent lock poisoned")
                .insert(kind.to_owned(), nth);
        }

        /// Every wire order received, before opening.
        pub fn wire_orders(&self) -> Vec<WireOrder> {
            self.wire.lock().expect("fake agent lock poisoned").clone()
        }

        /// Every order carried out, once each.
        pub fn runs(&self) -> Vec<Run> {
            self.runs.lock().expect("fake agent lock poisoned").clone()
        }

        /// The orders that came again and were answered from the journal.
        pub fn resent(&self) -> Vec<String> {
            self.resent
                .lock()
                .expect("fake agent lock poisoned")
                .clone()
        }

        /// Restores an order the agent journaled before a test Hub process stopped.
        pub fn restore_receipt(&self, receipt: super::Receipt, kind: &str) {
            self.journal
                .lock()
                .expect("fake agent lock poisoned")
                .insert(receipt.order, (kind.into(), receipt.result));
        }

        /// Drains receipts held while [`hold`] was set.
        pub fn drain_pending(&self) -> Vec<(String, super::Receipt)> {
            std::mem::take(&mut *self.pending.lock().expect("fake agent lock poisoned"))
        }

        /// Removes and returns one held receipt matching `order_id`, leaving others held.
        pub fn take_pending(&self, order_id: &str) -> Option<(String, super::Receipt)> {
            let mut pending = self.pending.lock().expect("fake agent lock poisoned");
            let pos = pending.iter().position(|(_, r)| r.order == order_id)?;
            Some(pending.remove(pos))
        }

        /// Waits for the fake agent to hold a receipt before a test releases it.
        pub async fn wait_for_held_receipt(&self) {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                self.receipt_held.notified(),
            )
            .await
            .expect("the fake agent received and held the order");
        }

        /// Number of receipts currently waiting to be released.
        pub fn pending_count(&self) -> usize {
            self.pending.lock().expect("fake agent lock poisoned").len()
        }

        /// Has `node` keep its firewall from snapshots and answer for it as such an agent does, starting from `firewall`.
        pub fn keep_firewall(&self, node: &str, firewall: crate::firewall::fake::Node) {
            self.firewalls
                .lock()
                .expect("fake agent lock poisoned")
                .insert(node.to_owned(), firewall);
        }

        /// Reads or changes the firewall `node` keeps.
        pub fn firewall<T>(
            &self,
            node: &str,
            with: impl FnOnce(&mut crate::firewall::fake::Node) -> T,
        ) -> T {
            let mut firewalls = self.firewalls.lock().expect("fake agent lock poisoned");
            with(firewalls.get_mut(node).expect("the node keeps a firewall"))
        }

        fn answer(&self, node: &str, kind: &str, params: &Value) -> ActionResult {
            let kept = self
                .firewalls
                .lock()
                .expect("fake agent lock poisoned")
                .get_mut(node)
                .and_then(|firewall| firewall.answer(kind, params));
            match kept {
                Some(Ok(output)) => ActionResult::success(uuid::Uuid::nil(), output),
                Some(Err(error)) => ActionResult::failure(uuid::Uuid::nil(), error),
                None => (self.answer)(node, kind, params),
            }
        }

        /// Answers one call as the agent's call server does: opens it with the node's key and runs [`Answer`] on its kind
        /// and params. A call takes no journal and is never held.
        pub(super) fn call<C: orbit_proto::rpc::Call>(
            &self,
            node: &str,
            request: &Order,
        ) -> Result<C::Reply, String> {
            let params = {
                let keys = self.keys.lock().expect("fake agent lock poisoned");
                let key = keys.get(node).expect("the node has a seal key");
                request
                    .open(node, key)
                    .expect("the call opens with the node's key")
            };
            self.wire
                .lock()
                .expect("fake agent lock poisoned")
                .push(WireOrder {
                    node: node.to_owned(),
                    order: request.clone(),
                });
            let outcome = self.answer(node, &request.kind, &params).into_result();
            self.runs
                .lock()
                .expect("fake agent lock poisoned")
                .push(Run {
                    node: node.to_owned(),
                    order: request.id.clone(),
                    kind: request.kind.clone(),
                    params: params.clone(),
                });
            // An answer written for orders (`{}`, `{"state": ...}`) is no reply; the call then gets an empty one.
            let output = outcome.map_err(|error| error.to_string())?;
            serde_json::from_value(output)
                .or_else(|_| serde_json::from_value(self.empty_reply(&request.kind, &params)))
                .map_err(|err| format!("no empty reply to {}: {err}", request.kind))
        }

        /// Takes one order; answers its result unless the agent holds receipts.
        pub(super) fn take(&self, node: &str, order: &Order) -> Option<ActionResult> {
            self.wire
                .lock()
                .expect("fake agent lock poisoned")
                .push(WireOrder {
                    node: node.to_owned(),
                    order: order.clone(),
                });
            let expired_probe = chrono::Utc::now() > order.expires_at;
            let mut journal = self.journal.lock().expect("fake agent lock poisoned");
            let result = if let Some((kind, done)) = journal.get(&order.id) {
                self.resent
                    .lock()
                    .expect("fake agent lock poisoned")
                    .push(order.id.clone());
                // As the agent: an id that ran as another kind is refused, never answered with that result.
                if *kind == order.kind {
                    done.clone()
                } else {
                    ActionResult::failure(
                        uuid::Uuid::nil(),
                        format!(
                            "order {} already ran as {kind}; refused as {}",
                            order.id, order.kind
                        ),
                    )
                }
            } else if expired_probe {
                ActionResult::failure(uuid::Uuid::nil(), "order expired before the node ran it")
            } else {
                let params = {
                    let keys = self.keys.lock().expect("fake agent lock poisoned");
                    let key = keys.get(node).expect("the node has a seal key");
                    order
                        .open(node, key)
                        .expect("the order opens with the node's key")
                };
                let done = self.answer(node, &order.kind, &params);
                self.runs
                    .lock()
                    .expect("fake agent lock poisoned")
                    .push(Run {
                        node: node.to_owned(),
                        order: order.id.clone(),
                        kind: order.kind.clone(),
                        params,
                    });
                journal.insert(order.id.clone(), (order.kind.clone(), done.clone()));
                done
            };
            let nth_held = self
                .hold_nth_kinds
                .lock()
                .expect("fake agent lock poisoned")
                .get(&order.kind)
                .is_some_and(|&nth| {
                    self.runs
                        .lock()
                        .expect("fake agent lock poisoned")
                        .iter()
                        .filter(|r| r.kind == order.kind)
                        .count()
                        >= nth
                });
            let held = !expired_probe
                && (self.hold.load(Ordering::SeqCst)
                    || self
                        .hold_kinds
                        .lock()
                        .expect("fake agent lock poisoned")
                        .contains(&order.kind)
                    || nth_held);
            if held {
                self.pending
                    .lock()
                    .expect("fake agent lock poisoned")
                    .push((
                        node.to_owned(),
                        super::Receipt {
                            order: order.id.clone(),
                            result,
                        },
                    ));
                self.receipt_held.notify_one();
                None
            } else {
                Some(result)
            }
        }
    }
}

/// The client URL a test's `nats-server` listens on. The server runs with port `-1`, so it binds a port of its own
/// choosing, and with `ports_file_dir` set to `dir`, where it writes the ports it bound once it listens. A port picked
/// in the test and freed before the server binds it could be taken by another test meanwhile.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn nats_test_url(dir: &std::path::Path) -> String {
    nats_test_ports(dir).await["nats"][0]
        .as_str()
        .expect("nats-server reports its bound NATS URL")
        .to_owned()
}

/// The ports file also reports the WebSocket listener when the test enables it.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn nats_test_ports(dir: &std::path::Path) -> serde_json::Value {
    for _ in 0..100 {
        let ports = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .find(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "ports")
            });
        if let Some(ports) = ports
            && let Ok(bytes) = std::fs::read(ports.path())
            && let Ok(ports) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && ports["nats"][0].is_string()
        {
            return ports;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nats-server wrote no ports file in {}", dir.display());
}

#[cfg(any(test, feature = "test-fixtures"))]
pub mod test_nats {
    /// A `nats-server -js` on a port it picks for one test, stopped when dropped.
    pub struct Nats {
        child: std::process::Child,
        url: String,
        _store: tempfile::TempDir,
    }

    impl Nats {
        pub async fn start() -> Self {
            Self::start_with("").await
        }

        /// [`Self::start`] with `config` as its config file.
        pub async fn start_with(config: &str) -> Self {
            let bin = std::env::var("ORBIT_TEST_NATS_SERVER")
                .expect("set ORBIT_TEST_NATS_SERVER to the test binary");
            let store = tempfile::tempdir().expect("create a NATS fixture directory");
            let ports = store.path().join("ports");
            std::fs::create_dir(&ports).expect("create the ports directory");
            let file = store.path().join("nats.conf");
            std::fs::write(&file, config).expect("write the NATS config");
            let child = std::process::Command::new(bin)
                .arg("-c")
                .arg(file)
                .args(["-js", "-a", "127.0.0.1", "-p", "-1", "-sd"])
                .arg(store.path().join("store"))
                .arg("--ports_file_dir")
                .arg(&ports)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn the test NATS server");
            let mut nats = Self {
                child,
                url: String::new(),
                _store: store,
            };
            nats.url = super::nats_test_url(&ports).await;
            nats
        }

        pub async fn connect(&self) -> async_nats::Client {
            async_nats::connect(&self.url)
                .await
                .expect("connect to the test NATS server")
        }

        /// [`Self::connect`] as `user` of the config, whose password is its name.
        pub async fn connect_as(&self, user: &str) -> async_nats::Client {
            async_nats::ConnectOptions::with_user_and_password(user.into(), user.into())
                .connect(&self.url)
                .await
                .expect("connect to the test NATS server")
        }
    }

    impl Drop for Nats {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{test_nats::Nats, *};
    use serde_json::json;

    /// Cleaning up after a node skips what the broker says is not there. A lookup it does not answer, as on a busy
    /// broker, may hide a bucket, so it fails and is repeated.
    #[test]
    fn only_the_brokers_own_answer_makes_a_bucket_missing() {
        use jetstream::context::{GetStreamError, GetStreamErrorKind};
        let answered = |code: u64| {
            let error = json!({"code": 404, "err_code": code, "description": "d"});
            let error: jetstream::Error = serde_json::from_value(error).unwrap();
            missing_stream(&GetStreamError::new(GetStreamErrorKind::JetStream(error)))
        };
        assert!(answered(10059), "stream not found");
        assert!(!answered(10008), "JetStream temporarily unavailable");
        assert!(!missing_stream(&GetStreamError::new(
            GetStreamErrorKind::Request
        )));
    }

    fn nak(verdict: &Verdict) -> Option<Duration> {
        match verdict {
            Verdict::Nak(delay) => Some(*delay),
            _ => None,
        }
    }

    /// A queued or running Operation keeps its receipt; an ended or missing one drops it; a
    /// database error never drops it.
    #[test]
    fn a_receipts_fate_follows_its_operation_and_never_drops_on_a_read_error() {
        use crate::db::Status;
        let of = |status: Result<Option<Status>, &str>| ReceiptFate::of("op.0", status);
        assert_eq!(of(Ok(Some(Status::Queued))), ReceiptFate::Keep);
        assert_eq!(of(Ok(Some(Status::Running))), ReceiptFate::Keep);
        for ended in [Status::Succeeded, Status::Failed, Status::Cancelled] {
            assert_eq!(of(Ok(Some(ended))), ReceiptFate::Drop, "{ended:?}");
        }
        assert_eq!(of(Ok(None)), ReceiptFate::Drop);
        assert_eq!(of(Err("database is locked")), ReceiptFate::Retry);
    }

    /// An unclaimed receipt whose Operation is open or unreadable goes back to the stream (nak);
    /// only an ended or missing Operation acknowledges and drops it.
    #[test]
    fn an_unclaimed_receipt_is_dropped_only_for_an_ended_operation() {
        let keep = verdict(Delivery::Unclaimed, Some(ReceiptFate::Keep), 1);
        assert_eq!(nak(&keep), Some(UNCLAIMED_RETRY));
        let retry = verdict(Delivery::Unclaimed, Some(ReceiptFate::Retry), 1);
        assert_eq!(nak(&retry), Some(UNCLAIMED_RETRY));
        assert_eq!(
            verdict(Delivery::Unclaimed, Some(ReceiptFate::Drop), 1),
            Verdict::Ack
        );
        assert!(matches!(
            verdict(Delivery::Unclaimed, None, 1),
            Verdict::Nak(_)
        ));
        assert_eq!(verdict(Delivery::Taken, None, 1), Verdict::Ack);
        assert_eq!(verdict(Delivery::WrongNode, None, 1), Verdict::Term);
    }

    /// A receipt whose Operation stays unreadable comes back less and less often, at most every
    /// [`TRANSIENT_RETRY_MAX`].
    #[test]
    fn a_read_error_backs_off() {
        let wait = |delivered| {
            nak(&verdict(
                Delivery::Unclaimed,
                Some(ReceiptFate::Retry),
                delivered,
            ))
        };
        assert_eq!(wait(0), Some(Duration::from_secs(2)));
        assert_eq!(wait(1), Some(Duration::from_secs(2)));
        assert_eq!(wait(2), Some(Duration::from_secs(4)));
        assert_eq!(wait(3), Some(Duration::from_secs(8)));
        assert_eq!(wait(6), Some(TRANSIENT_RETRY_MAX));
        assert_eq!(wait(i64::MAX), Some(TRANSIENT_RETRY_MAX));
    }

    #[tokio::test]
    async fn receipts_reach_only_the_waiter_of_their_node() {
        let client = async_nats::ConnectOptions::new()
            .retry_on_initial_connect()
            .connect("nats://127.0.0.1:1")
            .await
            .unwrap();
        let bus = Bus::new(client, "orbit");
        let rx = bus.wait_for("a", "op.0");
        let receipt = |order: &str| Receipt {
            order: order.into(),
            result: ActionResult::success(uuid::Uuid::nil(), json!({"ok": 1})),
        };
        assert!(matches!(
            bus.deliver("b", receipt("op.0")),
            Delivery::WrongNode
        ));
        assert!(matches!(
            bus.deliver("a", receipt("op.9")),
            Delivery::Unclaimed
        ));
        assert!(matches!(bus.deliver("a", receipt("op.0")), Delivery::Taken));
        assert_eq!(rx.await.unwrap().output, json!({"ok": 1}));
        assert!(matches!(
            bus.deliver("a", receipt("op.0")),
            Delivery::Unclaimed
        ));
    }

    /// The agent's order loop on a real JetStream, cut to what dedup touches: a results journal,
    /// a receipt without a message id for each delivery, and the order acknowledged after its receipt is stored.
    async fn journal_agent(
        client: async_nats::Client,
        prefix: &str,
        node: &str,
        runs: std::sync::Arc<Mutex<Vec<String>>>,
        resent: std::sync::Arc<Mutex<Vec<String>>>,
    ) {
        let js = jetstream::new(client);
        let consumer: jetstream::consumer::PullConsumer = js
            .get_consumer_from_stream(stream::node_consumer(node), stream::orders(prefix))
            .await
            .unwrap();
        let mut messages = consumer.messages().await.unwrap();
        let mut journal = HashMap::new();
        while let Some(Ok(message)) = messages.next().await {
            let order: Order = serde_json::from_slice(&message.payload).unwrap();
            let fresh = !journal.contains_key(&order.id);
            if fresh {
                runs.lock().unwrap().push(order.id.clone());
                let done = ActionResult::success(uuid::Uuid::nil(), json!({"ran": order.id}));
                journal.insert(order.id.clone(), done);
            } else {
                resent.lock().unwrap().push(order.id.clone());
            }
            let receipt = Receipt {
                order: order.id.clone(),
                result: journal[&order.id].clone(),
            };
            let body = serde_json::to_vec(&receipt).unwrap();
            let subject = subject::receipts(prefix, node);
            js.publish(subject, body.into())
                .await
                .unwrap()
                .await
                .unwrap();
            message.double_ack().await.unwrap();
        }
    }

    /// A Hub process: its bus on a new connection, with its receipts router running.
    async fn hub(nats: &Nats, prefix: &str) -> (std::sync::Arc<Bus>, tokio::task::JoinHandle<()>) {
        let bus = std::sync::Arc::new(Bus::new(nats.connect().await, prefix));
        let receipts = bus.setup().await.unwrap();
        let router = std::sync::Arc::clone(&bus);
        let routing = tokio::spawn(async move {
            let _ = router
                .route_receipts(receipts, |_| async { ReceiptFate::Keep })
                .await;
        });
        (bus, routing)
    }

    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_step_sent_again_after_a_quick_restart_is_answered_from_the_journal() {
        let nats = Nats::start().await;
        let (prefix, node) = ("orbit", "n1");
        let key = orbit_proto::seal::SealKey::generate();
        let order = Order::sealed(
            "op-1.0".into(),
            "instance.deploy".into(),
            node,
            &json!({}),
            chrono::Utc::now() + chrono::Duration::minutes(5),
            &key.public(),
        )
        .unwrap();

        let (first, routing) = hub(&nats, prefix).await;
        first.ensure_node(node).await.unwrap();
        let runs = std::sync::Arc::default();
        let resent = std::sync::Arc::default();
        tokio::spawn(journal_agent(
            nats.connect().await,
            prefix,
            node,
            std::sync::Arc::clone(&runs),
            std::sync::Arc::clone(&resent),
        ));
        let done = first
            .send(node, &order, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(done.output, json!({"ran": "op-1.0"}));

        // The Hub restarts well within the duplicate window; the resumed job sends its step
        // again under the same order id.
        routing.abort();
        drop(first);
        let (second, _routing) = hub(&nats, prefix).await;
        let again = second
            .send(node, &order, Duration::from_secs(10))
            .await
            .expect("the resent order reaches the agent");
        assert_eq!(again.output, json!({"ran": "op-1.0"}));
        assert_eq!(*runs.lock().unwrap(), ["op-1.0"], "the action ran once");
        assert_eq!(
            *resent.lock().unwrap(),
            ["op-1.0"],
            "the journal answered the resend"
        );
    }

    /// Stores a receipt of `order` from node `beast`, as its agent does.
    async fn store_receipt(js: &jetstream::Context, order: &str) {
        let receipt = Receipt {
            order: order.into(),
            result: ActionResult::success(uuid::Uuid::nil(), json!({"ran": order})),
        };
        js.publish(
            subject::receipts("orbit", "beast"),
            serde_json::to_vec(&receipt).unwrap().into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
    }

    /// Another node uses an order's id as its `Nats-Msg-Id` first, and the agent's own receipt is stored twice, as after
    /// a lost store confirmation. The waiting job gets the agent's result once. The repeat finds no waiter: it stays
    /// while the Operation runs, leaves the stream once it ended, and never ends the router.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_repeated_receipt_is_taken_once_and_a_forged_message_id_suppresses_none() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let nats = Nats::start().await;
        let js = jetstream::new(nats.connect().await);
        let bus = std::sync::Arc::new(Bus::new(nats.connect().await, "orbit"));
        let consumer = bus.setup().await.unwrap();
        let mut result = bus.wait_for("beast", "op.0");

        let forged = Receipt {
            order: "op.0".into(),
            result: ActionResult::success(uuid::Uuid::nil(), json!({"ran": "forged"})),
        };
        let mut headers = async_nats::HeaderMap::new();
        headers.insert("Nats-Msg-Id", "op.0");
        js.publish_with_headers(
            subject::receipts("orbit", "other"),
            headers,
            serde_json::to_vec(&forged).unwrap().into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
        for _ in 0..2 {
            store_receipt(&js, "op.0").await;
        }
        let stored = async || {
            let mut receipts = js.get_stream(stream::receipts("orbit")).await.unwrap();
            receipts.info().await.unwrap().state.messages
        };
        assert_eq!(stored().await, 3);

        let (ended, asked) = (
            std::sync::Arc::new(AtomicBool::new(false)),
            std::sync::Arc::new(AtomicUsize::new(0)),
        );
        let router = std::sync::Arc::clone(&bus);
        let (over, count) = (std::sync::Arc::clone(&ended), std::sync::Arc::clone(&asked));
        let routing = tokio::spawn(async move {
            router
                .route_receipts(consumer, |order| {
                    assert_eq!(order, "op.0");
                    count.fetch_add(1, Ordering::SeqCst);
                    let fate = if over.load(Ordering::SeqCst) {
                        ReceiptFate::Drop
                    } else {
                        ReceiptFate::Keep
                    };
                    async move { fate }
                })
                .await
        });
        let taken = tokio::time::timeout(Duration::from_secs(10), &mut result)
            .await
            .expect("the agent's receipt arrives")
            .unwrap();
        assert_eq!(taken.output, json!({"ran": "op.0"}));
        let until = async |done: &dyn Fn(u64) -> bool| {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !done(stored().await) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the receipts settle");
        };
        until(&|left| left == 1 && asked.load(Ordering::SeqCst) > 0).await;
        ended.store(true, Ordering::SeqCst);
        until(&|left| left == 0).await;
        assert!(!routing.is_finished());
        routing.abort();
    }

    /// The rename of the receipts consumer, on a fleet whose former Hub left one receipt delivered but unsettled and one
    /// undelivered. The new Hub reads on under the former name, so that Hub can still take over again. The handover then
    /// moves every unsettled receipt and no settled one, with one consumer on the work queue at any time, and back.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_receipts_move_to_the_renamed_consumer_without_loss_or_a_second_claim() {
        let nats = Nats::start().await;
        let js = jetstream::new(nats.connect().await);
        let receipts = js
            .create_stream(js_stream::Config {
                name: stream::receipts("orbit"),
                subjects: vec![subject::receipts_all("orbit")],
                retention: js_stream::RetentionPolicy::WorkQueue,
                ..Default::default()
            })
            .await
            .unwrap();
        let former = receipts_consumer(&receipts, stream::LEGACY_HUB_RECEIPTS)
            .await
            .unwrap();
        // Why the former name stays until no release can switch back.
        receipts_consumer(&receipts, stream::HUB_RECEIPTS)
            .await
            .expect_err("a work queue takes one consumer");
        for order in ["op.in-flight", "op.waiting"] {
            store_receipt(&js, order).await;
        }
        let mut delivered = former.fetch().max_messages(1).messages().await.unwrap();
        let in_flight = delivered.next().await;
        assert!(in_flight.unwrap().is_ok(), "delivered and never settled");

        let bus = std::sync::Arc::new(Bus::new(nats.connect().await, "orbit"));
        let consumer = bus.setup().await.unwrap();
        assert_eq!(consumer.cached_info().name, stream::LEGACY_HUB_RECEIPTS);
        let unclaimed = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (router, log) = (
            std::sync::Arc::clone(&bus),
            std::sync::Arc::clone(&unclaimed),
        );
        let routing = tokio::spawn(async move {
            router
                .route_receipts(consumer, |order| {
                    log.lock().unwrap().push(order);
                    async { ReceiptFate::Keep }
                })
                .await
        });
        let taken = async |order: &str| {
            let result = bus.wait_for("beast", order);
            tokio::time::timeout(Duration::from_secs(10), result)
                .await
                .expect("the receipt arrives")
                .unwrap()
                .output
        };
        let consumers = async || {
            let names = receipts.consumer_names();
            names.map(Result::unwrap).collect::<Vec<_>>().await
        };
        assert_eq!(taken("op.waiting").await, json!({"ran": "op.waiting"}));
        assert_eq!(consumers().await, [stream::LEGACY_HUB_RECEIPTS]);

        // Settled right before the move: its acknowledgement is still on the way.
        let settled = bus.wait_for("beast", "op.settled");
        store_receipt(&js, "op.settled").await;
        settled.await.unwrap();
        unclaimed.lock().unwrap().clear();
        bus.read_receipts_from(stream::HUB_RECEIPTS).await.unwrap();
        assert_eq!(consumers().await, [stream::HUB_RECEIPTS]);
        assert_eq!(taken("op.in-flight").await, json!({"ran": "op.in-flight"}));
        store_receipt(&js, "op.later").await;
        assert_eq!(taken("op.later").await, json!({"ran": "op.later"}));

        // Back for a Hub from before the rename, with nothing settled yet in this turn's queue.
        store_receipt(&js, "op.kept").await;
        bus.read_receipts_from(stream::LEGACY_HUB_RECEIPTS)
            .await
            .unwrap();
        assert_eq!(consumers().await, [stream::LEGACY_HUB_RECEIPTS]);
        assert_eq!(taken("op.kept").await, json!({"ran": "op.kept"}));
        for order in ["op.waiting", "op.settled"] {
            assert!(
                !unclaimed.lock().unwrap().iter().any(|seen| seen == order),
                "{order} came a second time"
            );
        }
        assert!(!routing.is_finished());

        // A Hub that stopped between the two steps left no consumer: the next one starts on the present name.
        routing.abort();
        receipts
            .delete_consumer(stream::LEGACY_HUB_RECEIPTS)
            .await
            .unwrap();
        let next = Bus::new(nats.connect().await, "orbit");
        let consumer = next.setup().await.unwrap();
        assert_eq!(consumer.cached_info().name, stream::HUB_RECEIPTS);
    }

    /// A broker that does not answer the deletion in time: the handover fails, the caller learns it, and the router goes on
    /// with the former consumer. When the broker carries the deletion out after all, the router takes the present one.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_handover_the_broker_does_not_answer_never_ends_the_receipt_router() {
        // A refused request is never answered, so it times out like one a busy broker drops.
        let nats = Nats::start_with(&format!(
            r#"authorization {{ users: [
                {{ user: admin, password: admin }}
                {{ user: hub, password: hub, permissions: {{ publish: {{
                    allow: ">", deny: "$JS.API.CONSUMER.DELETE.ORBIT_RECEIPTS.{}" }} }} }}
            ] }}"#,
            stream::LEGACY_HUB_RECEIPTS
        ))
        .await;
        let js = jetstream::new(nats.connect_as("admin").await);
        let bus = std::sync::Arc::new(Bus::new(nats.connect_as("hub").await, "orbit"));
        bus.setup().await.unwrap();
        let receipts = js.get_stream(stream::receipts("orbit")).await.unwrap();
        receipts
            .delete_consumer(stream::HUB_RECEIPTS)
            .await
            .unwrap();
        receipts_consumer(&receipts, stream::LEGACY_HUB_RECEIPTS)
            .await
            .unwrap();
        let consumer = bus.setup().await.unwrap();
        let router = std::sync::Arc::clone(&bus);
        let routing = tokio::spawn(async move {
            router
                .route_receipts(consumer, |_| async { ReceiptFate::Keep })
                .await
        });
        let takes = async |order: &str| {
            let result = bus.wait_for("beast", order);
            store_receipt(&js, order).await;
            tokio::time::timeout(Duration::from_secs(20), result)
                .await
                .expect("the receipt arrives")
                .unwrap();
        };
        let consumers = async || {
            let names = receipts.consumer_names();
            names.map(Result::unwrap).collect::<Vec<_>>().await
        };
        takes("op.before").await;

        let refused = bus.read_receipts_from(stream::HUB_RECEIPTS).await;
        assert!(refused.unwrap_err().contains("could not be moved"));
        assert!(!routing.is_finished());
        assert_eq!(consumers().await, [stream::LEGACY_HUB_RECEIPTS]);
        takes("op.after-failure").await;

        receipts
            .delete_consumer(stream::LEGACY_HUB_RECEIPTS)
            .await
            .unwrap();
        takes("op.after-late-deletion").await;
        assert_eq!(consumers().await, [stream::HUB_RECEIPTS]);
        bus.read_receipts_from(stream::HUB_RECEIPTS).await.unwrap();
        assert!(!routing.is_finished());
        routing.abort();
    }

    struct FakeReceipt {
        subject: String,
        payload: Vec<u8>,
        delivered: i64,
        acks: orbit_proto::jetstream::testing::Recorder,
    }

    impl Acknowledge for FakeReceipt {
        async fn acknowledge(
            &self,
            kind: async_nats::jetstream::AckKind,
        ) -> Result<(), async_nats::Error> {
            self.acks.acknowledge(kind).await
        }

        async fn acknowledge_confirmed(&self) -> Result<(), async_nats::Error> {
            self.acks.acknowledge_confirmed().await
        }
    }

    impl ReceiptDelivery for FakeReceipt {
        fn subject(&self) -> &str {
            &self.subject
        }

        fn payload(&self) -> &[u8] {
            &self.payload
        }

        fn delivered(&self) -> i64 {
            self.delivered
        }
    }

    type FakeReceiptStream =
        futures::stream::Iter<std::vec::IntoIter<Result<FakeReceipt, &'static str>>>;

    struct ScriptedReceiptOpener {
        streams: std::collections::VecDeque<Result<FakeReceiptStream, &'static str>>,
    }

    impl orbit_proto::jetstream::StreamOpener for ScriptedReceiptOpener {
        type Message = FakeReceipt;
        type Error = &'static str;
        type Stream = FakeReceiptStream;

        fn open(&mut self) -> orbit_proto::jetstream::OpenFuture<Self::Stream, Self::Error> {
            let next = self.streams.pop_front().unwrap_or(Err("consumer deleted"));
            Box::pin(async move { next })
        }

        fn classify(&self, error: &Self::Error) -> orbit_proto::jetstream::PullFailure {
            orbit_proto::jetstream::classify_status_text(error)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn route_receipts_recovers_from_transient_pull_errors_and_settles_each_verdict() {
        use orbit_proto::jetstream::testing::{Recorder, Sent};
        use orbit_proto::jetstream::{PullBackoff, ResilientPullStream};

        let client = async_nats::ConnectOptions::new()
            .retry_on_initial_connect()
            .connect("nats://127.0.0.1:1")
            .await
            .unwrap();
        let bus = Bus::new(client, "orbit");
        let waiter = bus.wait_for("a", "op.taken");
        let _wrong_waiter = bus.wait_for("a", "op.wrong");

        let make = |subject: &str, payload: Vec<u8>| {
            let acks = Recorder::default();
            let delivery = FakeReceipt {
                subject: subject.into(),
                payload,
                delivered: 1,
                acks: acks.clone(),
            };
            (delivery, acks)
        };
        let receipt_bytes = |order: &str| {
            serde_json::to_vec(&Receipt {
                order: order.into(),
                result: ActionResult::success(uuid::Uuid::nil(), json!({"ok": true})),
            })
            .unwrap()
        };

        let (bad_subject, bad_subject_acks) = make("unrelated.subject", b"{}".to_vec());
        let (bad_json, bad_json_acks) = make("orbit.agent.a.receipts", b"{bad".to_vec());
        let (wrong_node, wrong_node_acks) =
            make("orbit.agent.b.receipts", receipt_bytes("op.wrong"));
        let (unclaimed, unclaimed_acks) =
            make("orbit.agent.a.receipts", receipt_bytes("op.unclaimed"));
        let (taken, taken_acks) = make("orbit.agent.a.receipts", receipt_bytes("op.taken"));

        let opener = ScriptedReceiptOpener {
            streams: std::collections::VecDeque::from([
                Err("request timed out"),
                Ok(futures::stream::iter(vec![
                    Ok(bad_subject),
                    Ok(bad_json),
                    Err("missed idle heartbeat"),
                ])),
                Ok(futures::stream::iter(vec![
                    Ok(wrong_node),
                    Ok(unclaimed),
                    Err("no responders"),
                ])),
                Ok(futures::stream::iter(vec![
                    Ok(taken),
                    Err("consumer deleted"),
                ])),
            ]),
        };
        let stream = ResilientPullStream::new(
            opener,
            PullBackoff::new(Duration::from_millis(50), Duration::from_millis(200)),
        );
        let err = bus
            .route_receipt_stream(stream, |_| async { ReceiptFate::Keep })
            .await
            .map(drop)
            .unwrap_err();
        assert!(err.to_string().contains("consumer deleted"), "{err:#}");
        assert_eq!(bad_subject_acks.sent(), [Sent::Term]);
        assert_eq!(bad_json_acks.sent(), [Sent::Term]);
        assert_eq!(wrong_node_acks.sent(), [Sent::Term]);
        assert_eq!(unclaimed_acks.sent(), [Sent::Nak(Some(UNCLAIMED_RETRY))]);
        assert_eq!(taken_acks.sent(), [Sent::Ack]);
        assert_eq!(waiter.await.unwrap().output, json!({"ok": true}));
    }

    #[test]
    fn jittered_backoff_stays_within_bounded_window() {
        for base in [
            Duration::from_millis(250),
            Duration::from_millis(500),
            Duration::from_secs(1),
            Duration::from_secs(2),
        ] {
            let max = base + Duration::from_millis((base.as_millis() / 4) as u64);
            for _ in 0..64 {
                let actual = jittered_backoff(base);
                assert!(
                    actual >= base && actual <= max,
                    "base={base:?} actual={actual:?} max={max:?}"
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_responders_retries_with_exponential_backoff_and_succeeds_when_responder_returns() {
        let start = tokio::time::Instant::now();
        let mut attempt_times = Vec::new();
        let mut seen_waits = Vec::new();
        let mut attempts = 0usize;

        let answer = retry_no_responders(
            Duration::from_secs(30),
            NO_RESPONDERS_RETRY_BUDGET,
            |base| base,
            |remaining| {
                attempts += 1;
                attempt_times.push(start.elapsed());
                seen_waits.push(remaining);
                async move {
                    if attempts < 5 {
                        Err(rpc::CallError::NoResponders)
                    } else {
                        Ok(rpc::Answer::Ok("resubscribed"))
                    }
                }
            },
        )
        .await;

        assert_eq!(answer, Ok(rpc::Answer::Ok("resubscribed")));
        assert_eq!(attempts, 5);
        assert_eq!(
            attempt_times,
            vec![
                Duration::ZERO,
                Duration::from_millis(250),
                Duration::from_millis(750),
                Duration::from_millis(1_750),
                Duration::from_millis(3_750),
            ]
        );
        assert_eq!(
            seen_waits,
            vec![
                Duration::from_secs(30),
                Duration::from_millis(29_750),
                Duration::from_millis(29_250),
                Duration::from_millis(28_250),
                Duration::from_millis(26_250),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn no_responders_respects_retry_budget_and_never_exceeds_caller_timeout() {
        // Case A: retry_budget (15 s) caps retries even when caller timeout is 30 s.
        let start = tokio::time::Instant::now();
        let mut attempts = 0usize;
        let err = retry_no_responders::<(), _, _>(
            Duration::from_secs(30),
            NO_RESPONDERS_RETRY_BUDGET,
            |base| base,
            |_| {
                attempts += 1;
                async { Err(rpc::CallError::NoResponders) }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err, rpc::CallError::NoResponders);
        assert_eq!(start.elapsed(), NO_RESPONDERS_RETRY_BUDGET);
        assert!(
            attempts > 5,
            "should retry multiple times within 15s budget"
        );

        // Case B: caller timeout (1200 ms) caps retries even when retry_budget is 15 s.
        let start = tokio::time::Instant::now();
        let mut short_attempts = 0usize;
        let err = retry_no_responders::<(), _, _>(
            Duration::from_millis(1_200),
            NO_RESPONDERS_RETRY_BUDGET,
            |base| base,
            |_| {
                short_attempts += 1;
                async { Err(rpc::CallError::NoResponders) }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err, rpc::CallError::NoResponders);
        assert_eq!(start.elapsed(), Duration::from_millis(1_200));
        assert_eq!(short_attempts, 3);

        // Case C: zero retry budget fails fast on the first attempt with zero sleep.
        let start = tokio::time::Instant::now();
        let mut zero_attempts = 0usize;
        let err = retry_no_responders::<(), _, _>(
            Duration::from_secs(30),
            Duration::ZERO,
            |base| base,
            |_| {
                zero_attempts += 1;
                async { Err(rpc::CallError::NoResponders) }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err, rpc::CallError::NoResponders);
        assert_eq!(zero_attempts, 1);
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn no_responders_never_retries_timeouts_failures_or_agent_errors() {
        for expected in [
            Err(rpc::CallError::TimedOut),
            Err(rpc::CallError::Failed("transport broken".into())),
            Ok(rpc::Answer::<&str>::Error(
                "process.not_found: missing".into(),
            )),
        ] {
            let start = tokio::time::Instant::now();
            let mut attempts = 0usize;
            let outcome = retry_no_responders(
                Duration::from_secs(30),
                NO_RESPONDERS_RETRY_BUDGET,
                |base| base,
                |_| {
                    attempts += 1;
                    let expected = expected.clone();
                    async move { expected }
                },
            )
            .await;
            assert_eq!(outcome, expected);
            assert_eq!(attempts, 1, "must never retry non-NoResponders outcome");
            assert_eq!(start.elapsed(), Duration::ZERO);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_responders_retry_cancels_cleanly_mid_backoff() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&attempts);
        let call = retry_no_responders::<(), _, _>(
            Duration::from_secs(30),
            NO_RESPONDERS_RETRY_BUDGET,
            |base| base,
            move |_| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Err(rpc::CallError::NoResponders) }
            },
        );
        let cancelled = tokio::select! {
            _ = call => false,
            () = tokio::time::sleep(Duration::from_millis(100)) => true,
        };
        assert!(
            cancelled,
            "select must cancel retry while parked in backoff"
        );
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_call_retrying_succeeds_when_responder_subscribes_mid_window() {
        let nats = Nats::start().await;
        let bus = Bus::new(nats.connect().await, "orbit");
        let key = orbit_proto::seal::SealKey::generate();
        let recipient = key.public();
        let responder_client = nats.connect().await;
        let responder_key = std::sync::Arc::new(key);

        struct StubHandler;
        impl rpc::Handler for StubHandler {
            fn process_logs(
                &self,
                call: rpc::ProcessLogs,
            ) -> Result<rpc::ProcessLogsReply, String> {
                Ok(rpc::ProcessLogsReply {
                    unit: call.name,
                    output: "hello after swap".into(),
                })
            }
            fn schedule_logs(
                &self,
                _: rpc::ScheduleLogs,
            ) -> Result<rpc::ScheduleLogsReply, String> {
                unreachable!()
            }
            fn tool_scan(&self, _: rpc::ToolScan) -> Result<rpc::ToolScanReply, String> {
                unreachable!()
            }
            fn database_tables(&self, _: rpc::DatabaseTables) -> Result<rpc::TableNames, String> {
                unreachable!()
            }
            fn database_schema(&self, _: rpc::DatabaseSchema) -> Result<rpc::SchemaTables, String> {
                unreachable!()
            }
            fn database_query(&self, _: rpc::DatabaseQuery) -> Result<rpc::QueryRows, String> {
                unreachable!()
            }
        }

        let server = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            let _ = rpc::serve(
                responder_client,
                "orbit",
                "n1",
                responder_key,
                std::sync::Arc::new(StubHandler),
            )
            .await;
        });

        let reply = bus
            .call_retrying(
                "n1",
                &recipient,
                &rpc::ProcessLogs {
                    process_id: 1,
                    name: "worker".into(),
                    instance_id: None,
                    production: false,
                    runtime: rpc::ProcessRuntime::Systemd,
                    lines: 10,
                },
                Duration::from_secs(5),
                NO_RESPONDERS_RETRY_BUDGET,
            )
            .await
            .expect("RPC succeeds once responder subscribes within retry window");
        assert_eq!(reply.output, "hello after swap");
        server.abort();
    }
}

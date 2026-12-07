//! The Gateway on NATS JetStream (Orbit's ADR 0271, without signed orders or the receipt plan).
//! An action is one order on the node's subject of the orders stream; the agent answers with one
//! receipt on the receipts stream. Both streams keep a message until it is acknowledged, so an
//! order waits for a node that is down and a receipt waits for a Gateway that restarts.
//!
//! The Gateway reads every receipt through one durable consumer and hands it to the job waiting
//! for that order. A receipt nobody waits for yet, because the Gateway restarted and the job of
//! its running Operation has not asked again, goes back to the stream and comes again shortly.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use async_nats::jetstream::{self, AckKind, consumer, stream as js_stream};
use futures::StreamExt as _;
use orbit_proto::{ActionResult, Order, Receipt, stream, subject};
use tokio::sync::oneshot;

/// How long the stream keeps an order no agent pulled.
const ORDER_AGE: Duration = Duration::from_secs(24 * 3600);
/// How long a pulled order may go without an acknowledgement or a progress acknowledgement
/// before JetStream sends it again.
const ACK_WAIT: Duration = Duration::from_secs(30);
/// How soon a send tries again to store an order NATS did not take.
const STORE_RETRY: Duration = Duration::from_secs(1);
/// When a receipt nobody waits for comes back.
const UNCLAIMED_RETRY: Duration = Duration::from_secs(2);

struct Waiter {
    node: String,
    tx: oneshot::Sender<ActionResult>,
}

/// The Gateway's end of the orders and receipts streams.
pub struct Bus {
    js: jetstream::Context,
    prefix: String,
    waiters: Mutex<HashMap<String, Waiter>>,
    consumers: Mutex<HashSet<String>>,
    /// Tests: the agent that takes every order in place of JetStream.
    #[cfg(test)]
    agent: Option<std::sync::Arc<fake::Agent>>,
}

impl Bus {
    pub fn new(client: async_nats::Client, prefix: &str) -> Self {
        Self {
            js: jetstream::new(client),
            prefix: prefix.to_owned(),
            waiters: Mutex::default(),
            consumers: Mutex::default(),
            #[cfg(test)]
            agent: None,
        }
    }

    /// Tests: `agent` takes every order this bus stores and answers it at once.
    #[cfg(test)]
    pub fn with_agent(mut self, agent: std::sync::Arc<fake::Agent>) -> Self {
        self.agent = Some(agent);
        self
    }

    /// Tests: the agent [`Bus::with_agent`] set.
    #[cfg(test)]
    pub fn agent(&self) -> Option<&std::sync::Arc<fake::Agent>> {
        self.agent.as_ref()
    }

    /// Makes the orders and receipts streams and the Gateway's receipts consumer, or keeps them.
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
        let receipts = self
            .js
            .get_or_create_stream(work_queue(
                stream::receipts(&self.prefix),
                subject::receipts_all(&self.prefix),
            ))
            .await
            .map_err(|e| anyhow::anyhow!("receipts stream: {e}"))?;
        receipts
            .get_or_create_consumer(
                stream::GATEWAY_RECEIPTS,
                consumer::pull::Config {
                    durable_name: Some(stream::GATEWAY_RECEIPTS.into()),
                    ack_policy: consumer::AckPolicy::Explicit,
                    ack_wait: ACK_WAIT,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| anyhow::anyhow!("receipts consumer: {e}"))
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

    /// Publishes `order` to `node` and waits up to `wait` for its receipt.
    pub async fn send(
        &self,
        node: &str,
        order: &Order,
        wait: Duration,
    ) -> Result<ActionResult, String> {
        let deadline = tokio::time::Instant::now() + wait;
        let rx = self.wait_for(node, &order.id);
        let _forget = Forget(self, &order.id);
        // While the Gateway cannot reach NATS the order is not stored yet; it keeps trying until
        // the action's deadline, as a request waited for its answer.
        loop {
            match self.store(node, order).await {
                Ok(()) => break,
                Err(err) if tokio::time::Instant::now() + STORE_RETRY < deadline => {
                    tracing::debug!(%err, %node, order = %order.id, "order not stored yet");
                    tokio::time::sleep(STORE_RETRY).await;
                }
                Err(err) => return Err(err),
            }
        }
        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(_)) => Err("the receipt waiter was dropped".into()),
            Err(_) => Err(format!(
                "node {node} did not answer within {}s",
                wait.as_secs()
            )),
        }
    }

    /// Stores the order on the orders stream. Its id is the message id, so a second store of the
    /// same order within two minutes is dropped as a duplicate.
    async fn store(&self, node: &str, order: &Order) -> Result<(), String> {
        #[cfg(test)]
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
        headers.insert("Nats-Msg-Id", order.id.as_str());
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

    /// Reads receipts until the consumer ends. `running` answers whether the Operation an order
    /// id names still runs, so its receipt is kept for the job that resumes it.
    pub async fn route_receipts<F, Fut>(
        &self,
        consumer: jetstream::consumer::PullConsumer,
        running: F,
    ) -> anyhow::Result<()>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = bool>,
    {
        let mut messages = consumer
            .messages()
            .await
            .map_err(|e| anyhow::anyhow!("receipts: {e}"))?;
        while let Some(message) = messages.next().await {
            let message = message.map_err(|e| anyhow::anyhow!("receipts: {e}"))?;
            let Some(node) =
                subject::receipt_node(&self.prefix, &message.subject).map(str::to_owned)
            else {
                let _ = message.ack_with(AckKind::Term).await;
                continue;
            };
            let receipt: Receipt = match serde_json::from_slice(&message.payload) {
                Ok(r) => r,
                Err(err) => {
                    tracing::warn!(%err, %node, "unreadable receipt dropped");
                    let _ = message.ack_with(AckKind::Term).await;
                    continue;
                }
            };
            let order = receipt.order.clone();
            let verdict = match self.deliver(&node, receipt) {
                Delivery::Taken => AckKind::Ack,
                Delivery::WrongNode => {
                    tracing::warn!(%node, %order, "receipt from a node the order was not for");
                    AckKind::Term
                }
                Delivery::Unclaimed if running(order).await => AckKind::Nak(Some(UNCLAIMED_RETRY)),
                Delivery::Unclaimed => AckKind::Ack,
            };
            let _ = message.ack_with(verdict).await;
        }
        anyhow::bail!("receipt consumer ended")
    }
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
#[cfg(test)]
pub mod fake {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use orbit_proto::seal::SealKey;
    use orbit_proto::{ActionResult, Order};
    use serde_json::Value;

    /// One order the agent carried out.
    #[derive(Debug, Clone)]
    pub struct Run {
        pub node: String,
        pub order: String,
        pub kind: String,
        pub params: Value,
    }

    /// Each action's output, or its error.
    pub type Answer = fn(&str, &Value) -> Result<Value, String>;

    pub struct Agent {
        answer: Answer,
        keys: Mutex<HashMap<String, SealKey>>,
        /// Carry orders out but send no receipt, as when the Gateway is gone before the receipt arrives.
        hold: AtomicBool,
        journal: Mutex<HashMap<String, ActionResult>>,
        runs: Mutex<Vec<Run>>,
        resent: Mutex<Vec<String>>,
    }

    impl Agent {
        pub fn new(answer: Answer) -> Arc<Self> {
            Arc::new(Self {
                answer,
                keys: Mutex::default(),
                hold: AtomicBool::new(false),
                journal: Mutex::default(),
                runs: Mutex::default(),
                resent: Mutex::default(),
            })
        }

        /// The node's public seal key, made on first use, as the agent's first start makes it.
        pub fn seal_key(&self, node: &str) -> String {
            self.keys
                .lock()
                .unwrap()
                .entry(node.to_owned())
                .or_insert_with(SealKey::generate)
                .public()
        }

        pub fn hold(&self, hold: bool) {
            self.hold.store(hold, Ordering::SeqCst);
        }

        /// Every order carried out, once each.
        pub fn runs(&self) -> Vec<Run> {
            self.runs.lock().unwrap().clone()
        }

        /// The orders that came again and were answered from the journal.
        pub fn resent(&self) -> Vec<String> {
            self.resent.lock().unwrap().clone()
        }

        /// Takes one order; answers its result unless the agent holds receipts.
        pub(super) fn take(&self, node: &str, order: &Order) -> Option<ActionResult> {
            let mut journal = self.journal.lock().unwrap();
            let result = if let Some(done) = journal.get(&order.id) {
                self.resent.lock().unwrap().push(order.id.clone());
                done.clone()
            } else {
                let params = {
                    let keys = self.keys.lock().unwrap();
                    let key = keys.get(node).expect("the node has a seal key");
                    order
                        .open(node, key)
                        .expect("the order opens with the node's key")
                };
                let outcome = (self.answer)(&order.kind, &params);
                self.runs.lock().unwrap().push(Run {
                    node: node.to_owned(),
                    order: order.id.clone(),
                    kind: order.kind.clone(),
                    params,
                });
                let done = match outcome {
                    Ok(output) => ActionResult::success(uuid::Uuid::nil(), output),
                    Err(error) => ActionResult::failure(uuid::Uuid::nil(), error),
                };
                journal.insert(order.id.clone(), done.clone());
                done
            };
            (!self.hold.load(Ordering::SeqCst)).then_some(result)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
}

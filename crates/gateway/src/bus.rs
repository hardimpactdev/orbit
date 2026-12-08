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

    /// Stops holding receipts on the fake agent and delivers any receipts that arrived while held.
    #[cfg(test)]
    pub fn release_held(&self) {
        if let Some(agent) = &self.agent {
            agent.hold(false);
            for (node, receipt) in agent.drain_pending() {
                self.deliver(&node, receipt);
            }
        }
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
        let msg_id = send_msg_id(&order.id);
        // While the Gateway cannot reach NATS the order is not stored yet; it keeps trying until
        // the action's deadline, as a request waited for its answer.
        loop {
            match self.store(node, order, &msg_id).await {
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

    /// Stores the order on the orders stream under `msg_id`, so a retry of this store whose first
    /// try JetStream did take is dropped as a duplicate.
    async fn store(&self, node: &str, order: &Order, msg_id: &str) -> Result<(), String> {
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
        headers.insert("Nats-Msg-Id", msg_id);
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

/// The message id of one [`Bus::send`]: the order id and a nonce. A retry of the store within one
/// send keeps it, so JetStream stores the order once. A later send of the same order, as when a
/// resumed job sends its step again after a restart, gets a new one: with the order id alone
/// JetStream would drop that send as a duplicate of the order the agent already took and
/// acknowledged, and the agent's journal would never answer it.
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
#[cfg(test)]
pub mod fake {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use orbit_proto::seal::SealKey;
    use orbit_proto::{ActionResult, Order};
    use serde_json::Value;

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
    pub type Answer = fn(&str, &Value) -> Result<Value, String>;

    pub struct Agent {
        answer: Answer,
        keys: Mutex<HashMap<String, SealKey>>,
        /// Carry orders out but send no receipt, as when the Gateway is gone before the receipt arrives.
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
        /// Acts as an agent from before the optional order inputs ([`old_agent`]).
        old: AtomicBool,
        /// Each object the Gateway moved between buckets, as `<from> -> <to>: <name>` ([`crate::objects`]).
        objects: Mutex<Vec<String>>,
    }

    impl Agent {
        pub fn new(answer: Answer) -> Arc<Self> {
            Arc::new(Self {
                answer,
                keys: Mutex::default(),
                hold: AtomicBool::new(false),
                hold_kinds: Mutex::default(),
                hold_nth_kinds: Mutex::default(),
                journal: Mutex::default(),
                wire: Mutex::default(),
                runs: Mutex::default(),
                resent: Mutex::default(),
                pending: Mutex::default(),
                old: AtomicBool::new(false),
                objects: Mutex::default(),
            })
        }

        /// Records an object move between buckets in place of the object store.
        pub fn object_moved(&self, entry: String) {
            self.objects.lock().unwrap().push(entry);
        }

        /// The object moves so far, as [`Self::object_moved`] recorded them.
        pub fn object_moves(&self) -> Vec<String> {
            self.objects.lock().unwrap().clone()
        }

        /// Acts as an agent from before the optional order inputs: it names no feature in its heartbeat and refuses an
        /// order with a field its params do not know ([`old_agent::refusal`]).
        pub fn as_old_agent(&self) {
            self.old.store(true, Ordering::SeqCst);
        }

        /// The features the agent names in its heartbeat: every one, or none as an old agent.
        pub fn features(&self, node: &str) -> crate::heartbeats::Features {
            if self.old.load(Ordering::SeqCst) {
                crate::heartbeats::Features::of(node, None)
            } else {
                crate::heartbeats::Features::all(node)
            }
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

        /// Holds every receipt, or (false) none.
        pub fn hold(&self, hold: bool) {
            self.hold.store(hold, Ordering::SeqCst);
            if !hold {
                self.hold_kinds.lock().unwrap().clear();
                self.hold_nth_kinds.lock().unwrap().clear();
            }
        }

        /// Holds the receipts of orders of `kind`, until `hold(false)`.
        pub fn hold_kind(&self, kind: &str) {
            self.hold_kinds.lock().unwrap().push(kind.to_owned());
        }

        /// Holds the receipt of the `nth` (1-based) order of `kind`, until `hold(false)`.
        pub fn hold_nth_kind(&self, kind: &str, nth: usize) {
            self.hold_nth_kinds
                .lock()
                .unwrap()
                .insert(kind.to_owned(), nth);
        }

        /// Every wire order received, before opening.
        pub fn wire_orders(&self) -> Vec<WireOrder> {
            self.wire.lock().unwrap().clone()
        }

        /// Every order carried out, once each.
        pub fn runs(&self) -> Vec<Run> {
            self.runs.lock().unwrap().clone()
        }

        /// The orders that came again and were answered from the journal.
        pub fn resent(&self) -> Vec<String> {
            self.resent.lock().unwrap().clone()
        }

        /// Drains receipts held while [`hold`] was set.
        pub(super) fn drain_pending(&self) -> Vec<(String, super::Receipt)> {
            std::mem::take(&mut *self.pending.lock().unwrap())
        }

        /// Number of receipts currently waiting to be released.
        pub fn pending_count(&self) -> usize {
            self.pending.lock().unwrap().len()
        }

        /// Takes one order; answers its result unless the agent holds receipts.
        pub(super) fn take(&self, node: &str, order: &Order) -> Option<ActionResult> {
            self.wire.lock().unwrap().push(WireOrder {
                node: node.to_owned(),
                order: order.clone(),
            });
            let mut journal = self.journal.lock().unwrap();
            let result = if let Some((kind, done)) = journal.get(&order.id) {
                self.resent.lock().unwrap().push(order.id.clone());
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
            } else {
                let params = {
                    let keys = self.keys.lock().unwrap();
                    let key = keys.get(node).expect("the node has a seal key");
                    order
                        .open(node, key)
                        .expect("the order opens with the node's key")
                };
                let refused = self
                    .old
                    .load(Ordering::SeqCst)
                    .then(|| old_agent::refusal(&order.kind, &params))
                    .flatten();
                let outcome = match refused {
                    Some(error) => Err(error),
                    None => (self.answer)(&order.kind, &params),
                };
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
                journal.insert(order.id.clone(), (order.kind.clone(), done.clone()));
                done
            };
            let nth_held = self
                .hold_nth_kinds
                .lock()
                .unwrap()
                .get(&order.kind)
                .is_some_and(|&nth| {
                    self.runs
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|r| r.kind == order.kind)
                        .count()
                        >= nth
                });
            let held = self.hold.load(Ordering::SeqCst)
                || self.hold_kinds.lock().unwrap().contains(&order.kind)
                || nth_held;
            if held {
                self.pending.lock().unwrap().push((
                    node.to_owned(),
                    super::Receipt {
                        order: order.id.clone(),
                        result,
                    },
                ));
                None
            } else {
                Some(result)
            }
        }
    }

    /// The params of the agent at `0e40689` (the standing nodes' agent) for each action that has since gained an
    /// optional input. Each of its params structs has `deny_unknown_fields`, so it refuses any other field.
    pub mod old_agent {
        use orbit_proto::action;
        use serde_json::Value;

        const WAKE: &[&str] = &["instance_id", "web", "ready_seconds"];
        const SLEEP: &[&str] = &["instance_id"];
        const CONVERGE: &[&str] = &["roles", "full", "settings"];
        const SYNC_ENVIRONMENT: &[&str] = &["instance_id", "application", "set", "replace"];
        const TRANSFER_EXPORT: &[&str] = &["instance_id", "transfer"];
        const TRANSFER_IMPORT: &[&str] = &["instance_id", "transfer", "sha256", "bytes", "conn"];
        const LOGS: &[&str] = &["instance_id", "application", "lines"];
        const LOG_SOURCE: &[&str] = &["type", "instance_id", "application", "process_id", "name"];
        /// `process.create` of a systemd Process (after the agent took `flavor` off).
        const CREATE: &[&str] = &[
            "instance_id",
            "process_id",
            "name",
            "user",
            "working_directory",
            "command",
            "environment",
            "environment_file",
            "required_mount_paths",
            "restart_policy",
            "start",
            "flavor",
        ];
        const DOCKER: &[&str] = &[
            "process_id",
            "name",
            "runtime",
            "image",
            "environment",
            "mounts",
            "ports",
            "restart_policy",
            "health_check",
            "start",
        ];
        const DEPENDENT: &[&str] = &["instance_id", "process_id", "name", "health_check"];

        /// The old agent's refusal of `params` for `kind`, as serde words it, or `None` when it takes them.
        pub fn refusal(kind: &str, params: &Value) -> Option<String> {
            let docker = params["runtime"] == "docker";
            match kind {
                action::INSTANCE_WAKE => unknown(params, WAKE),
                action::INSTANCE_SLEEP => unknown(params, SLEEP),
                action::NODE_CONVERGE => unknown(params, CONVERGE),
                action::INSTANCE_SYNC_ENVIRONMENT => unknown(params, SYNC_ENVIRONMENT),
                action::INSTANCE_TRANSFER_EXPORT => unknown(params, TRANSFER_EXPORT),
                action::INSTANCE_TRANSFER_IMPORT => unknown(params, TRANSFER_IMPORT),
                action::INSTANCE_LOGS => unknown(params, LOGS),
                action::LOG_STREAMS_APPLY => {
                    each(&params["streams"], |s| unknown(&s["source"], LOG_SOURCE))
                }
                action::PROCESS_CREATE | action::PROCESS_UPDATE if docker => {
                    unknown(params, DOCKER)
                }
                action::PROCESS_CREATE => unknown(params, CREATE),
                action::PROCESS_INSTALL_INSTANCE_DEFINITIONS
                | action::INSTANCE_CREATE
                | action::INSTANCE_DEPLOY => each(&params["processes"], |p| unknown(p, CREATE)),
                action::TOOL_INSTALL | action::TOOL_UPDATE => {
                    each(&params["processes"], |p| unknown(p, DEPENDENT))
                }
                action::TOOL_CONVERGE => each(&params["tools"], |t| {
                    each(&t["processes"], |p| unknown(p, DEPENDENT))
                }),
                _ => None,
            }
            .map(|e| format!("invalid params: {e}"))
        }

        fn unknown(params: &Value, known: &[&str]) -> Option<String> {
            params
                .as_object()?
                .keys()
                .find(|k| !known.contains(&k.as_str()))
                .map(|k| format!("unknown field `{k}`"))
        }

        fn each(list: &Value, check: impl Fn(&Value) -> Option<String>) -> Option<String> {
            list.as_array()?.iter().find_map(check)
        }
    }
}

/// The client URL a test's `nats-server` listens on. The server runs with port `-1`, so it binds a port of its own
/// choosing, and with `ports_file_dir` set to `dir`, where it writes the ports it bound once it listens. A port picked
/// in the test and freed before the server binds it could be taken by another test meanwhile.
#[cfg(test)]
pub(crate) async fn nats_test_url(dir: &std::path::Path) -> String {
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
            && let Some(url) = ports["nats"][0].as_str()
        {
            return url.to_owned();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nats-server wrote no ports file in {}", dir.display());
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

    /// A `nats-server -js` on a port it picks for one test, stopped when dropped. `None` when no
    /// `nats-server` is found (`NATS_SERVER`, else the `PATH`).
    struct Nats {
        child: std::process::Child,
        url: String,
        _store: tempfile::TempDir,
    }

    impl Nats {
        async fn start() -> Option<Self> {
            let bin = std::env::var("NATS_SERVER").unwrap_or_else(|_| "nats-server".into());
            let store = tempfile::tempdir().unwrap();
            let ports = store.path().join("ports");
            std::fs::create_dir(&ports).unwrap();
            let child = std::process::Command::new(bin)
                .args(["-js", "-a", "127.0.0.1", "-p", "-1", "-sd"])
                .arg(store.path().join("store"))
                .arg("--ports_file_dir")
                .arg(&ports)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok()?;
            let mut nats = Self {
                child,
                url: String::new(),
                _store: store,
            };
            nats.url = super::nats_test_url(&ports).await;
            Some(nats)
        }

        async fn connect(&self) -> async_nats::Client {
            async_nats::connect(&self.url).await.unwrap()
        }
    }

    impl Drop for Nats {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// The agent's order loop on a real JetStream, cut to what dedup touches: a results journal,
    /// a first receipt with the order id as its message id, an answer from the journal without
    /// one, and the order acknowledged after its receipt is stored.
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
            let published = if fresh {
                let mut headers = async_nats::HeaderMap::new();
                headers.insert("Nats-Msg-Id", order.id.as_str());
                js.publish_with_headers(subject, headers, body.into()).await
            } else {
                js.publish(subject, body.into()).await
            };
            published.unwrap().await.unwrap();
            message.double_ack().await.unwrap();
        }
    }

    /// A Gateway process: its bus on a new connection, with its receipts router running.
    async fn gateway(
        nats: &Nats,
        prefix: &str,
    ) -> (std::sync::Arc<Bus>, tokio::task::JoinHandle<()>) {
        let bus = std::sync::Arc::new(Bus::new(nats.connect().await, prefix));
        let receipts = bus.setup().await.unwrap();
        let router = std::sync::Arc::clone(&bus);
        let routing = tokio::spawn(async move {
            let _ = router.route_receipts(receipts, |_| async { true }).await;
        });
        (bus, routing)
    }

    #[tokio::test]
    async fn a_step_sent_again_after_a_quick_restart_is_answered_from_the_journal() {
        let Some(nats) = Nats::start().await else {
            eprintln!("skipped: no nats-server (set NATS_SERVER or put it on the PATH)");
            return;
        };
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

        let (first, routing) = gateway(&nats, prefix).await;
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

        // The Gateway restarts well within the duplicate window; the resumed job sends its step
        // again under the same order id.
        routing.abort();
        drop(first);
        let (second, _routing) = gateway(&nats, prefix).await;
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
}

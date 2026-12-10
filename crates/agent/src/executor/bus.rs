//! The agent on NATS JetStream (Orbit's ADR 0271, without signed orders or the receipt plan): it
//! pulls this node's orders from its durable consumer, runs each whole action, publishes the
//! receipt and acknowledges the order only after JetStream stored the receipt. An order that is
//! never acknowledged comes back after the consumer's acknowledgement wait, and the journal answers
//! it. While an action runs the agent sends progress acknowledgements, so a long step is never
//! sent again while it still runs. An order that arrives again while the agent still runs it (the
//! Gateway resent it after a restart) is left for the run in progress, which sends the receipt. An
//! order to a node that is down waits in the stream until its agent pulls it, unless it expired
//! first. Each phase of a whole action goes out as progress on `<prefix>.agent.<node>.progress`.
//!
//! The agent Tool's swap restarts this agent. Before it starts, the agent takes no new order and
//! waits until the orders in flight ended ([`Running::drain`]): the restart cuts off no action.
//!
//! Each order runs on its own task, at most [`SLOTS`] at once, so a long order (a database import of up to an hour)
//! holds one slot and never holds up the others. The consumer lets [`stream::ORDER_ACK_PENDING`] orders wait for their
//
//! acknowledgement, well above the slots.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_nats::jetstream::{self, AckKind};
use chrono::Utc;
use futures::StreamExt as _;
use orbit_agent_tools::agent_install;
use orbit_incus::OutputCancel;
use orbit_proto::seal::SealKey;
use orbit_proto::{
    ActionRequest, ActionResult, Order, Progress, Receipt, action, rpc, stream, subject,
};
use uuid::Uuid;

use super::{
    Context, cancellation, dispatch,
    journal::{Entry, Journal},
    node_remove, progress,
};

/// How often a running action tells JetStream it still works on the order, at most: a third of the consumer's
/// acknowledgement wait when that is shorter ([`progress_every`]).
const PROGRESS_EVERY: Duration = Duration::from_secs(10);
/// How long the agent waits before it looks for its consumer again; the Gateway makes it.
const CONSUMER_WAIT: Duration = Duration::from_secs(2);
/// Orders running at once.
const SLOTS: usize = stream::ORDER_SLOTS;
/// When JetStream sends an order again that arrived while the agent waited to restart.
const DRAIN_REDELIVERY: Duration = Duration::from_secs(5);
/// How long a started swap may take to restart this agent. The swap flips `current` and restarts
/// the unit at once, so an agent that still runs after this was not restarted: it takes orders
/// again.
const SWAP_RESTART_WAIT: Duration = Duration::from_secs(60);

/// Runs one opened order: [`dispatch`] in the agent, a stand-in in tests.
pub type Runner = fn(&Context, &ActionRequest) -> ActionResult;

/// The progress acknowledgement interval for a consumer whose acknowledgement wait is `ack_wait`: [`PROGRESS_EVERY`],
/// or a third of `ack_wait` when that is shorter, so two acknowledgements may be lost before JetStream sends the
/// order again.
fn progress_every(ack_wait: Duration) -> Duration {
    (ack_wait / 3)
        .min(PROGRESS_EVERY)
        .max(Duration::from_millis(100))
}

/// Where this node reads orders and writes receipts.
#[derive(Clone)]
pub struct Bus {
    pub client: async_nats::Client,
    pub prefix: String,
    pub node: String,
    pub journal: Journal,
    /// Wakes the observer after each action, so the node's state is read again at once.
    pub changed: Arc<tokio::sync::Notify>,
    /// The orders running now, by id.
    pub running: Running,
    /// Opens each order's sealed params.
    pub seal: Arc<SealKey>,
}

/// The orders this agent runs now, and whether it takes new ones.
#[derive(Clone, Debug, Default)]
pub struct Running(Arc<Orders>);

#[derive(Debug, Default)]
struct Orders {
    state: Mutex<State>,
    /// Wakes [`Running::drain`] when the last running order ends.
    idle: tokio::sync::Notify,
}

#[derive(Debug, Default)]
struct State {
    /// The running orders, by id.
    running: HashMap<String, Arc<OutputCancel>>,
    /// Set while the agent waits to restart itself: no new order starts.
    draining: bool,
}

/// Why an order does not start now.
#[derive(Debug, PartialEq, Eq)]
enum Busy {
    /// The agent already runs the order.
    Running,
    /// The agent waits to restart itself.
    Draining,
}

impl Running {
    fn claim<'a>(&'a self, order: &'a str) -> Result<RunningOrder<'a>, Busy> {
        let mut state = self.0.state.lock().expect("running orders");
        if state.running.contains_key(order) {
            return Err(Busy::Running);
        }
        if state.draining {
            return Err(Busy::Draining);
        }
        let signal = Arc::<OutputCancel>::default();
        state.running.insert(order.to_owned(), Arc::clone(&signal));
        Ok(RunningOrder {
            running: self,
            order,
            signal,
            resuming: false,
        })
    }

    /// Stops new orders and waits until the running ones ended. The agent's own restart waits here,
    /// so it cuts off no action. New orders stay refused until [`Running::resume`].
    async fn drain(&self) {
        loop {
            let idle = self.0.idle.notified();
            tokio::pin!(idle);
            // Registered before the check, so an order that ends in between still wakes the wait.
            idle.as_mut().enable();
            {
                let mut state = self.0.state.lock().expect("running orders");
                state.draining = true;
                if state.running.is_empty() {
                    return;
                }
            }
            idle.await;
        }
    }

    /// Takes orders again, after a restart that did not happen.
    fn resume(&self) {
        self.0.state.lock().expect("running orders").draining = false;
    }

    /// Signals work in flight or durably fences an order that has yet to start.
    pub(super) fn cancel(
        &self,
        journal: &Journal,
        call: rpc::CancelOrder,
    ) -> Result<rpc::CancelOrderReply, String> {
        use rpc::CancelOrderReply::{Fenced, Finished, Recovering, Signaled};

        if !orbit_proto::is_order_id(&call.id) {
            return Err("validation.failed: invalid order id".into());
        }
        let state = self.0.state.lock().expect("running orders");
        let entry = journal.get(&call.id);
        if entry.as_ref().is_some_and(|entry| entry.result.is_some()) {
            return Ok(Finished);
        }
        if let Some(signal) = state.running.get(&call.id) {
            signal.cancel();
            return Ok(Signaled);
        }
        if entry.is_some() {
            return Ok(Recovering);
        }
        let result = ActionResult::failure(Uuid::nil(), rpc::cancelled());
        journal
            .put(&call.id, &call.kind, &result)
            .map_err(|_| "operation.cancel_failed: could not fence the order".to_owned())?;
        Ok(Fenced)
    }
}

struct RunningOrder<'a> {
    running: &'a Running,
    order: &'a str,
    signal: Arc<OutputCancel>,
    resuming: bool,
}

impl Drop for RunningOrder<'_> {
    fn drop(&mut self) {
        let orders = &self.running.0;
        let mut state = orders.state.lock().expect("running orders");
        state.running.remove(self.order);
        if state.running.is_empty() {
            orders.idle.notify_waiters();
        }
    }
}

/// Pulls and runs orders until the connection ends.
pub async fn run(bus: Bus, ctx: Arc<Context>) -> anyhow::Result<()> {
    run_with(bus, ctx, dispatch).await
}

/// [`run`] with `runner` carrying out each order.
pub async fn run_with(bus: Bus, ctx: Arc<Context>, runner: Runner) -> anyhow::Result<()> {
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
    let mut consumer = consumer;
    let alive = progress_every(consumer.info().await?.config.ack_wait);
    tracing::info!(consumer = %consumer_name, ?alive, "pulling orders");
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
            handle(&bus, &js, &ctx, message, runner, alive).await;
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
    runner: Runner,
    alive: Duration,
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
    let mut active = match bus.running.claim(&order.id) {
        Ok(active) => active,
        Err(Busy::Running) => {
            // The run in progress sends the receipt. This copy can come back to the journal.
            tracing::info!(id = %order.id, kind = %order.kind, "order already running");
            return;
        }
        Err(Busy::Draining) => {
            // The restarted agent runs it, or answers it from the journal.
            tracing::info!(id = %order.id, kind = %order.kind, "order left for after the agent's restart");
            let _ = message.ack_with(AckKind::Nak(Some(DRAIN_REDELIVERY))).await;
            return;
        }
    };
    let stored = bus.journal.get(&order.id);
    active.resuming = stored.is_some();
    let (result, fresh, swap) = if let Some(result) =
        stored.and_then(|entry| journal_answer(&order, entry))
    {
        (result, false, None)
    } else if Utc::now() > order.expires_at {
        tracing::info!(id = %order.id, kind = %order.kind, "expired order refused");
        let refused = ActionResult::failure(Uuid::nil(), "order expired before the node ran it");
        (refused, false, None)
    } else {
        match order.open(&bus.node, &bus.seal) {
            Err(err) => {
                // Sealed to another key, or lifted from another order: nothing runs.
                tracing::warn!(id = %order.id, kind = %order.kind, %err, "order refused: its params do not open");
                let refused = ActionResult::failure(
                    Uuid::nil(),
                    format!("{err}: the order's params do not open with this node's seal key"),
                );
                (refused, false, None)
            }
            Ok(params) => {
                if !active.resuming
                    && let Err(err) = bus.journal.start(&order.id, &order.kind)
                {
                    tracing::error!(%err, id = %order.id, "could not journal order start");
                    return;
                }
                tracing::info!(id = %order.id, kind = %order.kind, "order");
                let request = ActionRequest {
                    id: Uuid::new_v4(),
                    kind: order.kind.clone(),
                    params,
                };
                let (result, swap) =
                    execute(bus, ctx, &message, request, runner, alive, &active).await;
                let stored = bus.journal.put(&order.id, &order.kind, &result);
                if let Err(err) = stored {
                    // Without the journal a resend would run the action again; leave the order unacknowledged.
                    tracing::error!(%err, id = %order.id, "journal write failed");
                    return;
                }
                (result, true, swap)
            }
        }
    };
    drop(active);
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
    // Work that must happen after the Gateway has the answer. Trigger on a journaled redelivery
    // too (`fresh == false`): if an earlier delivery journaled `node.remove` but failed to store
    // its receipt, the agent stayed running and must stop once the receipt finally lands.
    if should_stop_self(&order.kind, &result) {
        let _ = bus.client.flush().await;
        let ctx = Arc::clone(ctx);
        let _ = tokio::task::spawn_blocking(move || node_remove::stop_self(&ctx)).await;
    }
}

fn should_stop_self(kind: &str, result: &ActionResult) -> bool {
    kind == action::NODE_REMOVE && result.ok
}

/// The answer to an order the journal holds a result for: that result when the journal ran the same kind under the id;
/// otherwise a refusal, so an id reused for another action never gets that action's result and nothing runs.
fn journal_answer(order: &Order, stored: Entry) -> Option<ActionResult> {
    if stored.kind == order.kind {
        if stored.result.is_some() {
            tracing::info!(id = %order.id, kind = %order.kind, "order answered from the journal");
        }
        return stored.result;
    }
    tracing::warn!(id = %order.id, kind = %order.kind, ran = %stored.kind, "order refused: its id ran as another kind");
    Some(ActionResult::failure(
        Uuid::nil(),
        format!(
            "order {} already ran as {}; refused as {}",
            order.id, stored.kind, order.kind
        ),
    ))
}

/// Starts the agent Tool's swap an action prepared, after its answer is in the journal and its receipt was sent. The swap
/// restarts the agent; an order that comes back after that gets the journal's answer, never a second swap.
async fn start_swap(bus: &Bus, ctx: &Arc<Context>, swap: Option<agent_install::swap::Plan>) {
    let Some(plan) = swap else {
        return;
    };
    // The swap restarts this agent: the orders in flight end first, and no new one starts. Each of
    // them journals its answer before it leaves `running`, so a receipt the restart loses is
    // answered from the journal.
    bus.running.drain().await;
    let _ = bus.client.flush().await;
    let ctx = Arc::clone(ctx);
    let started = tokio::task::spawn_blocking(move || {
        agent_install::start(&super::tools::install_node(&ctx), &plan)
    })
    .await
    .unwrap_or(false);
    let running = bus.running.clone();
    tokio::spawn(async move {
        if started {
            tokio::time::sleep(SWAP_RESTART_WAIT).await;
            tracing::warn!("the agent swap did not restart this agent; taking orders again");
        }
        running.resume();
    });
}

/// Runs the action on a blocking thread and keeps the order alive with progress acknowledgements. Also returns the swap
/// an agent Tool write prepared on that thread.
async fn execute(
    bus: &Bus,
    ctx: &Arc<Context>,
    message: &jetstream::Message,
    req: ActionRequest,
    runner: Runner,
    every: Duration,
    active: &RunningOrder<'_>,
) -> (ActionResult, Option<agent_install::swap::Plan>) {
    let ctx = Arc::clone(ctx);
    let (phases_tx, mut phases) = tokio::sync::mpsc::unbounded_channel::<Progress>();
    let order_id = active.order.to_owned();
    let signal = Arc::clone(&active.signal);
    let resuming = active.resuming;
    let mut work = tokio::task::spawn_blocking(move || {
        let _cancel = cancellation::scope(signal);
        if !resuming && let Err(error) = cancellation::checkpoint() {
            return (ActionResult::failure(req.id, error), None);
        }
        let _scope = progress::scope(
            &order_id,
            Box::new(move |p| {
                let _ = phases_tx.send(p);
            }),
        );
        (runner(&ctx, &req), agent_install::take_pending())
    });
    let subject = subject::progress(&bus.prefix, &bus.node);
    let mut alive = tokio::time::interval(every);
    alive.tick().await;
    loop {
        tokio::select! {
            done = &mut work => {
                // Phases reported just before the end still go out, in order.
                while let Ok(p) = phases.try_recv() {
                    publish_progress(bus, &subject, &p).await;
                }
                return done.unwrap_or_else(|err| {
                    (
                        ActionResult::failure(
                            Uuid::nil(),
                            orbit_redact::redact_credentials(&format!("action panicked: {err}")),
                        ),
                        None,
                    )
                });
            }
            Some(p) = phases.recv() => publish_progress(bus, &subject, &p).await,
            _ = alive.tick() => {
                if let Err(err) = message.ack_with(AckKind::Progress).await {
                    tracing::warn!(%err, id = %active.order, "progress ack failed");
                }
            }
        }
    }
}

/// Sends one phase report. Plain NATS: a lost report changes nothing, the receipt names every phase.
async fn publish_progress(bus: &Bus, subject: &str, p: &Progress) {
    tracing::info!(order = %p.order, phase = %p.phase, state = %p.state, seconds = ?p.seconds, "phase");
    if let Ok(body) = serde_json::to_vec(p)
        && let Err(err) = bus.client.publish(subject.to_owned(), body.into()).await
    {
        tracing::debug!(%err, order = %p.order, "progress not sent");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_beats_well_inside_the_acknowledgement_wait() {
        assert_eq!(progress_every(Duration::from_secs(30)), PROGRESS_EVERY);
        assert_eq!(
            progress_every(Duration::from_millis(1500)),
            Duration::from_millis(500)
        );
    }

    /// A `nats-server -js` from `ORBIT_TEST_NATS_SERVER` on a port of its own choosing, stopped when dropped.
    struct Nats {
        _server: tokio::process::Child,
        url: String,
        _dir: tempfile::TempDir,
    }

    impl Nats {
        async fn start() -> Option<Self> {
            let Ok(binary) = std::env::var("ORBIT_TEST_NATS_SERVER") else {
                eprintln!("ORBIT_TEST_NATS_SERVER is not set; skipping the nats-server run");
                return None;
            };
            let dir = tempfile::tempdir().unwrap();
            let ports = dir.path().join("ports");
            std::fs::create_dir(&ports).unwrap();
            let server = tokio::process::Command::new(binary)
                .args(["-js", "-a", "127.0.0.1", "-p", "-1", "-sd"])
                .arg(dir.path().join("js"))
                .arg("--ports_file_dir")
                .arg(&ports)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            for _ in 0..100 {
                let found = std::fs::read_dir(&ports)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .find_map(|entry| {
                        let ports: serde_json::Value =
                            serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()?;
                        ports["nats"][0].as_str().map(str::to_owned)
                    });
                if let Some(url) = found {
                    return Some(Self {
                        _server: server,
                        url,
                        _dir: dir,
                    });
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("nats-server wrote no ports file");
        }
    }

    static IMPORTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// An import that loads for 6 s; every other order answers at once.
    fn slow_import(_: &Context, req: &ActionRequest) -> ActionResult {
        if req.kind == action::DATABASE_IMPORT {
            IMPORTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(6));
            return ActionResult::success(req.id, serde_json::json!({"outcome": "ok"}));
        }
        ActionResult::success(req.id, serde_json::json!({"kind": req.kind}))
    }

    /// Through a real JetStream with a 1.5 s acknowledgement wait: an import that loads four times as long keeps its
    /// order alive with progress acknowledgements and is never sent again, while a ping sent after it on the same node
    /// runs and answers first.
    #[tokio::test]
    async fn a_long_import_keeps_its_order_alive_while_another_order_runs() {
        let Some(nats) = Nats::start().await else {
            return;
        };
        let (prefix, node) = ("orbit", "n1");
        let client = async_nats::connect(&nats.url).await.unwrap();
        let js = jetstream::new(client.clone());
        let queue = |name: String, subject: String| jetstream::stream::Config {
            name,
            subjects: vec![subject],
            retention: jetstream::stream::RetentionPolicy::WorkQueue,
            ..Default::default()
        };
        let orders = js
            .create_stream(queue(stream::orders(prefix), subject::orders_all(prefix)))
            .await
            .unwrap();
        js.create_stream(queue(
            stream::receipts(prefix),
            subject::receipts_all(prefix),
        ))
        .await
        .unwrap();
        orders
            .create_consumer(jetstream::consumer::pull::Config {
                durable_name: Some(stream::node_consumer(node)),
                filter_subject: subject::orders(prefix, node),
                ack_policy: jetstream::consumer::AckPolicy::Explicit,
                ack_wait: Duration::from_millis(1500),
                max_ack_pending: stream::ORDER_ACK_PENDING,
                ..Default::default()
            })
            .await
            .unwrap();
        let mut receipts = client
            .subscribe(subject::receipts(prefix, node))
            .await
            .unwrap();
        let journal_dir = tempfile::tempdir().unwrap();
        let seal = Arc::new(SealKey::generate());
        let bus = Bus {
            client: client.clone(),
            prefix: prefix.into(),
            node: node.into(),
            journal: Journal::open(journal_dir.path()).unwrap(),
            changed: Arc::default(),
            running: Running::default(),
            seal: Arc::clone(&seal),
        };
        let ctx = Arc::new(crate::executor::tests::ctx());
        tokio::spawn(run_with(bus, ctx, slow_import));
        let send = async |id: &str, kind: &str| {
            let order = Order::sealed(
                id.into(),
                kind.into(),
                node,
                &serde_json::json!({}),
                Utc::now() + chrono::TimeDelta::minutes(1),
                &seal.public(),
            )
            .unwrap();
            js.publish(
                subject::orders(prefix, node),
                serde_json::to_vec(&order).unwrap().into(),
            )
            .await
            .unwrap()
            .await
            .unwrap();
        };
        let started = std::time::Instant::now();
        send("op-1.database.import.0", action::DATABASE_IMPORT).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        send("op-2.ping.0", action::PING).await;
        let next = async |receipts: &mut async_nats::Subscriber| {
            let message = tokio::time::timeout(Duration::from_secs(20), receipts.next())
                .await
                .expect("a receipt arrives")
                .unwrap();
            serde_json::from_slice::<Receipt>(&message.payload).unwrap()
        };
        let first = next(&mut receipts).await;
        assert_eq!(first.order, "op-2.ping.0", "the ping waited for the import");
        assert!(started.elapsed() < Duration::from_secs(3));
        // Three acknowledgement waits into the load, the import is still delivered once and pending.
        tokio::time::sleep(Duration::from_millis(4500).saturating_sub(started.elapsed())).await;
        let mut consumer: jetstream::consumer::PullConsumer = js
            .get_consumer_from_stream(stream::node_consumer(node), stream::orders(prefix))
            .await
            .unwrap();
        let info = consumer.info().await.unwrap();
        assert_eq!(info.num_ack_pending, 1, "the import is still running");
        assert_eq!(info.num_redelivered, 0, "the import's order came back");
        let second = next(&mut receipts).await;
        assert_eq!(second.order, "op-1.database.import.0");
        assert!(second.result.ok);
        assert!(started.elapsed() >= Duration::from_secs(6));
        assert_eq!(IMPORTS.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn an_order_runs_once_at_a_time() {
        let running = Running::default();
        let active = running.claim("op.0").unwrap();
        assert!(
            matches!(running.claim("op.0"), Err(Busy::Running)),
            "a resent order waits for the run in progress"
        );
        assert!(running.claim("op.1").is_ok());
        drop(active);
        assert!(running.claim("op.0").is_ok());
    }

    /// The agent's own restart waits for the orders in flight and starts no new one meanwhile.
    /// An agent that was not restarted takes orders again.
    #[tokio::test]
    async fn a_restart_waits_for_running_orders_and_starts_no_new_one() {
        let running = Running::default();
        let import = running.claim("op.database-import.0").unwrap();
        // The agent Tool's own order ended before its swap starts.
        drop(running.claim("op.tool-install.0").unwrap());

        let mut drained = std::pin::pin!(running.drain());
        assert!(
            futures::poll!(&mut drained).is_pending(),
            "the restart did not wait for the import"
        );
        assert!(matches!(running.claim("op.ping.0"), Err(Busy::Draining)));
        assert!(matches!(
            running.claim("op.database-import.0"),
            Err(Busy::Running)
        ));

        drop(import);
        assert!(futures::poll!(&mut drained).is_ready());
        assert!(
            matches!(running.claim("op.ping.0"), Err(Busy::Draining)),
            "an order started between the drain and the restart"
        );

        running.resume();
        assert!(running.claim("op.ping.0").is_ok());
    }

    #[test]
    fn cancellation_fences_queued_orders_and_signals_a_running_order_at_its_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let running = Running::default();
        let cancel = |id: &str| rpc::CancelOrder {
            id: id.into(),
            kind: action::INSTANCE_SETUP.into(),
        };

        assert_eq!(
            running.cancel(&journal, cancel("op.0")).unwrap(),
            rpc::CancelOrderReply::Fenced
        );
        let reopened = Journal::open(dir.path()).unwrap();
        let entry = reopened.get("op.0").unwrap();
        assert_eq!(entry.kind, action::INSTANCE_SETUP);
        assert_eq!(
            entry.result.unwrap().into_result().unwrap_err().code(),
            rpc::CANCELLED
        );

        journal.start("op.1", action::INSTANCE_SETUP).unwrap();
        assert_eq!(
            running.cancel(&reopened, cancel("op.1")).unwrap(),
            rpc::CancelOrderReply::Recovering
        );
        let active = running.claim("op.1").unwrap();
        let _scope = cancellation::scope(Arc::clone(&active.signal));
        cancellation::checkpoint().unwrap();
        assert_eq!(
            running.cancel(&journal, cancel("op.1")).unwrap(),
            rpc::CancelOrderReply::Signaled
        );
        assert!(journal.get("op.1").unwrap().result.is_none());
        let err = cancellation::checkpoint().unwrap_err();
        assert_eq!(err.code(), rpc::CANCELLED);
        let result = ActionResult::failure(Uuid::nil(), err);
        journal
            .put("op.1", action::INSTANCE_SETUP, &result)
            .unwrap();
        drop(active);
        assert_eq!(
            running.cancel(&journal, cancel("op.1")).unwrap(),
            rpc::CancelOrderReply::Finished
        );
        assert_eq!(journal.get("op.1").unwrap().result, Some(result));
    }

    #[test]
    fn a_journal_hit_answers_only_an_order_of_the_same_kind() {
        let key = SealKey::generate();
        let order = |kind: &str| {
            Order::sealed(
                "op.instance.destroy.0".into(),
                kind.into(),
                "n",
                &serde_json::json!({}),
                Utc::now() + chrono::TimeDelta::minutes(1),
                &key.public(),
            )
            .unwrap()
        };
        let ran = ActionResult::success(Uuid::nil(), serde_json::json!({"destroyed": true}));
        let stored = Entry {
            kind: action::INSTANCE_DESTROY.into(),
            result: Some(ran.clone()),
        };
        assert_eq!(
            journal_answer(&order(action::INSTANCE_DESTROY), stored.clone()),
            Some(ran)
        );
        let refused = journal_answer(&order(action::ROUTE_CADDY_CONVERGE), stored).unwrap();
        assert!(!refused.ok);
        assert_eq!(
            refused.error.as_deref(),
            Some(
                "order op.instance.destroy.0 already ran as instance.destroy; refused as route.caddy_converge"
            )
        );
    }

    #[test]
    fn stop_self_runs_only_for_a_succeeded_node_remove() {
        let ok = ActionResult::success(Uuid::nil(), serde_json::json!({"stopping": true}));
        let failed = ActionResult::failure(Uuid::nil(), "node.busy");
        assert!(should_stop_self(action::NODE_REMOVE, &ok));
        assert!(!should_stop_self(action::NODE_REMOVE, &failed));
        assert!(!should_stop_self(action::NODE_SETUP, &ok));
        assert!(!should_stop_self(action::PING, &ok));
    }
}

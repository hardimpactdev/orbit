//! The agent on NATS JetStream (Orbit's ADR 0271, without signed orders or the receipt plan): it
//! pulls this node's orders from its durable consumer, runs each whole action, publishes the
//! receipt and acknowledges the order only after JetStream stored the receipt. An order that is
//! never acknowledged comes back after the consumer's acknowledgement wait, and the journal answers
//! it. A `database.write` the journal saw start but not end is never run again: it fails as
//! `database.write_outcome_unknown` ([`crate::journal::at_most_once`]). While an action runs the
//! agent sends progress acknowledgements, so a long step is never sent again while it still runs. An order that arrives again while the agent still runs it (the
//! Gateway resent it after a restart) is left for the run in progress, which sends the receipt. An
//! order to a node that is down waits in the stream until its agent pulls it, unless it expired
//! first. Each phase of a whole action goes out as progress on `<prefix>.agent.<node>.progress`.
//!
//! The agent Tool's swap restarts this agent. The order that prepared it closes the agent to new
//! orders before it leaves the running set, so the pull loop fetches no further order. Its receipt
//! is stored and its order acknowledged first; then the agent waits until the orders in flight
//! ended and the background host changes ([`Running::hold`]) settled ([`Running::drain`]), and only
//! then starts the swap. A swap that does not start opens the agent to orders again.
//!
//! Each order runs on its own task, at most [`SLOTS`] at once, so a long order (a database import of up to an hour)
//! holds one slot and never holds up the others. The consumer lets [`stream::ORDER_ACK_PENDING`] orders wait for their
//
//! acknowledgement, well above the slots.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_nats::jetstream::{self, AckKind};
use futures::StreamExt as _;
use orbit_agent_tools::agent_install;
use orbit_incus::OutputCancel;
use orbit_proto::jetstream::{publish_stored, receipt_headers, with_progress_ack};
use orbit_proto::seal::SealKey;
use orbit_proto::{
    ActionRequest, ActionResult, Order, Progress, Receipt, action, rpc, stream, subject,
};
use uuid::Uuid;

use super::{
    Context, cancellation, dispatch,
    journal::{Answered, Journal, Recall, answer},
    node_remove, progress,
};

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
/// How long the swap waits for background host changes (firewall reconcile, Instance wake and
/// idle sleep) to end. A stuck one cannot hold the update back forever; the restart cuts it off and
/// the next run of its loop redoes it.
const BACKGROUND_SETTLE: Duration = Duration::from_secs(120);
/// Tries to store the receipt of an order that prepared a swap. Without a stored receipt the
/// swap does not start.
const SWAP_RECEIPT_TRIES: usize = 3;
/// Tries to acknowledge the order that prepared a swap. A lost acknowledgement is answered from
/// the journal after the restart, so the swap starts either way.
const SWAP_ACK_TRIES: usize = 3;
/// The wait between those tries.
const SWAP_RETRY_WAIT: Duration = Duration::from_secs(1);

/// Runs one opened order: [`dispatch`] in the agent, a stand-in in tests.
pub type Runner = fn(&Context, &ActionRequest) -> ActionResult;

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
    /// Wakes [`Running::drain`] when the last running order or background change ends.
    idle: tokio::sync::Notify,
    /// Wakes the pull loop when the agent takes orders again.
    opened: tokio::sync::Notify,
}

#[derive(Debug, Default)]
struct State {
    /// The running orders, by id.
    running: HashMap<String, Arc<OutputCancel>>,
    /// Set while the agent waits to restart itself: no new order starts.
    draining: bool,
    /// Set once the orders ended and the swap is next: no new background change starts.
    closed: bool,
    /// Background host changes running now.
    background: usize,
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

    /// Stops new orders. The order that prepares a swap calls this before it leaves the running
    /// set, so no new order starts in between.
    fn stop_taking(&self) {
        self.0.state.lock().expect("running orders").draining = true;
    }

    /// Whether the agent takes new orders.
    fn taking(&self) -> bool {
        !self.0.state.lock().expect("running orders").draining
    }

    /// Waits until the agent takes orders. The pull loop waits here, so it fetches no order while
    /// the agent waits to restart itself.
    async fn wait_open(&self) {
        loop {
            let opened = self.0.opened.notified();
            tokio::pin!(opened);
            opened.as_mut().enable();
            if self.taking() {
                return;
            }
            opened.await;
        }
    }

    /// Marks a background host change, such as a firewall reconcile or an Instance wake, so the
    /// agent's restart waits for it. `None` while the swap is next: the change is left for the
    /// restarted agent.
    pub fn hold(&self) -> Option<Background> {
        let mut state = self.0.state.lock().expect("running orders");
        if state.closed {
            return None;
        }
        state.background += 1;
        Some(Background(self.clone()))
    }

    /// Waits until `done` holds, woken by [`Orders::idle`].
    async fn until_idle(&self, done: impl Fn(&mut State) -> bool) {
        loop {
            let idle = self.0.idle.notified();
            tokio::pin!(idle);
            // Registered before the check, so work that ends in between still wakes the wait.
            idle.as_mut().enable();
            if done(&mut self.0.state.lock().expect("running orders")) {
                return;
            }
            idle.await;
        }
    }

    /// Stops new orders and waits until the running ones ended, then stops new background changes
    /// and waits up to `settle` until the running ones ended. The agent's own restart waits here,
    /// so it cuts off no action. Returns whether the background changes ended in time. New orders
    /// stay refused until [`Running::resume`].
    async fn drain(&self, settle: Duration) -> bool {
        self.until_idle(|state| {
            state.draining = true;
            state.running.is_empty()
        })
        .await;
        let background = self.until_idle(|state| {
            state.closed = true;
            state.background == 0
        });
        tokio::time::timeout(settle, background).await.is_ok()
    }

    /// Takes orders and background changes again, after a restart that did not happen.
    fn resume(&self) {
        {
            let mut state = self.0.state.lock().expect("running orders");
            state.draining = false;
            state.closed = false;
        }
        self.0.opened.notify_waiters();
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
        let entry = journal
            .get(&call.id)
            .map_err(|err| format!("operation.cancel_failed: could not read the journal: {err}"))?;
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

/// A background host change in progress; see [`Running::hold`].
#[must_use]
pub struct Background(Running);

impl Drop for Background {
    fn drop(&mut self) {
        let orders = &(self.0).0;
        let mut state = orders.state.lock().expect("running orders");
        state.background -= 1;
        if state.background == 0 {
            orders.idle.notify_waiters();
        }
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
    let ack_wait = consumer.info().await?.config.ack_wait;
    tracing::info!(consumer = %consumer_name, ?ack_wait, "pulling orders");
    // One message per pull: an order is taken only when a slot can run it.
    let mut messages = consumer
        .stream()
        .max_messages_per_batch(1)
        .messages()
        .await?;
    let running = bus.running.clone();
    pull(&running, &mut messages, move |message| {
        let message = message.map_err(|e| anyhow::anyhow!("pull orders: {e}"))?;
        let (bus, js, ctx) = (bus.clone(), js.clone(), Arc::clone(&ctx));
        Ok(async move { handle(&bus, &js, &ctx, message, runner, ack_wait).await })
    })
    .await
}

/// Takes one item at a time from `messages` and runs the work `handle` makes of it on its own
/// task, at most [`SLOTS`] at once. While the agent waits to restart itself it fetches nothing.
async fn pull<S, H, F>(running: &Running, messages: &mut S, handle: H) -> anyhow::Result<()>
where
    S: futures::Stream + Unpin,
    H: Fn(S::Item) -> anyhow::Result<F>,
    F: Future<Output = ()> + Send + 'static,
{
    let slots = Arc::new(tokio::sync::Semaphore::new(SLOTS));
    loop {
        let permit = Arc::clone(&slots).acquire_owned().await?;
        running.wait_open().await;
        let Some(item) = messages.next().await else {
            break;
        };
        let work = handle(item)?;
        tokio::spawn(async move {
            work.await;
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
    ack_wait: Duration,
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
    let recall = match bus.journal.recall(&order.id, &order.kind) {
        Ok(recall) => recall,
        Err(err) => {
            // Without the journal an interrupted write could run twice; leave the order unacknowledged.
            tracing::error!(%err, id = %order.id, "journal recall failed");
            return;
        }
    };
    active.resuming = recall == Recall::Resume;
    let answered = answer(
        &bus.journal,
        &bus.node,
        &bus.seal,
        &order,
        recall,
        |request| execute(bus, ctx, &message, request, runner, ack_wait, &active),
    )
    .await;
    let Some(Answered {
        result,
        fresh,
        after: swap,
    }) = answered
    else {
        return;
    };
    if swap.is_some() {
        // Closed before this order leaves the running set: no new order starts before the swap.
        bus.running.stop_taking();
    }
    drop(active);
    let receipt = Receipt {
        order: order.id.clone(),
        result: result.clone(),
    };
    let tries = if swap.is_some() {
        SWAP_RECEIPT_TRIES
    } else {
        1
    };
    if !retry(tries, || publish_receipt(bus, js, &receipt, fresh)).await {
        tracing::warn!(id = %order.id, "receipt not stored; the order comes back and the journal answers it");
        if let Some(plan) = swap {
            abandon_swap(bus, ctx, plan).await;
        }
        return;
    }
    let tries = if swap.is_some() { SWAP_ACK_TRIES } else { 1 };
    let acked = retry(tries, || async {
        match message.double_ack().await {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(%err, id = %order.id, "order ack failed");
                false
            }
        }
    })
    .await;
    if !acked && swap.is_some() {
        tracing::warn!(id = %order.id, "order not acknowledged; the journal answers it after the restart");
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

/// Runs `attempt` up to `tries` times, [`SWAP_RETRY_WAIT`] apart, until it succeeds.
async fn retry<F: Future<Output = bool>>(tries: usize, mut attempt: impl FnMut() -> F) -> bool {
    for n in 0..tries {
        if n > 0 {
            tokio::time::sleep(SWAP_RETRY_WAIT).await;
        }
        if attempt().await {
            return true;
        }
    }
    false
}

/// Gives up a swap whose order's receipt was never stored: the running version stays, the install
/// record says why, and the agent takes orders again.
async fn abandon_swap(bus: &Bus, ctx: &Arc<Context>, plan: agent_install::swap::Plan) {
    let ctx = Arc::clone(ctx);
    let _ = tokio::task::spawn_blocking(move || {
        agent_install::abandon(
            &super::tools::install_node(&ctx),
            &plan,
            "tool.agent_swap_receipt_unconfirmed",
            "the order's receipt was not stored, so the swap did not start",
        );
    })
    .await;
    bus.running.resume();
}

/// Starts the agent Tool's swap an action prepared, after its answer is in the journal, its
/// receipt stored and its order acknowledged. The swap restarts the agent; an order that comes
/// back after that gets the journal's answer, never a second swap.
async fn start_swap(bus: &Bus, ctx: &Arc<Context>, swap: Option<agent_install::swap::Plan>) {
    let Some(plan) = swap else {
        return;
    };
    let ctx = Arc::clone(ctx);
    let client = bus.client.clone();
    swap_when_drained(
        &bus.running,
        async move {
            let _ = client.flush().await;
        },
        move || agent_install::start(&super::tools::install_node(&ctx), &plan),
        BACKGROUND_SETTLE,
        SWAP_RESTART_WAIT,
    )
    .await;
}

/// Waits until the orders in flight ended and background changes settled (at most `settle`),
/// flushes, then runs `start` on a blocking thread. A swap that did not start opens the agent to
/// orders at once; one that started but did not restart the agent within `restart_wait` does so
/// then. Returns whether the swap started.
async fn swap_when_drained(
    running: &Running,
    flush: impl Future<Output = ()>,
    start: impl FnOnce() -> bool + Send + 'static,
    settle: Duration,
    restart_wait: Duration,
) -> bool {
    // The swap restarts this agent: the orders in flight end first, and no new one starts. Each of
    // them journals its answer before it leaves `running`, so a receipt the restart loses is
    // answered from the journal.
    if !running.drain(settle).await {
        tracing::warn!(
            ?settle,
            "background host changes did not end in time; the restart cuts them off"
        );
    }
    flush.await;
    let started = tokio::task::spawn_blocking(start).await.unwrap_or(false);
    if !started {
        tracing::warn!("the agent swap did not start; taking orders again");
        running.resume();
        return false;
    }
    let running = running.clone();
    tokio::spawn(async move {
        tokio::time::sleep(restart_wait).await;
        tracing::warn!("the agent swap did not restart this agent; taking orders again");
        running.resume();
    });
    true
}

/// Runs the action on a blocking thread and keeps the order alive with progress acknowledgements. Also returns the swap
/// an agent Tool write prepared on that thread.
async fn execute(
    bus: &Bus,
    ctx: &Arc<Context>,
    message: &jetstream::Message,
    req: ActionRequest,
    runner: Runner,
    ack_wait: Duration,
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
    let forward = async {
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
            }
        }
    };
    with_progress_ack(message, ack_wait, forward).await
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
    publish_stored(js, subject, receipt_headers(&receipt.order, fresh), body).await
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;

    /// A `nats-server -js` from `ORBIT_TEST_NATS_SERVER` on a port of its own choosing, stopped when dropped.
    struct Nats {
        _server: tokio::process::Child,
        url: String,
        _dir: tempfile::TempDir,
    }

    impl Nats {
        async fn start() -> Self {
            let binary = std::env::var("ORBIT_TEST_NATS_SERVER")
                .expect("set ORBIT_TEST_NATS_SERVER to the test binary");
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
                    return Self {
                        _server: server,
                        url,
                        _dir: dir,
                    };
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
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_long_import_keeps_its_order_alive_while_another_order_runs() {
        let nats = Nats::start().await;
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

    /// Once an order prepared a swap, the pull loop fetches no further order until the agent
    /// takes orders again.
    #[tokio::test]
    async fn the_pull_loop_takes_no_order_while_a_swap_is_pending() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let running = Running::default();
        let (tx, rx) = futures::channel::mpsc::unbounded::<&'static str>();
        let mut items = rx;
        let handled = Arc::new(AtomicUsize::new(0));
        // The agent Tool's order is still running when it closes the agent to new orders.
        let install = running.claim("op.tool-install.0").unwrap();
        running.stop_taking();
        drop(install);
        tx.unbounded_send("op.ping.0").unwrap();
        let loop_running = running.clone();
        let counter = Arc::clone(&handled);
        let pulling = tokio::spawn(async move {
            pull(&loop_running, &mut items, move |_| {
                let counter = Arc::clone(&counter);
                Ok(async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                })
            })
            .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            handled.load(Ordering::SeqCst),
            0,
            "an order was pulled while draining"
        );

        running.resume();
        tokio::time::timeout(Duration::from_secs(5), async {
            while handled.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the order is pulled once the agent takes orders again");
        drop(tx);
        assert!(
            pulling.await.unwrap().is_err(),
            "the loop ends with the stream"
        );
    }

    /// The swap waits for background host changes, at most `settle`; none starts meanwhile.
    #[tokio::test]
    async fn the_swap_waits_for_background_changes_up_to_a_bound() {
        let running = Running::default();
        let reconcile = running.hold().expect("no swap pending");
        let mut drained = std::pin::pin!(running.drain(Duration::from_secs(60)));
        assert!(futures::poll!(&mut drained).is_pending());
        assert!(
            running.hold().is_none(),
            "a change started while the swap is next"
        );
        drop(reconcile);
        assert_eq!(futures::poll!(&mut drained), std::task::Poll::Ready(true));

        // A stuck change cannot hold the update back forever.
        running.resume();
        let _stuck = running.hold().unwrap();
        assert!(!running.drain(Duration::from_millis(50)).await);
        running.resume();
        assert!(running.hold().is_some());
    }

    /// A swap that does not start opens the agent to orders at once; one that started keeps it
    /// closed until the restart wait ran out.
    #[tokio::test]
    async fn a_swap_that_does_not_start_takes_orders_again() {
        let running = Running::default();
        running.stop_taking();
        let started = swap_when_drained(
            &running,
            async {},
            || false,
            Duration::from_secs(1),
            Duration::from_secs(60),
        )
        .await;
        assert!(!started);
        assert!(running.claim("op.ping.0").is_ok());
        assert!(running.hold().is_some());

        running.stop_taking();
        let flushed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&flushed);
        let started = swap_when_drained(
            &running,
            async move { seen.store(true, std::sync::atomic::Ordering::SeqCst) },
            || true,
            Duration::from_secs(1),
            Duration::from_millis(100),
        )
        .await;
        assert!(started);
        assert!(
            flushed.load(std::sync::atomic::Ordering::SeqCst),
            "the swap started before the flush"
        );
        assert!(matches!(running.claim("op.ping.1"), Err(Busy::Draining)));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            running.claim("op.ping.1").is_ok(),
            "the agent never took orders again"
        );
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

        let mut drained = std::pin::pin!(running.drain(Duration::from_secs(1)));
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
        let entry = reopened.get("op.0").unwrap().unwrap();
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
        assert!(journal.get("op.1").unwrap().unwrap().result.is_none());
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
        assert_eq!(journal.get("op.1").unwrap().unwrap().result, Some(result));

        std::fs::write(dir.path().join("op.corrupt.json"), b"{bad").unwrap();
        let err = running.cancel(&journal, cancel("op.corrupt")).unwrap_err();
        assert!(err.starts_with("operation.cancel_failed:"), "{err}");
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

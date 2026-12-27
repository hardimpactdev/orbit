//! This node's end of the Hub's orders on the message bus. The bus is not trusted: an order counts only when the Hub signed
//! it for this node and it has not expired ([`orbit_bus_proto::order`]). Whatever fails that check leaves no trace in the
//! journal.
//!
//! The order id alone tells whether an order is new. One that ran is answered from the [`Journal`], and one that runs is
//! waited for. So the Hub sends an order again whenever it lost the answer, such as after its own restart or the agent's.
//!
//! At most [`ORDER_SLOTS`] orders run at once, so a long one holds one slot and never holds up the others. What a platform
//! does with an order is its [`Handler`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use orbit_bus_proto::order::Order;
use orbit_bus_proto::{MAX_PAYLOAD, Refusal, code, fleet};
use orbit_proto::rpc::{self, OrderOutcomeReply};
use orbit_proto::{
    ActionRequest, ActionResult, ORDER_SLOTS, ORDER_UNAVAILABLE as UNAVAILABLE, is_order_id,
};
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::bus::{Bus, Leaving, Serving};
use crate::journal::{Journal, Recall};
use crate::lane::HubKey;

/// How long an answer gets to leave before the agent does what ends its own connection.
const ANSWER: Duration = Duration::from_secs(1);

type Outcome = Result<ActionResult, Refusal>;

/// Why an order cannot start right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimBusy {
    /// Another task in this agent holds the order, such as its cancellation.
    Running,
    /// The agent is about to restart itself and takes no new orders.
    Draining,
}

/// One order to carry out.
#[derive(Debug)]
pub struct Job {
    /// Its action.
    pub request: ActionRequest,
    /// It began before the agent restarted, and may have changed something.
    pub resuming: bool,
    /// When the Hub gives it up.
    pub expires_at: DateTime<Utc>,
    /// Cancelled when the Hub cancels the call. The action should stop then and say so in its result.
    pub cancel: CancellationToken,
}

/// What the Linux and the macOS agent each do with an order.
pub trait Handler: Send + Sync + 'static {
    /// Held from before the journal notes the order's start until its result is stored.
    type Claim: Send + Sync;
    /// Work the result leaves for after its answer, such as the agent's own swap.
    type After: Send;

    /// Claims the order `id`, or says why it cannot start now.
    ///
    /// # Errors
    /// [`ClaimBusy`].
    fn claim(&self, id: &str) -> Result<Self::Claim, ClaimBusy>;

    /// Carries out the order.
    fn execute(
        &self,
        claim: &Self::Claim,
        job: Job,
    ) -> impl Future<Output = (ActionResult, Option<Self::After>)> + Send;

    /// Called once the result is stored, right before the claim goes.
    fn before_release(&self, _after: Option<&mut Self::After>) {}

    /// Called once the result of an order that ran is stored and its answer had time to leave. The restart that `after`
    /// brings loses nothing: the Hub calls again, and the journal answers.
    fn stored(
        &self,
        kind: &str,
        result: &ActionResult,
        after: Option<Self::After>,
    ) -> impl Future<Output = ()> + Send;

    /// The Hub recorded `result`, with which this node leaves the fleet: the agent stops and deletes what it holds.
    fn leave(&self, _result: &ActionResult) -> impl Future<Output = ()> + Send {
        async {}
    }
}

/// An order that runs now.
#[derive(Debug, Clone)]
struct Running {
    kind: String,
    outcome: watch::Receiver<Option<Outcome>>,
    cancel: CancellationToken,
    /// The number of the delivery that came last. Only that one may cancel the action.
    owner: Arc<AtomicU64>,
}

/// The orders of this node.
#[derive(Debug)]
pub struct BusOrders<H> {
    node: String,
    hub_key: HubKey,
    journal: Journal,
    handler: H,
    slots: Semaphore,
    running: Mutex<HashMap<String, Running>>,
}

/// Takes an order out of the running ones, also when its action panicked.
struct Ended<H>(Arc<BusOrders<H>>, String);

impl<H> Drop for Ended<H> {
    fn drop(&mut self) {
        self.0.running().remove(&self.1);
    }
}

/// Held by one delivery while it waits. Dropped before it is disarmed, it cancels the action, unless the order was
/// delivered again since: the end of an earlier call, such as one of a Hub that restarted, says nothing about the newer.
/// Nor does it when the agent itself leaves the connection.
struct CancelOnDrop<H> {
    orders: Arc<BusOrders<H>>,
    generation: u64,
    owner: Arc<AtomicU64>,
    cancel: CancellationToken,
    leaving: Leaving,
    armed: bool,
}

impl<H> Drop for CancelOnDrop<H> {
    fn drop(&mut self) {
        // Deliveries join under this lock, so none does between the look and the cancellation.
        let _joining = self.orders.running();
        let newest = self.generation == self.owner.load(Ordering::Acquire);
        if self.armed && newest && !self.leaving.is_set() {
            self.cancel.cancel();
        }
    }
}

impl<H> BusOrders<H> {
    fn running(&self) -> MutexGuard<'_, HashMap<String, Running>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The journal the orders are kept in.
    pub const fn journal(&self) -> &Journal {
        &self.journal
    }

    /// How many orders run now, those that wait for a slot included.
    pub fn count(&self) -> usize {
        self.running().len()
    }

    /// What became of the order `id`, after up to `wait` when it runs now. It starts nothing.
    ///
    /// # Errors
    /// The id is malformed, or the journal cannot be read.
    pub async fn outcome(&self, id: &str, wait: Duration) -> Result<OrderOutcomeReply, String> {
        if !is_order_id(id) {
            return Err("validation.failed: invalid order id".into());
        }
        let running = self.running().get(id).cloned();
        if let Some(mut running) = running {
            let ended = running.outcome.wait_for(Option::is_some);
            match tokio::time::timeout(wait, ended).await {
                Err(_) => return Ok(OrderOutcomeReply::Running),
                Ok(Ok(outcome)) => {
                    if let Some(Ok(result)) = &*outcome {
                        return Ok(OrderOutcomeReply::Ended(result.clone()));
                    }
                }
                Ok(Err(_)) => {}
            }
        }
        let entry = self.journal.get(id).map_err(|err| {
            tracing::error!(%err, %id, "journal read failed");
            "order.outcome_unreadable: could not read the journal".to_owned()
        })?;
        Ok(match entry {
            None => OrderOutcomeReply::Unknown,
            Some(entry) => entry
                .result
                .map_or(OrderOutcomeReply::Interrupted, OrderOutcomeReply::Ended),
        })
    }
}

impl<H: Handler> BusOrders<H> {
    /// Open one of these per journal.
    #[must_use]
    pub fn new(node: String, hub_key: HubKey, journal: Journal, handler: H) -> Arc<Self> {
        Arc::new(Self {
            node,
            hub_key,
            journal,
            handler,
            slots: Semaphore::new(ORDER_SLOTS),
            running: Mutex::default(),
        })
    }

    /// Takes the Hub's orders from `bus` until the answer is dropped.
    pub fn serve(self: &Arc<Self>, bus: &Bus) -> Serving {
        let orders = Arc::clone(self);
        bus.serve_calls(fleet::ORDER, move |signed, leaving| {
            let orders = Arc::clone(&orders);
            async move {
                let result = orders.answer(&signed, leaving).await?;
                Ok(encode(&result))
            }
        })
    }

    /// Answers one delivery of an order. The action runs on its own: it goes on when the future of this call is held by
    /// nobody but a caller that left. When the future of the newest delivery is dropped, which the bus does for a call that
    /// is cancelled, the action is cancelled, unless the agent is `leaving` the connection.
    ///
    /// # Errors
    /// The order is not the Hub's for this node now, or [`UNAVAILABLE`]: nothing ran, or what ran is not known, and the Hub
    /// sends the order again.
    pub async fn answer(self: &Arc<Self>, signed: &[u8], leaving: Leaving) -> Outcome {
        let invalid = |why: &str| Refusal::new(code::ORDER_INVALID, why);
        let key = self.hub_key.get();
        let key = key.ok_or_else(|| invalid("this node has pinned no key of the Hub"))?;
        let order = Order::verify(signed, &key, &self.node, Utc::now().timestamp())?;
        if !is_order_id(&order.order_id) {
            return Err(invalid("the order's id is malformed"));
        }
        let (mut running, mut cancel) = self.join(order, leaving)?;
        let outcome = running.outcome.wait_for(Option::is_some).await;
        cancel.armed = false;
        // The action ended without a result when the sender is gone.
        let outcome = outcome.ok().and_then(|outcome| outcome.clone());
        outcome.unwrap_or_else(|| Err(unavailable(&"the action ended without a result")))
    }

    /// The Hub recorded the result of the removal `id`, so nobody will ask this node for it again. Until now the journal
    /// and the node's key had to stay. Call it within the agent's runtime.
    ///
    /// # Errors
    /// The order is no removal that succeeded here.
    pub fn confirm_removal(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let entry = self.journal.get(id).map_err(|err| {
            tracing::error!(%err, %id, "journal read failed");
            "order.outcome_unreadable: could not read the journal".to_owned()
        })?;
        let result = entry
            .filter(|entry| entry.kind == orbit_proto::action::NODE_REMOVE)
            .and_then(|entry| entry.result)
            .filter(|result| result.ok)
            .ok_or("node.not_removed: this node has no such removal")?;
        let orders = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(ANSWER).await;
            orders.handler.leave(&result).await;
        });
        Ok(())
    }

    /// The run of `order`, the one that goes on already or a new one, and this delivery's hold on it.
    fn join(
        self: &Arc<Self>,
        order: Order,
        leaving: Leaving,
    ) -> Result<(Running, CancelOnDrop<H>), Refusal> {
        let hold = |running: &Running| CancelOnDrop {
            orders: Arc::clone(self),
            generation: running.owner.fetch_add(1, Ordering::AcqRel) + 1,
            owner: Arc::clone(&running.owner),
            cancel: running.cancel.clone(),
            leaving,
            armed: true,
        };
        let mut all = self.running();
        if let Some(running) = all.get(&order.order_id) {
            if running.kind == order.kind {
                return Ok((running.clone(), hold(running)));
            }
            let other = "the order's id names an order of another kind";
            return Err(Refusal::new(code::ORDER_INVALID, other));
        }
        let (sender, outcome) = watch::channel(None);
        let running = Running {
            kind: order.kind.clone(),
            outcome,
            cancel: CancellationToken::new(),
            owner: Arc::default(),
        };
        let held = hold(&running);
        all.insert(order.order_id.clone(), running.clone());
        drop(all);
        let ended = Ended(Arc::clone(self), order.order_id.clone());
        let (orders, cancel) = (Arc::clone(self), running.cancel.clone());
        tokio::spawn(async move {
            let kind = order.kind.clone();
            let (outcome, ran) = match orders.run(order, cancel).await {
                Ok((result, ran)) => (Ok(result), ran),
                Err(refusal) => (Err(refusal), None),
            };
            // The journal holds the result before the order counts as ended, so no delivery in between runs it again.
            drop(ended);
            sender.send_replace(Some(outcome.clone()));
            if let (Ok(result), Some(Ran { after })) = (outcome, ran) {
                if after.is_some() {
                    tokio::time::sleep(ANSWER).await;
                }
                orders.handler.stored(&kind, &result, after).await;
            }
        });
        Ok((running, held))
    }

    fn recall(&self, id: &str, kind: &str) -> Result<Recall, Refusal> {
        self.journal
            .recall(id, kind)
            .map_err(|err| unavailable(&err))
    }

    /// The order's result, and what is left to do when it ran just now.
    async fn run(
        &self,
        mut order: Order,
        cancel: CancellationToken,
    ) -> Result<(ActionResult, Option<Ran<H::After>>), Refusal> {
        let params = Zeroizing::new(std::mem::take(&mut order.params));
        let (id, kind) = (&order.order_id, &order.kind);
        // An answer needs no slot, also while the agent takes no new orders.
        if let Recall::Answer(result) = self.recall(id, kind)? {
            return Ok((result, None));
        }
        let _slot = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let result = ActionResult::failure(uuid::Uuid::nil(), rpc::cancelled());
                self.store(id, kind, &result)?;
                return Ok((result, None));
            }
            slot = self.slots.acquire() => slot.map_err(|err| unavailable(&err))?,
        };
        let claim = self.handler.claim(id).map_err(|busy| {
            tracing::info!(%id, %kind, ?busy, "the order cannot start now");
            Refusal::new(UNAVAILABLE, "the node takes no order now; send it again")
        })?;
        // Again under the claim: a cancellation may have fenced the order meanwhile.
        let resuming = match self.recall(id, kind)? {
            Recall::Answer(result) => return Ok((result, None)),
            Recall::New => false,
            Recall::Resume => true,
        };
        if Utc::now().timestamp() >= order.expires_at {
            return Err(Refusal::new(code::ORDER_EXPIRED, "the order has expired"));
        }
        let invalid = |why| Refusal::new(code::ORDER_INVALID, why);
        let expires_at = DateTime::from_timestamp(order.expires_at, 0)
            .ok_or_else(|| invalid("the order's time is malformed"))?;
        // Its message could quote the parameters.
        let params =
            serde_json::from_slice(&params).map_err(|_| invalid("the parameters are no JSON"))?;
        if !resuming {
            let started = self.journal.start(id, kind);
            started.map_err(|err| unavailable(&err))?;
        }
        tracing::info!(%id, %kind, resuming, "order");
        let job = Job {
            request: ActionRequest {
                id: uuid::Uuid::new_v4(),
                kind: kind.clone(),
                params,
            },
            resuming,
            expires_at,
            cancel,
        };
        let (result, mut after) = self.handler.execute(&claim, job).await;
        self.store(id, kind, &result)?;
        self.handler.before_release(after.as_mut());
        drop(claim);
        Ok((result, Some(Ran { after })))
    }

    fn store(&self, id: &str, kind: &str, result: &ActionResult) -> Result<(), Refusal> {
        let stored = self.journal.put(id, kind, result);
        stored.map_err(|err| unavailable(&err))
    }
}

/// An order that ran just now, with what it left to do.
struct Ran<T> {
    after: Option<T>,
}

fn unavailable(why: &dyn std::fmt::Display) -> Refusal {
    tracing::error!(%why, "an order could not be journaled");
    Refusal::new(
        UNAVAILABLE,
        "the node could not journal the order; send it again",
    )
}

/// The result as the Hub gets it. One that fits no message would never arrive, so the Hub learns that instead.
fn encode(result: &ActionResult) -> Bytes {
    let bytes = serde_json::to_vec(result).unwrap_or_default();
    if (1..=MAX_PAYLOAD).contains(&bytes.len()) {
        return bytes.into();
    }
    let too_large = orbit_proto::ActionError::coded(
        "order.result_too_large",
        "the action ended, and its result does not fit one message",
    );
    let failed = ActionResult::failure(result.id, too_large);
    serde_json::to_vec(&failed).unwrap_or_default().into()
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use chrono::{TimeDelta, Utc};
    use ed25519_dalek::{Signer as _, SigningKey};
    use futures::future::BoxFuture;
    use orbit_bus_proto::ticket;
    use orbit_proto::action;
    use serde_json::json;
    use tokio::sync::Notify;

    use super::*;
    use crate::test_bus::{Fleet, SOON, within};

    const WRITE: &str = action::DATABASE_WRITE;

    type Script = Box<dyn Fn(Job) -> BoxFuture<'static, ActionResult> + Send + Sync>;

    /// Runs each order as the test says, and counts.
    #[derive(Default)]
    struct Scripted {
        script: Mutex<Option<Arc<Script>>>,
        runs: AtomicUsize,
        draining: AtomicBool,
        swap: AtomicBool,
        /// What happened after the results, in order.
        after: Mutex<Vec<&'static str>>,
    }

    impl Handler for Scripted {
        type Claim = ();
        type After = ();

        fn claim(&self, _: &str) -> Result<(), ClaimBusy> {
            if self.draining.load(Ordering::SeqCst) {
                return Err(ClaimBusy::Draining);
            }
            Ok(())
        }

        async fn execute(&self, (): &(), job: Job) -> (ActionResult, Option<()>) {
            let run = self.runs.fetch_add(1, Ordering::SeqCst);
            assert_eq!(job.request.params, json!({"password": "hunter2"}));
            let script = self.script.lock().unwrap().clone();
            let result = match script {
                Some(script) => script(job).await,
                None => ActionResult::success(job.request.id, json!({"run": run})),
            };
            (result, self.swap.load(Ordering::SeqCst).then_some(()))
        }

        fn before_release(&self, after: Option<&mut ()>) {
            if after.is_some() {
                self.draining.store(true, Ordering::SeqCst);
            }
        }

        async fn stored(&self, _: &str, _: &ActionResult, after: Option<()>) {
            if after.is_some() {
                self.after.lock().unwrap().push("swap");
            }
        }

        async fn leave(&self, _: &ActionResult) {
            self.after.lock().unwrap().push("leave");
        }
    }

    struct Node {
        dir: tempfile::TempDir,
        key: SigningKey,
        orders: Arc<BusOrders<Scripted>>,
    }

    fn open(dir: &Path, key: &SigningKey) -> Arc<BusOrders<Scripted>> {
        let hub_key = HubKey::new(Some(key.verifying_key().to_bytes()));
        let journal = Journal::open(&dir.join("journal")).unwrap();
        BusOrders::new("studio".into(), hub_key, journal, Scripted::default())
    }

    fn order(id: &str, kind: &str) -> Order {
        Order {
            order_id: id.into(),
            kind: kind.into(),
            node: "studio".into(),
            expires_at: (Utc::now() + TimeDelta::hours(2)).timestamp(),
            params: br#"{"password":"hunter2"}"#.to_vec(),
        }
    }

    impl Node {
        fn new() -> Self {
            let (dir, key) = (
                tempfile::tempdir().unwrap(),
                SigningKey::from_bytes(&[7; 32]),
            );
            Self {
                orders: open(dir.path(), &key),
                dir,
                key,
            }
        }

        /// Runs every later order with `script`.
        fn script<F>(&self, script: impl Fn(Job) -> F + Send + Sync + 'static)
        where
            F: Future<Output = ActionResult> + Send + 'static,
        {
            let script: Script = Box::new(move |job| Box::pin(script(job)));
            *self.orders.handler.script.lock().unwrap() = Some(Arc::new(script));
        }

        async fn deliver(&self, signed: &[u8]) -> Outcome {
            self.orders.answer(signed, Leaving::default()).await
        }

        /// Delivers on a task of its own.
        fn delivery(&self, signed: &[u8]) -> tokio::task::JoinHandle<Outcome> {
            let (orders, signed) = (Arc::clone(&self.orders), signed.to_vec());
            tokio::spawn(async move { orders.answer(&signed, Leaving::default()).await })
        }

        async fn send(&self, order: &Order) -> Outcome {
            self.deliver(&order.sign(&self.key).unwrap()).await
        }

        fn runs(&self) -> usize {
            self.orders.handler.runs.load(Ordering::SeqCst)
        }

        fn journaled(&self) -> usize {
            let journal = self.dir.path().join("journal");
            std::fs::read_dir(journal).unwrap().count()
        }
    }

    #[tokio::test]
    async fn what_the_hub_did_not_sign_for_this_node_never_reaches_the_journal() {
        let node = Node::new();
        let good = order("op.write.0", WRITE);
        let signed = good.sign(&node.key).unwrap();
        let body = signed[64..].to_vec();
        let under = |context: &[u8]| {
            let signature = node.key.sign(&[context, &body].concat()).to_bytes();
            [&signature[..], &body].concat()
        };
        let sign = |order: Order| order.sign(&node.key).unwrap();
        let mut altered = signed.clone();
        *altered.last_mut().unwrap() ^= 1;
        let elsewhere = Order {
            node: "beast".into(),
            ..good.clone()
        };
        let expired = Order {
            expires_at: Utc::now().timestamp() - 1,
            ..good.clone()
        };
        let stranger = good.sign(&SigningKey::from_bytes(&[8; 32])).unwrap();
        for (what, bytes, expected) in [
            ("unsigned", body.clone(), code::ORDER_INVALID),
            ("altered", altered, code::ORDER_INVALID),
            ("another key", stranger, code::ORDER_INVALID),
            (
                "a bulk ticket's context",
                under(b"orbit-transfer-ticket:v1\0"),
                code::ORDER_INVALID,
            ),
            (
                "a Conn ticket's context",
                under(ticket::CONTEXT),
                code::ORDER_INVALID,
            ),
            ("redirected", sign(elsewhere), code::ORDER_WRONG_NODE),
            ("expired", sign(expired), code::ORDER_EXPIRED),
            (
                "an id that is a path",
                sign(order("../x", WRITE)),
                code::ORDER_INVALID,
            ),
        ] {
            let refusal = node.deliver(&bytes).await.unwrap_err();
            assert_eq!(refusal.code, expected, "{what}");
            assert!(!refusal.message.contains("hunter2"), "{what}");
            assert_eq!((node.runs(), node.journaled()), (0, 0), "{what}");
        }
        let unpinned = BusOrders::new(
            "studio".into(),
            HubKey::default(),
            node.orders.journal.clone(),
            Scripted::default(),
        );
        assert!(unpinned.answer(&signed, Leaving::default()).await.is_err());
        assert_eq!(node.journaled(), 0);
        // The order itself counts.
        assert!(node.deliver(&signed).await.unwrap().ok);
        assert_eq!((node.runs(), node.journaled()), (1, 1));
    }

    #[tokio::test]
    async fn an_order_that_ran_is_answered_and_not_run_again() {
        let mut node = Node::new();
        let first = node.send(&order("op.write.0", WRITE)).await.unwrap();
        // The agent restarted, and so did the Hub, which signs the order anew.
        node.orders = open(node.dir.path(), &node.key);
        let mut again = order("op.write.0", WRITE);
        again.expires_at += 60;
        assert_eq!(node.send(&again).await.unwrap(), first);
        assert_eq!(node.runs(), 0);
        // Its id under another kind gets neither a run nor the result.
        let other = node.send(&order("op.write.0", action::PING)).await.unwrap();
        assert!(!other.ok);
        // One that began before the agent stopped, and may run once at most.
        node.orders.journal.start("op.write.1", WRITE).unwrap();
        let interrupted = node.send(&order("op.write.1", WRITE)).await.unwrap();
        assert_eq!(
            interrupted.error_code.as_deref(),
            Some("database.write_outcome_unknown")
        );
        assert_eq!(node.runs(), 0);
    }

    #[tokio::test]
    async fn an_order_sent_again_joins_the_run_that_goes_on() {
        let node = Node::new();
        let signed = order("op.write.0", WRITE).sign(&node.key).unwrap();
        let (began, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        node.script({
            let (began, go) = (Arc::clone(&began), Arc::clone(&go));
            move |job| {
                let (began, go) = (Arc::clone(&began), Arc::clone(&go));
                async move {
                    began.notify_one();
                    go.notified().await;
                    ActionResult::success(job.request.id, json!({"once": true}))
                }
            }
        });
        let first = node.delivery(&signed);
        began.notified().await;
        let id = "op.write.0";
        let outcome = |wait| node.orders.outcome(id, Duration::from_millis(wait));
        assert_eq!(outcome(0).await.unwrap(), OrderOutcomeReply::Running);
        assert_eq!(node.orders.count(), 1);
        let mut second = std::pin::pin!(node.deliver(&signed));
        let early = tokio::time::timeout(Duration::from_millis(50), &mut second).await;
        assert!(early.is_err(), "it was answered before the run ended");
        let other = node.send(&order("op.write.0", action::PING)).await;
        assert_eq!(other.unwrap_err().code, code::ORDER_INVALID);
        go.notify_one();
        let result = second.await.unwrap();
        assert_eq!(result, first.await.unwrap().unwrap());
        assert_eq!(result.output, json!({"once": true}));
        assert_eq!(node.runs(), 1);
        assert_eq!(node.orders.count(), 0);
        assert_eq!(outcome(0).await.unwrap(), OrderOutcomeReply::Ended(result));
    }

    #[tokio::test]
    async fn an_outcome_is_told_without_starting_anything() {
        let node = Node::new();
        let outcome = async |id: &str| node.orders.outcome(id, Duration::ZERO).await;
        assert_eq!(outcome("op.1").await.unwrap(), OrderOutcomeReply::Unknown);
        node.orders.journal.start("op.1", WRITE).unwrap();
        let interrupted = outcome("op.1").await.unwrap();
        assert_eq!(interrupted, OrderOutcomeReply::Interrupted);
        assert!(outcome("../x").await.is_err());
        assert_eq!(node.runs(), 0);
    }

    /// Stops when it is cancelled, or ends well when it is let go.
    fn stoppable(node: &Node) -> (Arc<Notify>, Arc<Notify>) {
        let (began, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let signals = (Arc::clone(&began), Arc::clone(&go));
        node.script(move |job| {
            let (began, go) = (Arc::clone(&began), Arc::clone(&go));
            async move {
                began.notify_one();
                tokio::select! {
                    () = job.cancel.cancelled() => {
                        ActionResult::failure(job.request.id, rpc::cancelled())
                    }
                    () = go.notified() => ActionResult::success(job.request.id, json!({})),
                }
            }
        });
        signals
    }

    #[tokio::test]
    async fn a_cancelled_call_cancels_the_action_and_its_result_is_kept() {
        let node = Node::new();
        let signed = order("op.write.0", WRITE).sign(&node.key).unwrap();
        let (began, _go) = stoppable(&node);
        let call = node.delivery(&signed);
        began.notified().await;
        // The bus drops the call's future.
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        let result = node.deliver(&signed).await.unwrap();
        assert_eq!(result.error_code.as_deref(), Some(rpc::CANCELLED));
        assert_eq!(node.runs(), 1);
    }

    /// The Hub restarted and sent the order again. Its first call ends late, and that must not stop what the second one
    /// waits for. The second one can stop it, also while the first is still held.
    #[tokio::test]
    async fn only_the_newest_delivery_cancels_the_action() {
        for first_ends in [true, false] {
            let node = Node::new();
            let signed = order("op.write.0", WRITE).sign(&node.key).unwrap();
            let (began, go) = stoppable(&node);
            let first = node.delivery(&signed);
            began.notified().await;
            let second = node.delivery(&signed);
            // On this one thread the second delivery joins before the test goes on.
            tokio::task::yield_now().await;
            let running = node.orders.running().get("op.write.0").cloned().unwrap();
            if first_ends {
                first.abort();
                assert!(first.await.unwrap_err().is_cancelled());
                assert!(!running.cancel.is_cancelled());
                go.notify_one();
                assert!(second.await.unwrap().unwrap().ok);
            } else {
                second.abort();
                assert!(second.await.unwrap_err().is_cancelled());
                assert!(running.cancel.is_cancelled());
                let result = first.await.unwrap().unwrap();
                assert_eq!(result.error_code.as_deref(), Some(rpc::CANCELLED));
            }
        }
    }

    #[tokio::test]
    async fn an_action_that_panics_leaves_its_order_free() {
        let node = Node::new();
        let signed = order("op.setup.0", action::INSTANCE_SETUP);
        let signed = signed.sign(&node.key).unwrap();
        node.script(|_| async { panic!("a broken action") });
        let refusal = node.deliver(&signed).await.unwrap_err();
        assert_eq!(refusal.code, UNAVAILABLE);
        // It began, so it recovers.
        node.script(|job| async move {
            assert!(job.resuming);
            ActionResult::success(job.request.id, json!({}))
        });
        assert!(node.deliver(&signed).await.unwrap().ok);
        assert_eq!(node.runs(), 2);
    }

    /// An agent that is about to restart starts nothing, and leaves nothing in the journal that would make the order
    /// count as begun. It still answers what ran.
    #[tokio::test]
    async fn a_draining_agent_starts_no_order_and_answers_what_ran() {
        let node = Node::new();
        let ran = node.send(&order("op.write.0", WRITE)).await.unwrap();
        node.orders.handler.draining.store(true, Ordering::SeqCst);
        let refused = node.send(&order("op.write.1", WRITE)).await.unwrap_err();
        assert_eq!(refused.code, UNAVAILABLE);
        assert_eq!(node.journaled(), 1);
        assert_eq!(node.send(&order("op.write.0", WRITE)).await.unwrap(), ran);
        node.orders.handler.draining.store(false, Ordering::SeqCst);
        assert!(node.send(&order("op.write.1", WRITE)).await.unwrap().ok);
    }

    /// One order more than there are slots waits, starts nothing meanwhile, and is fenced when it is cancelled.
    #[tokio::test]
    async fn an_order_that_waits_for_a_slot_can_be_cancelled() {
        let node = Node::new();
        let (began, go) = stoppable(&node);
        let mut running = Vec::new();
        for n in 0..ORDER_SLOTS {
            let signed = order(&format!("op.run.{n}"), WRITE)
                .sign(&node.key)
                .unwrap();
            running.push(node.delivery(&signed));
            began.notified().await;
        }
        let signed = order("op.late.0", WRITE).sign(&node.key).unwrap();
        let waiting = node.delivery(&signed);
        tokio::task::yield_now().await;
        waiting.abort();
        assert!(waiting.await.unwrap_err().is_cancelled());
        let result = node.deliver(&signed).await.unwrap();
        assert_eq!(result.error_code.as_deref(), Some(rpc::CANCELLED));
        assert_eq!(node.runs(), ORDER_SLOTS);
        for _ in &running {
            go.notify_one();
            tokio::task::yield_now().await;
        }
        for call in running {
            assert!(call.await.unwrap().unwrap().ok);
        }
    }

    /// The agent's own swap waits for the answer to leave, and no order starts in between.
    #[tokio::test(start_paused = true)]
    async fn what_a_result_leaves_to_do_comes_after_its_answer() {
        let node = Node::new();
        node.orders.handler.swap.store(true, Ordering::SeqCst);
        assert!(
            node.send(&order("op.swap.0", action::TOOL_UPDATE))
                .await
                .unwrap()
                .ok
        );
        assert!(node.orders.handler.after.lock().unwrap().is_empty());
        let late = node.send(&order("op.swap.1", action::TOOL_UPDATE)).await;
        assert_eq!(late.unwrap_err().code, UNAVAILABLE);
        tokio::time::sleep(ANSWER * 2).await;
        assert_eq!(*node.orders.handler.after.lock().unwrap(), ["swap"]);
    }

    /// The Hub can go before it recorded that the node left. The node keeps the answer, also for the agent's next run, until
    /// the Hub says that it has it.
    #[tokio::test(start_paused = true)]
    async fn a_removed_node_leaves_only_once_the_hub_recorded_it() {
        let node = Node::new();
        let removal = order("op.remove.agent", action::NODE_REMOVE);
        assert!(node.send(&removal).await.unwrap().ok);
        assert!(node.send(&order("op.write.0", WRITE)).await.unwrap().ok);
        tokio::time::sleep(ANSWER * 60).await;
        assert!(node.orders.handler.after.lock().unwrap().is_empty());
        let told = node.orders.outcome("op.remove.agent", Duration::ZERO).await;
        assert!(matches!(told, Ok(OrderOutcomeReply::Ended(result)) if result.ok));
        for other in ["op.write.0", "op.remove.unknown", "../x"] {
            assert!(node.orders.confirm_removal(other).is_err(), "{other}");
        }
        node.orders.confirm_removal("op.remove.agent").unwrap();
        tokio::time::sleep(ANSWER * 2).await;
        assert_eq!(*node.orders.handler.after.lock().unwrap(), ["leave"]);
    }

    /// The bus goes away while an order runs. The run goes on, and the Hub gets its result when it calls again.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_order_whose_call_was_lost_is_answered_when_it_comes_again() {
        let mut fleet = Fleet::new("studio").await;
        let bus = fleet.agent();
        let node = Node::new();
        let hub_key = HubKey::new(Some(fleet.hub_key.verifying_key().to_bytes()));
        let journal = Journal::open(&node.dir.path().join("journal")).unwrap();
        let orders = BusOrders::new("studio".into(), hub_key, journal, Scripted::default());
        let node = Node { orders, ..node };
        let (began, go) = stoppable(&node);
        let _serving = node.orders.serve(&bus);
        let signed = order("op.write.0", WRITE).sign(&fleet.hub_key).unwrap();
        fleet.reached(&bus).await;
        let first = {
            let (hub, signed) = (fleet.hub(), signed.clone());
            tokio::spawn(async move {
                let subject = fleet::to_node("studio", fleet::ORDER);
                loop {
                    let answer = hub.call(&subject, signed.clone().into(), SOON).await;
                    if !matches!(&answer, Err(e) if e.code() == Some(code::NO_SERVICE)) {
                        return answer;
                    }
                }
            })
        };
        began.notified().await;
        fleet.move_bus().await;
        assert!(first.await.unwrap().is_err());
        go.notify_one();
        let answer = fleet.call(fleet::ORDER, signed).await.unwrap();
        let result: ActionResult = serde_json::from_slice(&answer).unwrap();
        assert!(result.ok, "{result:?}");
        assert_eq!(node.runs(), 1);
        within(|| node.orders.running().is_empty()).await;
    }
}

//! This node's end of the Hub's orders on the message bus. The bus is not trusted: an order counts only when the Hub signed
//! it for this node and it has not expired ([`orbit_bus_proto::order`]). Whatever fails that check leaves no trace in the
//! journal.
//!
//! The order id alone tells whether an order is new. One that ran is answered from the [`Journal`], and one that runs is
//! waited for. So the Hub sends an order again whenever it lost the answer, such as after its own restart.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use orbit_bus_proto::order::Order;
use orbit_bus_proto::{Refusal, code};
use orbit_proto::{ActionRequest, ActionResult, is_order_id};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::journal::{Journal, Recall};
use crate::lane::HubKey;

/// The node could not write its journal. Nothing ran, or what ran is not known: the Hub sends the order again.
pub const UNAVAILABLE: &str = "order.unavailable";

type Outcome = Result<ActionResult, Refusal>;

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
pub struct BusOrders {
    node: String,
    hub_key: HubKey,
    journal: Journal,
    running: Mutex<HashMap<String, Running>>,
}

/// Takes an order out of the running ones, also when its action panicked.
struct Ended(Arc<BusOrders>, String);

impl Drop for Ended {
    fn drop(&mut self) {
        self.0.running().remove(&self.1);
    }
}

/// Held by one delivery while it waits. Dropped before it is disarmed, it cancels the action, unless the order was
/// delivered again since: the end of an earlier call, such as one of a Hub that restarted, says nothing about the newer.
struct CancelOnDrop {
    orders: Arc<BusOrders>,
    generation: u64,
    owner: Arc<AtomicU64>,
    cancel: CancellationToken,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        // Deliveries join under this lock, so none does between the look and the cancellation.
        let _joining = self.orders.running();
        if self.armed && self.generation == self.owner.load(Ordering::Acquire) {
            self.cancel.cancel();
        }
    }
}

impl BusOrders {
    /// Open one of these per journal.
    #[must_use]
    pub fn new(node: String, hub_key: HubKey, journal: Journal) -> Arc<Self> {
        Arc::new(Self {
            node,
            hub_key,
            journal,
            running: Mutex::default(),
        })
    }

    fn running(&self) -> MutexGuard<'_, HashMap<String, Running>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Answers one delivery of an order. `run` runs its action when the order is new here, or when it began before the
    /// agent restarted and may run again; the flag says which. The action runs on its own: it goes on when the future of
    /// this call is held by nobody but a caller that left. When the future of the newest delivery is dropped, which the bus
    /// does for a call that is cancelled, the action's token is cancelled, and it should stop and say so in its result.
    ///
    /// # Errors
    /// The order is not the Hub's for this node now, or [`UNAVAILABLE`].
    pub async fn answer<F, Fut>(self: &Arc<Self>, signed: &[u8], run: F) -> Outcome
    where
        F: FnOnce(ActionRequest, bool, CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = ActionResult> + Send + 'static,
    {
        let invalid = |why: &str| Refusal::new(code::ORDER_INVALID, why);
        let key = self.hub_key.get();
        let key = key.ok_or_else(|| invalid("this node has pinned no key of the Hub"))?;
        let now = chrono::Utc::now().timestamp();
        let order = Order::verify(signed, &key, &self.node, now)?;
        if !is_order_id(&order.order_id) {
            return Err(invalid("the order's id is malformed"));
        }
        let (mut running, mut cancel) = self.join(order, run)?;
        let outcome = running.outcome.wait_for(Option::is_some).await;
        cancel.armed = false;
        // The action ended without a result when the sender is gone.
        let outcome = outcome.ok().and_then(|outcome| outcome.clone());
        outcome.unwrap_or_else(|| Err(unavailable(&"the action ended without a result")))
    }

    /// The run of `order`, the one that goes on already or a new one, and this delivery's hold on it.
    fn join<F, Fut>(
        self: &Arc<Self>,
        order: Order,
        run: F,
    ) -> Result<(Running, CancelOnDrop), Refusal>
    where
        F: FnOnce(ActionRequest, bool, CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = ActionResult> + Send + 'static,
    {
        let hold = |running: &Running| CancelOnDrop {
            orders: Arc::clone(self),
            generation: running.owner.fetch_add(1, Ordering::AcqRel) + 1,
            owner: Arc::clone(&running.owner),
            cancel: running.cancel.clone(),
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
            let outcome = orders.run(order, cancel, run).await;
            // The journal holds the result before the order counts as ended, so no delivery in between runs it again.
            drop(ended);
            sender.send_replace(Some(outcome));
        });
        Ok((running, held))
    }

    async fn run<F, Fut>(&self, order: Order, cancel: CancellationToken, run: F) -> Outcome
    where
        F: FnOnce(ActionRequest, bool, CancellationToken) -> Fut,
        Fut: Future<Output = ActionResult>,
    {
        let (id, kind) = (&order.order_id, &order.kind);
        let recall = self.journal.recall(id, kind);
        let resuming = match recall.map_err(|err| unavailable(&err))? {
            Recall::Answer(result) => return Ok(result),
            Recall::New => false,
            Recall::Resume => true,
        };
        // Its message could quote the parameters.
        let params = serde_json::from_slice(&order.params)
            .map_err(|_| Refusal::new(code::ORDER_INVALID, "the parameters are no JSON"))?;
        if !resuming {
            let started = self.journal.start(id, kind);
            started.map_err(|err| unavailable(&err))?;
        }
        tracing::info!(%id, %kind, resuming, "order");
        let request = ActionRequest {
            id: uuid::Uuid::new_v4(),
            kind: kind.clone(),
            params,
        };
        let result = run(request, resuming, cancel).await;
        let stored = self.journal.put(id, kind, &result);
        stored.map_err(|err| unavailable(&err))?;
        Ok(result)
    }
}

fn unavailable(why: &dyn std::fmt::Display) -> Refusal {
    tracing::error!(%why, "an order could not be journaled");
    Refusal::new(
        UNAVAILABLE,
        "the node could not journal the order; send it again",
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use chrono::{TimeDelta, Utc};
    use ed25519_dalek::{Signer as _, SigningKey};
    use orbit_bus_proto::ticket;
    use orbit_proto::{action, rpc};
    use serde_json::json;
    use tokio::sync::Notify;

    use super::*;

    const WRITE: &str = action::DATABASE_WRITE;

    struct Node {
        dir: tempfile::TempDir,
        key: SigningKey,
        orders: Arc<BusOrders>,
        runs: Arc<AtomicUsize>,
    }

    fn open(dir: &Path, key: &SigningKey) -> Arc<BusOrders> {
        let hub_key = HubKey::new(Some(key.verifying_key().to_bytes()));
        let journal = Journal::open(&dir.join("journal")).unwrap();
        BusOrders::new("studio".into(), hub_key, journal)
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
                runs: Arc::default(),
            }
        }

        async fn deliver(&self, signed: &[u8]) -> Outcome {
            let runs = Arc::clone(&self.runs);
            let run = move |request: ActionRequest, _, _| async move {
                assert_eq!(request.params, json!({"password": "hunter2"}));
                let run = runs.fetch_add(1, Ordering::SeqCst);
                ActionResult::success(request.id, json!({"run": run}))
            };
            self.orders.answer(signed, run).await
        }

        async fn send(&self, order: &Order) -> Outcome {
            self.deliver(&order.sign(&self.key).unwrap()).await
        }

        fn runs(&self) -> usize {
            self.runs.load(Ordering::SeqCst)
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
        );
        let run = |request: ActionRequest, _, _| async move {
            ActionResult::success(request.id, json!({}))
        };
        assert!(unpinned.answer(&signed, run).await.is_err());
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
        assert_eq!(node.runs(), 1);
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
        assert_eq!(node.runs(), 1);
    }

    #[tokio::test]
    async fn an_order_sent_again_joins_the_run_that_goes_on() {
        let node = Node::new();
        let signed = order("op.write.0", WRITE).sign(&node.key).unwrap();
        let (began, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let first = {
            let (orders, signed) = (Arc::clone(&node.orders), signed.clone());
            let (began, go) = (Arc::clone(&began), Arc::clone(&go));
            tokio::spawn(async move {
                let run = |request: ActionRequest, _, _| async move {
                    began.notify_one();
                    go.notified().await;
                    ActionResult::success(request.id, json!({"once": true}))
                };
                orders.answer(&signed, run).await
            })
        };
        began.notified().await;
        let mut second = std::pin::pin!(node.deliver(&signed));
        let early = tokio::time::timeout(Duration::from_millis(50), &mut second).await;
        assert!(early.is_err(), "it was answered before the run ended");
        let other = node.send(&order("op.write.0", action::PING)).await;
        assert_eq!(other.unwrap_err().code, code::ORDER_INVALID);
        go.notify_one();
        let result = second.await.unwrap();
        assert_eq!(result, first.await.unwrap().unwrap());
        assert_eq!(result.output, json!({"once": true}));
        assert_eq!(node.runs(), 0);
        assert!(node.orders.running().is_empty());
    }

    #[tokio::test]
    async fn a_cancelled_call_cancels_the_action_and_its_result_is_kept() {
        let node = Node::new();
        let signed = order("op.write.0", WRITE).sign(&node.key).unwrap();
        let began = Arc::new(Notify::new());
        let call = {
            let (orders, signed) = (Arc::clone(&node.orders), signed.clone());
            let began = Arc::clone(&began);
            tokio::spawn(async move {
                let run = |request: ActionRequest, _, cancel: CancellationToken| async move {
                    began.notify_one();
                    cancel.cancelled().await;
                    ActionResult::failure(request.id, rpc::cancelled())
                };
                orders.answer(&signed, run).await
            })
        };
        began.notified().await;
        // The bus drops the call's future.
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        let result = node.deliver(&signed).await.unwrap();
        assert_eq!(result.error_code.as_deref(), Some(rpc::CANCELLED));
        assert_eq!(node.runs(), 0);
    }

    /// The Hub restarted and sent the order again. Its first call ends late, and that must not stop what the second one
    /// waits for. The second one can stop it, also while the first is still held.
    #[tokio::test]
    async fn only_the_newest_delivery_cancels_the_action() {
        for first_ends in [true, false] {
            let node = Node::new();
            let signed = order("op.write.0", WRITE).sign(&node.key).unwrap();
            let (began, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
            let deliver = || {
                let (orders, signed) = (Arc::clone(&node.orders), signed.clone());
                let (began, go) = (Arc::clone(&began), Arc::clone(&go));
                tokio::spawn(async move {
                    let run = |request: ActionRequest, _, cancel: CancellationToken| async move {
                        began.notify_one();
                        tokio::select! {
                            () = cancel.cancelled() => {
                                ActionResult::failure(request.id, rpc::cancelled())
                            }
                            () = go.notified() => ActionResult::success(request.id, json!({})),
                        }
                    };
                    orders.answer(&signed, run).await
                })
            };
            let first = deliver();
            began.notified().await;
            let second = deliver();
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
        let run = |_, _, _| async { panic!("a broken action") };
        let refusal = node.orders.answer(&signed, run).await.unwrap_err();
        assert_eq!(refusal.code, UNAVAILABLE);
        // It began, so it recovers.
        assert!(node.deliver(&signed).await.unwrap().ok);
        assert_eq!(node.runs(), 1);
    }
}

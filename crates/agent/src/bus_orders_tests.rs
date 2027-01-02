use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ed25519_dalek::{Signer as _, SigningKey};
use orbit_bus::Bus;
use orbit_proto::node_key::NodeKey;
use orbit_proto::seal::SealKey;
use orbit_proto::{ActionRequest, action};
use serde_json::json;

use super::*;
use crate::bus;
use crate::orders::{FakeDelivery, FakeReceipts, OrderConsumer, sealed_payload};
use crate::test_bus::{Fleet, Http, NODE, OTHER, SOON, endpoint, eventually, logs, now, public};

const SECRET: &str = "synthetic-hunter2";
const LARGE: &str = "test.large";

/// The platform's part. Copies share it, as the handlers for both transports do.
#[derive(Clone)]
struct Platform {
    running: Arc<Mutex<HashSet<String>>>,
    draining: Arc<AtomicBool>,
    /// An action ends once it gets a permit.
    gate: Arc<Semaphore>,
    /// The id and parameters of each action that began.
    ran: Arc<Mutex<Vec<(String, Value)>>>,
    /// The id of each settled order, whether it ran for it, and whether its caller heard.
    settled: Arc<Mutex<Vec<(String, bool, bool)>>>,
    /// What the Hub stored, what it does with the next receipt, and how many it was asked to store.
    receipts: Arc<Mutex<Vec<Receipt>>>,
    hub: Arc<Mutex<Stores>>,
    offered: Arc<AtomicUsize>,
    /// How many orders were given up as their receipt was not confirmed.
    unconfirmed: Arc<AtomicUsize>,
    /// For each `node.remove` that was settled, whether the Hub had its receipt.
    torn_down: Arc<Mutex<Vec<bool>>>,
}

/// What the Hub does with a receipt.
#[derive(Clone)]
enum Stores {
    Confirmed,
    /// It stores it, and its answer never arrives.
    Unheard,
    Refused(Refusal),
}

struct Claim {
    running: Arc<Mutex<HashSet<String>>>,
    id: String,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.running.lock().unwrap().remove(&self.id);
    }
}

impl Platform {
    fn new(gate: usize) -> Self {
        Self {
            running: Arc::default(),
            draining: Arc::default(),
            gate: Arc::new(Semaphore::new(gate)),
            ran: Arc::default(),
            settled: Arc::default(),
            receipts: Arc::default(),
            hub: Arc::new(Mutex::new(Stores::Confirmed)),
            offered: Arc::default(),
            unconfirmed: Arc::default(),
            torn_down: Arc::default(),
        }
    }

    fn ran(&self) -> usize {
        self.ran.lock().unwrap().len()
    }

    fn hub(&self, stores: Stores) {
        *self.hub.lock().unwrap() = stores;
    }

    fn refuses(&self, code: &str) {
        self.hub(Stores::Refused(Refusal::new(code, SECRET)));
    }

    fn offered(&self) -> usize {
        self.offered.load(Ordering::SeqCst)
    }

    fn torn_down(&self) -> Vec<bool> {
        self.torn_down.lock().unwrap().clone()
    }

    /// The agent ends once, and not again a while later.
    async fn ends_once(&self) {
        eventually("the agent ends", || !self.torn_down().is_empty()).await;
        tokio::time::sleep(PARTING + Duration::from_millis(500)).await;
        assert_eq!(self.torn_down(), [true], "the Hub had the receipt");
        assert_eq!(self.ran(), 1);
    }
}

impl OrderHandler for Platform {
    type Claim = Claim;
    type After = ();

    fn claim(&self, id: &str) -> Result<Claim, ClaimBusy> {
        let mut running = self.running.lock().unwrap();
        if running.contains(id) {
            return Err(ClaimBusy::Running);
        }
        if self.draining.load(Ordering::SeqCst) {
            return Err(ClaimBusy::Draining);
        }
        running.insert(id.to_owned());
        Ok(Claim {
            running: Arc::clone(&self.running),
            id: id.to_owned(),
        })
    }

    async fn execute<D: OrderDelivery>(
        &self,
        _: &D,
        claim: &Claim,
        _: bool,
        _: DateTime<Utc>,
        request: ActionRequest,
        _: Duration,
    ) -> (ActionResult, Option<()>) {
        let began = (claim.id.clone(), request.params);
        self.ran.lock().unwrap().push(began);
        self.gate.acquire().await.unwrap().forget();
        let output = if request.kind == LARGE {
            json!("x".repeat(MAX_PAYLOAD))
        } else {
            json!({"done": claim.id})
        };
        (ActionResult::success(request.id, output), None)
    }

    async fn on_receipt_failed(&self, _: Option<()>) {
        self.unconfirmed.fetch_add(1, Ordering::SeqCst);
    }

    async fn on_settled(
        &self,
        order: &Order,
        result: &ActionResult,
        fresh: bool,
        acked: bool,
        _: Option<()>,
    ) {
        if should_stop_self(&order.kind, result) {
            let receipts = self.receipts.lock().unwrap();
            let had = receipts.iter().any(|receipt| receipt.order == order.id);
            self.torn_down.lock().unwrap().push(had);
        }
        let settled = (order.id.clone(), fresh, acked);
        self.settled.lock().unwrap().push(settled);
    }
}

/// A node on a real bus, with the Hub at the other end.
struct World {
    fleet: Arc<Fleet>,
    bus: Bus,
    hub: Client,
    _receipts: client::Serving,
    node: Client,
    orders: Arc<BusOrders<Platform, BusReceipts>>,
    serving: Option<Serving>,
    seal: Arc<SealKey>,
    journal: tempfile::TempDir,
}

fn entries(dir: &Path) -> usize {
    std::fs::read_dir(dir).unwrap().count()
}

impl World {
    async fn new(platform: &Platform) -> Self {
        let fleet = Fleet::new();
        let bus = fleet.any_bus("one").await;
        let (hub, stored) = hub(&fleet, &bus, platform).await;
        let journal = tempfile::tempdir().unwrap();
        let node = fleet.node(&bus).await;
        let orders = orders(&fleet, journal.path(), platform, &node);
        let serving = orders.serve(&node).await;
        Self {
            orders,
            serving: Some(serving.unwrap()),
            _receipts: stored,
            seal: Arc::new(SealKey::generate()),
            fleet,
            bus,
            hub,
            node,
            journal,
        }
    }

    /// The agent starts again, as `platform`: only its disk is left of the run before.
    async fn restart(self, platform: &Platform) -> Self {
        self.node.clone().close().await;
        let node = self.fleet.node(&self.bus).await;
        let orders = orders(&self.fleet, self.journal.path(), platform, &node);
        let serving = orders.serve(&node).await.unwrap();
        Self {
            node,
            orders,
            serving: Some(serving),
            ..self
        }
    }

    fn sign(&self, order: &order::Order) -> Vec<u8> {
        order.sign(&self.fleet.hub_key).unwrap()
    }

    async fn call(&self, signed: Vec<u8>) -> Result<ActionResult, Error> {
        let subject = fleet::to_node(NODE, fleet::ORDER);
        let answer = self.hub.call(&subject, signed.into(), SOON).await?;
        Ok(serde_json::from_slice(&answer).unwrap())
    }

    async fn refused(&self, signed: Vec<u8>) -> String {
        let error = self.call(signed).await.unwrap_err();
        assert!(!format!("{error} {error:?}").contains(SECRET));
        error.code().unwrap().to_owned()
    }

    /// The agent's way for the orders from NATS, where it still has a name.
    fn nats(&self, platform: &Platform) -> OrderConsumer<Platform, FakeReceipts> {
        OrderConsumer {
            node: "n1".into(),
            journal: Journal::open(self.journal.path()).unwrap(),
            seal: Arc::clone(&self.seal),
            receipts: FakeReceipts::new(true),
            handler: platform.clone(),
        }
    }
}

/// The Hub on `bus`, which does with the node's receipts as `platform` says.
async fn hub(fleet: &Fleet, bus: &Bus, platform: &Platform) -> (Client, client::Serving) {
    let hub = fleet.hub(bus).await;
    let platform = platform.clone();
    let subject = fleet::to_hub(ask::RECEIPT, NODE);
    let serving = hub.serve_calls(&subject, move |request| {
        platform.offered.fetch_add(1, Ordering::SeqCst);
        let does = platform.hub.lock().unwrap().clone();
        if !matches!(does, Stores::Refused(_)) {
            let receipt = serde_json::from_slice(&request.payload).unwrap();
            platform.receipts.lock().unwrap().push(receipt);
        }
        async move {
            match does {
                Stores::Confirmed => Ok(Bytes::new()),
                Stores::Unheard => std::future::pending().await,
                Stores::Refused(refusal) => Err(refusal),
            }
        }
    });
    let serving = serving.await.unwrap();
    (hub, serving)
}

fn orders(
    fleet: &Fleet,
    journal: &Path,
    platform: &Platform,
    node: &Client,
) -> Arc<BusOrders<Platform, BusReceipts>> {
    BusOrders::new(
        NODE,
        HubKey::new(Some(public(&fleet.hub_key))),
        Journal::open(journal).unwrap(),
        platform.clone(),
        BusReceipts::new(node.clone(), NODE),
    )
}

fn an_order(id: &str, kind: &str) -> order::Order {
    order::Order {
        order_id: id.into(),
        kind: kind.into(),
        node: NODE.into(),
        expires_at: now() + 600,
        params: serde_json::to_vec(&json!({"password": SECRET})).unwrap(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_order_that_does_not_count_is_refused_and_leaves_no_journal_entry() {
    let platform = Platform::new(100);
    let world = World::new(&platform).await;
    let good = an_order("op.ping.0", action::PING);
    let signed = world.sign(&good);
    let secret = signed
        .windows(SECRET.len())
        .position(|part| part == SECRET.as_bytes());
    // The signature, the start and the end of the order, and a parameter.
    for at in [0, 63, 64, 70, secret.unwrap(), signed.len() - 1] {
        let mut altered = signed.clone();
        altered[at] ^= 1;
        assert_eq!(world.refused(altered).await, code::ORDER_INVALID, "{at}");
    }
    let body = &signed[64..];
    let as_another = |context: &[u8], key: &SigningKey| {
        let signature = key.sign(&[context, body].concat()).to_bytes();
        [&signature[..], body].concat()
    };
    let hub = &world.fleet.hub_key;
    for (what, forged) in [
        (
            "a stranger",
            good.sign(&SigningKey::from_bytes(&[8; 32])).unwrap(),
        ),
        (
            "a ticket",
            as_another(orbit_bus_client::proto::ticket::CONTEXT, hub),
        ),
        ("no context", as_another(b"", hub)),
        ("no signature", body.to_vec()),
        ("nothing", Vec::new()),
    ] {
        assert_eq!(world.refused(forged).await, code::ORDER_INVALID, "{what}");
    }
    let changed = |change: fn(&mut order::Order)| {
        let mut order = good.clone();
        change(&mut order);
        world.sign(&order)
    };
    for (order, refusal) in [
        (changed(|o| o.expires_at = now()), code::ORDER_EXPIRED),
        (changed(|o| o.node = OTHER.into()), code::ORDER_WRONG_NODE),
        (changed(|o| o.node = "mini".into()), code::ORDER_WRONG_NODE),
        (
            changed(|o| o.expires_at += 2 * order::LONGEST),
            code::ORDER_INVALID,
        ),
        (
            changed(|o| o.order_id = "../op".into()),
            code::ORDER_INVALID,
        ),
        (
            changed(|o| o.params = format!("\"{SECRET}").into()),
            code::ORDER_INVALID,
        ),
    ] {
        assert_eq!(world.refused(order).await, refusal);
    }
    let unpinned = BusOrders::new(
        NODE,
        HubKey::default(),
        Journal::open(world.journal.path()).unwrap(),
        platform.clone(),
        BusReceipts::new(world.node.clone(), NODE),
    );
    let refusal = unpinned
        .answer(&signed, CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(refusal.code, ORDER_UNAVAILABLE);
    assert_eq!((entries(world.journal.path()), platform.ran()), (0, 0));

    // The same order as the Hub signed it does run.
    assert!(world.call(signed).await.unwrap().ok);
    let ran = platform.ran.lock().unwrap().clone();
    assert_eq!(ran, [("op.ping.0".into(), json!({"password": SECRET}))]);
    assert_eq!(entries(world.journal.path()), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_order_is_answered_from_the_journal_also_after_a_restart() {
    let platform = Platform::new(100);
    let world = World::new(&platform).await;
    let signed = world.sign(&an_order("op.write.0", action::DATABASE_WRITE));
    let first = world.call(signed.clone()).await.unwrap();
    assert_eq!(first.output, json!({"done": "op.write.0"}));
    assert_eq!(world.call(signed.clone()).await.unwrap(), first);
    eventually("both are settled", || {
        platform.settled.lock().unwrap().len() == 2
    })
    .await;
    let settled = platform.settled.lock().unwrap().clone();
    let id = || "op.write.0".to_owned();
    assert_eq!(settled, [(id(), true, true), (id(), false, true)]);

    let again = Platform::new(100);
    let world = world.restart(&again).await;
    assert_eq!(world.call(signed).await.unwrap(), first);
    let other = world.sign(&an_order("op.write.0", action::PING));
    let other = world.call(other).await.unwrap();
    assert!(!other.ok, "the id names another action");

    // The agent stopped in the middle of a write.
    let journal = Journal::open(world.journal.path()).unwrap();
    journal.start("op.write.1", action::DATABASE_WRITE).unwrap();
    let cut = world.sign(&an_order("op.write.1", action::DATABASE_WRITE));
    let cut = world.call(cut).await.unwrap();
    assert_eq!(
        cut.error_code.as_deref(),
        Some("database.write_outcome_unknown")
    );
    assert_eq!((platform.ran(), again.ran()), (1, 0));
}

/// The first caller leaves, then the connection goes, and the action runs on. Whoever calls again waits for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_order_is_joined_and_outlives_its_call_and_its_connection() {
    let platform = Platform::new(0);
    let world = World::new(&platform).await;
    let signed = world.sign(&an_order("op.build.0", action::INSTANCE_SETUP));
    let left = tokio::time::timeout(Duration::from_millis(300), world.call(signed.clone()));
    assert!(left.await.is_err());
    assert_eq!(platform.ran(), 1);
    // The connection is replaced, as nothing of the agent but its client ends.
    let world = world.restart(&platform).await;

    let calls = async { tokio::join!(world.call(signed.clone()), world.call(signed.clone())) };
    let release = async {
        tokio::time::sleep(JOIN_POLL * 2).await;
        assert_eq!(platform.ran(), 1, "both joined");
        platform.gate.add_permits(1);
    };
    let ((one, two), ()) = tokio::join!(calls, release);
    let one = one.unwrap();
    assert!(one.ok);
    assert_eq!(one, two.unwrap());
    assert_eq!(platform.ran(), 1);
    // Only the run settled it. Its own caller had left.
    let settled = platform.settled.lock().unwrap().clone();
    assert_eq!(settled, [("op.build.0".into(), true, false)]);
}

/// The result of `node.remove` exists only in the journal that the teardown deletes. While the reply is lost, whether the node's
/// client went or the bus did with the call still open at the node, nothing is torn down, and the Hub gets the result later.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_reply_to_node_remove_tears_nothing_down() {
    for bus_dies in [false, true] {
        let platform = Platform::new(0);
        let mut world = World::new(&platform).await;
        let id = "op.node.remove.0";
        let signed = world.sign(&an_order(id, action::NODE_REMOVE));
        let left = tokio::time::timeout(Duration::from_millis(300), world.call(signed.clone()));
        assert!(left.await.is_err());
        assert_eq!(platform.ran(), 1);
        if bus_dies {
            let address = world.bus.address;
            world.bus.stop().await;
            world.bus = world.fleet.bus("one", address).await;
        } else {
            world.node.clone().close().await;
        }
        platform.gate.add_permits(1);
        let journal = Journal::open(world.journal.path()).unwrap();
        let result = || journal.get(id).unwrap().and_then(|entry| entry.result);
        eventually("its receipt is not confirmed", || {
            platform.unconfirmed.load(Ordering::SeqCst) == 1
        })
        .await;
        assert!(result().unwrap().ok);
        tokio::time::sleep(PARTING + Duration::from_millis(500)).await;
        assert_eq!(
            platform.settled.lock().unwrap().clone(),
            [],
            "bus dies: {bus_dies}"
        );

        assert!(platform.receipts.lock().unwrap().is_empty());

        // Only the agent's next run finds the Hub again.
        world.node.clone().close().await;
        (world.hub, world._receipts) = hub(&world.fleet, &world.bus, &platform).await;
        let world = world.restart(&platform).await;
        assert_eq!(world.call(signed).await.unwrap(), result().unwrap());
        assert_eq!(platform.ran(), 1);
        platform.ends_once().await;
        let receipts = platform.receipts.lock().unwrap().clone();
        assert_eq!(receipts.len(), 1);
        assert_eq!(Some(&receipts[0].result), result().as_ref());
    }
}

/// The calls get through, and yet the agent stays until the Hub stored the receipt. Then it ends once, also for calls that come
/// together and while it offers the receipt by itself.
#[tokio::test(flavor = "multi_thread")]
async fn node_remove_ends_the_agent_only_after_its_receipt_is_stored() {
    let platform = Platform::new(1);
    platform.refuses("hub.not_ready");
    let world = World::new(&platform).await;
    let signed = world.sign(&an_order("op.node.remove.0", action::NODE_REMOVE));
    for _ in 0..2 {
        assert_eq!(world.refused(signed.clone()).await, ORDER_UNAVAILABLE);
    }
    tokio::time::sleep(PARTING + Duration::from_millis(500)).await;
    assert!(platform.torn_down().is_empty());
    assert_eq!((platform.ran(), entries(world.journal.path())), (1, 1));
    assert_eq!(world.orders.last().again.len(), 1, "for both calls");

    platform.hub(Stores::Confirmed);
    let (one, two) = tokio::join!(world.call(signed.clone()), world.call(signed.clone()));
    let one = one.unwrap();
    assert_eq!(one.output, json!({"done": "op.node.remove.0"}));
    assert_eq!(one, two.unwrap());
    platform.ends_once().await;
    assert!(world.orders.last().again.is_empty());

    // Every other order leaves the agent its journal, and needs no receipt.
    let ping = world.sign(&an_order("op.ping.0", action::PING));
    platform.refuses("hub.not_ready");
    platform.gate.add_permits(1);
    let offered = platform.offered();
    assert!(world.call(ping).await.unwrap().ok);
    assert_eq!(platform.offered(), offered);
}

/// The Hub stored the receipt, and the node never heard so. The Hub needs nothing more from it, so it does not send the order again.
/// The agent offers the same receipt by itself, and ends once that is confirmed.
#[tokio::test(flavor = "multi_thread")]
async fn a_receipt_whose_confirmation_was_lost_is_offered_again_without_its_order() {
    let platform = Platform::new(1);
    platform.hub(Stores::Unheard);
    let world = World::new(&platform).await;
    let signed = world.sign(&an_order("op.node.remove.0", action::NODE_REMOVE));
    assert_eq!(world.refused(signed.clone()).await, ORDER_UNAVAILABLE);
    assert!(platform.torn_down().is_empty());
    let first = platform.receipts.lock().unwrap()[0].clone();

    platform.hub(Stores::Confirmed);
    platform.ends_once().await;
    let receipts = platform.receipts.lock().unwrap().clone();
    assert!(receipts.len() > 1 && receipts.iter().all(|receipt| *receipt == first));
    assert_eq!(platform.settled.lock().unwrap().len(), 1);
    assert!(world.orders.last().again.is_empty());

    // An order that still comes finds its result, and asks nobody.
    assert_eq!(world.call(signed).await.unwrap(), first.result);
    assert_eq!(platform.offered(), receipts.len());
    platform.ends_once().await;
}

/// Nothing but the Hub's own word that it stored the receipt counts, however final a refusal sounds: a node whose key changes is a
/// stranger for a moment. On one thread, so that the log has all of it.
#[tokio::test]
async fn only_the_hubs_confirmation_of_a_receipt_ends_the_agent() {
    let (log, _logging) = logs();
    let platform = Platform::new(1);
    let mut world = World::new(&platform).await;
    let id = "op.node.remove.0";
    let signed = world.sign(&an_order(id, action::NODE_REMOVE));
    let receipts = BusReceipts::new(world.node.clone(), NODE);
    let receipt = |output: Value| Receipt {
        order: id.into(),
        result: ActionResult::success(uuid::Uuid::nil(), output),
    };
    let small = receipt(json!({"note": SECRET}));
    for code in [
        "hub.node_unknown",
        "hub.failed",
        "hub.not_ready",
        ask::DENIED,
        ask::INVALID,
        code::REVOKED,
        code::UNKNOWN_PRINCIPAL,
        code::HUB_OFFLINE,
        code::SHUTDOWN,
        code::TIMEOUT,
        SECRET,
    ] {
        platform.refuses(code);
        assert!(!receipts.publish_receipt(&small).await, "{code}");
        assert_eq!(
            world.refused(signed.clone()).await,
            ORDER_UNAVAILABLE,
            "{code}"
        );
    }
    // Everything from here on would be stored, if it arrived. So the agent itself must not offer it meanwhile.
    drop(world.serving.take());
    eventually("nobody offers it", || world.orders.last().again.is_empty()).await;
    platform.hub(Stores::Confirmed);
    let large = receipt(json!(SECRET.repeat(MAX_PAYLOAD / SECRET.len() + 1)));
    assert!(!receipts.publish_receipt(&large).await);
    platform.hub(Stores::Unheard);
    assert!(!receipts.publish_receipt(&small).await, "no answer in time");
    platform.hub(Stores::Confirmed);
    world.hub.clone().close().await;
    assert!(!receipts.publish_receipt(&small).await, "the Hub is away");
    let address = world.bus.address;
    world.bus.stop().await;
    assert!(!receipts.publish_receipt(&small).await, "the bus is away");
    world.node.clone().close().await;
    assert!(!receipts.publish_receipt(&small).await, "the agent left");

    assert!(platform.torn_down().is_empty());
    assert_eq!(platform.ran(), 1);
    let kept = Journal::open(world.journal.path()).unwrap().get(id);
    assert!(kept.unwrap().unwrap().result.unwrap().ok);
    let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(logged.contains("the Hub did not confirm a receipt") && logged.contains(code::REVOKED));
    assert!(!logged.contains(SECRET));

    world.bus = world.fleet.bus("one", address).await;
    (world.hub, world._receipts) = hub(&world.fleet, &world.bus, &platform).await;
    let world = world.restart(&platform).await;
    assert!(world.call(signed).await.unwrap().ok);
    platform.ends_once().await;
}

/// Whoever stops serving the orders stops the offers too. The next run of the agent takes up the order from the journal.
#[tokio::test(flavor = "multi_thread")]
async fn no_receipt_is_offered_once_nobody_serves_the_orders() {
    let platform = Platform::new(1);
    platform.refuses("hub.not_ready");
    let mut world = World::new(&platform).await;
    let signed = world.sign(&an_order("op.node.remove.0", action::NODE_REMOVE));
    assert_eq!(world.refused(signed.clone()).await, ORDER_UNAVAILABLE);
    eventually("it is offered again", || platform.offered() > 1).await;
    drop(world.serving.take());
    eventually("nobody offers it", || world.orders.last().again.is_empty()).await;
    let offered = platform.offered();
    platform.hub(Stores::Confirmed);
    tokio::time::sleep(RECEIPT_AGAIN * 10).await;
    assert_eq!(
        (platform.offered(), platform.torn_down()),
        (offered, vec![])
    );

    let world = world.restart(&platform).await;
    assert!(world.call(signed).await.unwrap().ok);
    platform.ends_once().await;
}

/// An order is still under way when its service stops, and its call stays open as the connection does. That holds up neither the end of
/// the offers, nor does it begin new ones once it is over, also when it is one that would end the agent.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_call_keeps_no_offer_alive_once_nobody_serves_the_orders() {
    let platform = Platform::new(1);
    platform.refuses("hub.not_ready");
    let mut world = World::new(&platform).await;
    let signed = world.sign(&an_order("op.node.remove.0", action::NODE_REMOVE));
    assert_eq!(world.refused(signed).await, ORDER_UNAVAILABLE);
    eventually("it is offered again", || platform.offered() > 1).await;

    let held = world.sign(&an_order("op.node.remove.1", action::NODE_REMOVE));
    let (hub, subject) = (world.hub.clone(), fleet::to_node(NODE, fleet::ORDER));
    let held = tokio::spawn(async move { hub.call(&subject, held.into(), SOON).await });
    eventually("another order runs", || platform.ran() == 2).await;
    drop(world.serving.take());
    let gone = async {
        while !world.orders.last().again.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let gone = tokio::time::timeout(Duration::from_secs(2), gone).await;
    assert!(gone.is_ok(), "the open call keeps the offers alive");
    assert!(!held.is_finished() && world.node.status().borrow().connected.is_some());

    // What was on its way has arrived by then.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let offered = platform.offered();
    platform.hub(Stores::Confirmed);
    platform.gate.add_permits(1);
    let answer = held.await.unwrap().unwrap_err();
    assert_eq!(answer.code(), Some(ORDER_UNAVAILABLE));
    tokio::time::sleep(PARTING + RECEIPT_AGAIN * 10).await;
    assert_eq!(
        (platform.offered(), platform.torn_down()),
        (offered, vec![])
    );
    assert!(world.orders.last().again.is_empty());
}

/// Both halves together: [`crate::bus`] takes the connection to another bus while an order runs. The orders are served there
/// without anybody serving them again, two calls that come at once join the action, and it ran once.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_order_is_joined_on_the_bus_that_the_connection_moved_to() {
    let fleet = Fleet::new();
    let (one, two) = (fleet.any_bus("one").await, fleet.any_bus("two").await);
    let first = fleet.hub(&one).await;
    let key = NodeKey::generate().unwrap();
    let http = Http::start(&fleet, key.public(), &[&one]).await;
    let state = tempfile::tempdir().unwrap();
    let connection = bus::Bus::start(bus::Settings {
        hub: bus::HubOrigin::read(Some(&http.url)),
        address: None,
        node: NODE.into(),
        key,
        hub_key: HubKey::new(Some(public(&fleet.hub_key))),
        state: state.path().to_owned(),
        pace: bus::Pace {
            patience: Duration::from_millis(300),
            first_pause: Duration::from_millis(50),
            longest_pause: Duration::from_millis(200),
            tick: Duration::from_millis(100),
        },
    });
    let connection = connection.unwrap();
    let client = connection.client().await;
    let platform = Platform::new(0);
    let journal = tempfile::tempdir().unwrap();
    let orders = orders(&fleet, journal.path(), &platform, &client);
    let _serving = orders.serve(&client).await.unwrap();
    let bus_id = || {
        let status = client.status();
        let status = status.borrow();
        status.connected.as_ref().map(|on| on.bus_id.clone())
    };
    assert_eq!(bus_id().as_deref(), Some("one"));

    let subject = fleet::to_node(NODE, fleet::ORDER);
    let signed = an_order("op.build.0", action::INSTANCE_SETUP);
    let signed = Bytes::from(signed.sign(&fleet.hub_key).unwrap());
    let running = first.call(&subject, signed.clone(), SOON);
    let left = tokio::time::timeout(Duration::from_millis(300), running);
    assert!(left.await.is_err());
    assert_eq!(platform.ran(), 1);

    *http.desk.endpoints.lock().unwrap() = vec![endpoint(&two).to_string()];
    let second = fleet.hub(&two).await;
    one.stop().await;
    eventually("the connection moved", || {
        bus_id().as_deref() == Some("two")
    })
    .await;
    // As the Hub does, until the node serves its orders there.
    let call = async || {
        loop {
            match second.call(&subject, signed.clone(), SOON).await {
                Ok(answer) => return serde_json::from_slice::<ActionResult>(&answer).unwrap(),
                Err(error) => assert_eq!(error.code(), Some(code::NO_SERVICE), "{error}"),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let release = async {
        tokio::time::sleep(JOIN_POLL * 4).await;
        assert_eq!(platform.ran(), 1, "both joined");
        platform.gate.add_permits(1);
    };
    let (a, b, ()) = tokio::join!(call(), call(), release);
    assert_eq!(a.output, json!({"done": "op.build.0"}));
    assert_eq!(a, b);
    assert_eq!(call().await, a, "from the journal");
    assert_eq!((platform.ran(), entries(journal.path())), (1, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_order_first_seen_over_nats_does_not_run_again_over_the_bus() {
    let wait = Duration::from_secs(30);
    let platform = Platform::new(0);
    let world = World::new(&platform).await;
    let nats = Arc::new(world.nats(&platform));
    let kind = action::INSTANCE_SETUP;

    // While it runs, over the one way and the other.
    let (delivery, _) = FakeDelivery::new(sealed_payload("op.nats.0", kind, &world.seal));
    let consumer = Arc::clone(&nats);
    let running = tokio::spawn(async move { consumer.handle(delivery, wait).await });
    eventually("it runs", || platform.ran() == 1).await;
    let signed = world.sign(&an_order("op.nats.0", kind));
    let release = async {
        tokio::time::sleep(JOIN_POLL * 2).await;
        assert_eq!(platform.ran(), 1);
        platform.gate.add_permits(1);
    };
    let (joined, ()) = tokio::join!(world.call(signed.clone()), release);
    let joined = joined.unwrap();
    running.await.unwrap();
    assert_eq!(nats.receipts.published.lock().unwrap()[0].result, joined);

    // And the other way round: the run on the bus answers, and the copy from NATS comes back later.
    let other = world.sign(&an_order("op.bus.0", kind));
    let copy = async {
        eventually("it runs", || platform.ran() == 2).await;
        let (delivery, acks) = FakeDelivery::new(sealed_payload("op.bus.0", kind, &world.seal));
        nats.handle(delivery, wait).await;
        assert!(acks.sent().is_empty());
        platform.gate.add_permits(1);
    };
    let (on_bus, ()) = tokio::join!(world.call(other), copy);
    let (delivery, _) = FakeDelivery::new(sealed_payload("op.bus.0", kind, &world.seal));
    nats.handle(delivery, wait).await;
    assert_eq!(
        nats.receipts.published.lock().unwrap()[1].result,
        on_bus.unwrap()
    );

    // After it ran, before and after a restart.
    assert_eq!(world.call(signed.clone()).await.unwrap(), joined);
    let again = Platform::new(100);
    let world = world.restart(&again).await;
    assert_eq!(world.call(signed).await.unwrap(), joined);
    assert_eq!((platform.ran(), again.ran()), (2, 0));
}

/// What the node cannot do now is `order.unavailable`, and the Hub asks again.
#[tokio::test(flavor = "multi_thread")]
async fn an_order_waits_for_a_slot_and_is_unavailable_while_the_agent_cannot_take_it() {
    let platform = Platform::new(0);
    let world = World::new(&platform).await;
    let ping = |id: &str| world.sign(&an_order(id, action::PING));
    platform.draining.store(true, Ordering::SeqCst);
    assert_eq!(world.refused(ping("op.ping.0")).await, ORDER_UNAVAILABLE);
    platform.draining.store(false, Ordering::SeqCst);

    // As many as may run at once, and one more, whose time is over before its turn.
    let busy = (0..ORDER_SLOTS).map(|n| world.call(ping(&format!("op.busy.{n}"))));
    let busy = futures::future::join_all(busy);
    let late = async {
        eventually("all of them run", || platform.ran() == ORDER_SLOTS).await;
        let mut order = an_order("op.late.0", action::PING);
        order.expires_at = now() + 2;
        let refused = world.refused(world.sign(&order));
        let release = async {
            eventually("its time is over", || now() >= order.expires_at).await;
            platform.gate.add_permits(ORDER_SLOTS);
        };
        tokio::join!(refused, release).0
    };
    let (busy, late) = tokio::join!(busy, late);
    assert!(busy.into_iter().all(|result| result.unwrap().ok));
    assert_eq!(late, code::ORDER_EXPIRED);
    assert_eq!(platform.ran(), ORDER_SLOTS);
    assert_eq!(entries(world.journal.path()), ORDER_SLOTS);

    platform.gate.add_permits(1);
    let large = world.sign(&an_order("op.large.0", LARGE));
    assert_eq!(world.refused(large).await, ANSWER_TOO_LARGE);

    let broken = world.journal.path().join("op.broken.0.json");
    std::fs::write(broken, format!("{{\"kind\": 1, \"{SECRET}")).unwrap();
    assert_eq!(world.refused(ping("op.broken.0")).await, ORDER_UNAVAILABLE);
    std::fs::remove_dir_all(world.journal.path()).unwrap();
    assert_eq!(world.refused(ping("op.ping.1")).await, ORDER_UNAVAILABLE);
    assert_eq!(platform.ran(), ORDER_SLOTS + 1);
    std::fs::create_dir(world.journal.path()).unwrap();
}

/// On one thread, so that the log has all of it.
#[tokio::test]
async fn no_parameter_reaches_a_log_an_error_or_the_journal() {
    let (log, _logging) = logs();
    let platform = Platform::new(100);
    let world = World::new(&platform).await;
    let good = an_order("op.ping.0", action::PING);
    assert!(world.call(world.sign(&good)).await.unwrap().ok);
    assert!(world.call(world.sign(&good)).await.unwrap().ok);
    let mut order = an_order("op.ping.1", action::PING);
    order.params = format!("{{\"password\": {SECRET}}}").into();
    // `refused` looks for the secret in each error.
    assert_eq!(world.refused(world.sign(&order)).await, code::ORDER_INVALID);
    order.expires_at = now() - 1;
    assert_eq!(world.refused(world.sign(&order)).await, code::ORDER_EXPIRED);
    order.node = OTHER.into();
    assert_eq!(
        world.refused(world.sign(&order)).await,
        code::ORDER_WRONG_NODE
    );
    let mut altered = world.sign(&good);
    altered[0] ^= 1;
    assert_eq!(world.refused(altered).await, code::ORDER_INVALID);

    let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    for said in [
        "op.ping.0",
        "order.expired",
        "order.wrong_node",
        "order.invalid",
    ] {
        assert!(logged.contains(said), "{said}");
    }
    assert!(!logged.contains(SECRET));
    for entry in std::fs::read_dir(world.journal.path()).unwrap() {
        let kept = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        assert!(!kept.contains(SECRET));
    }
}

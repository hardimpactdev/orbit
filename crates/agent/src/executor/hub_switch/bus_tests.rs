//! The orders of a staged switch over a real message bus, beside the same ones over NATS.
//!
//! Both ways end at the agent's own handler and share its claims, its journal and the saved switch. The tunnel is the WireGuard
//! sandbox's. The NATS side is the order pipeline behind the pull ([`OrderConsumer`]). The tests named `live_nats_` give the agent
//! a broker connection too, to a real `nats-server`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use async_nats::connection::State;
use async_nats::jetstream::AckKind;
use orbit_agent::Uplink;
use orbit_agent::bus::{Bus as NodeBus, Pace, Settings};
use orbit_agent::bus_orders::{BusOrders, Serving};
use orbit_agent::lane::HubKey;
use orbit_bus_client::proto::{code, fleet, order};
use orbit_bus_client::{Client, Error};
use orbit_proto::hub_switch::HubSwitchPhase;
use orbit_proto::jetstream::Acknowledge;
use orbit_proto::node_key::NodeKey;
use orbit_proto::seal::SealKey;
use orbit_proto::{ActionResult, Order, Receipt};
use uuid::Uuid;

use super::super::bus::{Bus, LinuxOrderHandler, Running};
use super::super::firewall::confirm;
use super::*;
use crate::hub_switch::tests::wireguard::{Node, OLD_HUB};
use crate::hub_switch::{bootstrap_nats_url, watch as watch_deadline};
use crate::journal::Journal;
use crate::observer::state as observer;
use crate::orders::{ACK_WAIT, OrderConsumer, OrderDelivery, ReceiptSink};
use crate::test_bus::{Fleet, Http, Line, NODE, SOON, endpoint, eventually, now, public};
use crate::test_nats::Nats;

const PRIOR: &str = "nats://10.9.0.1:4222";
const DEST: &str = "nats://10.9.0.2:4222";
const STEP: &str = "relocate";

type Targets = Box<dyn Fn() -> HubTarget + Send + Sync>;

/// What each test's agent moves, by its state folder.
static TARGETS: Mutex<Option<HashMap<String, Targets>>> = Mutex::new(None);

pub(super) fn target(ctx: &Context) -> HubTarget {
    let targets = TARGETS.lock().unwrap();
    let own = targets.as_ref().and_then(|own| own.get(&ctx.roles.state));
    own.map_or_else(|| HubTarget::system(&ctx.roles), |own| own())
}

/// An order as JetStream delivers it.
struct Delivery(Vec<u8>);

impl Acknowledge for Delivery {
    async fn acknowledge(&self, _: AckKind) -> Result<(), async_nats::Error> {
        Ok(())
    }

    async fn acknowledge_confirmed(&self) -> Result<(), async_nats::Error> {
        Ok(())
    }
}

impl OrderDelivery for Delivery {
    fn payload(&self) -> &[u8] {
        &self.0
    }
}

/// What the Hub stored.
#[derive(Clone, Default)]
struct Receipts(Arc<Mutex<Vec<Receipt>>>);

impl ReceiptSink for Receipts {
    async fn publish_receipt(&self, receipt: &Receipt) -> bool {
        self.0.lock().unwrap().push(receipt.clone());
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Bus,
    Nats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Move {
    Vpn,
    Broker,
}

/// One run of the agent: what a restart loses.
struct Run {
    broker: Broker,
    /// What the agent reports of its broker.
    observer: observer::Broker,
    /// What asks the Hub to confirm a changed firewall.
    firewall: confirm::Hub,
    nats: OrderConsumer<LinuxOrderHandler, Receipts>,
    orders: Arc<BusOrders<LinuxOrderHandler, Receipts>>,
}

/// The node's disk and tunnel, which outlive its agent.
struct Disk {
    node: Node,
    env: PathBuf,
    journal: tempfile::TempDir,
    seal: Arc<SealKey>,
    hub: ed25519_dalek::SigningKey,
}

impl Drop for Disk {
    fn drop(&mut self) {
        if let Some(targets) = TARGETS.lock().unwrap().as_mut() {
            targets.remove(&self.node.roles.state);
        }
    }
}

impl Disk {
    fn new(hub: &ed25519_dalek::SigningKey, broker: &str) -> Self {
        let node = Node::peer();
        let journal = tempfile::tempdir().unwrap();
        let env = journal.path().join("agent.env");
        std::fs::write(&env, format!("ORBIT_NATS_URL={broker}\n")).unwrap();
        let (targets, kept) = (node.targets(), env.clone());
        let own: Targets = Box::new(move || targets().with_bootstrap(kept.clone()));
        let mut all = TARGETS.lock().unwrap();
        all.get_or_insert_default()
            .insert(node.roles.state.clone(), own);
        Self {
            node,
            env,
            journal,
            seal: Arc::new(SealKey::generate()),
            hub: hub.clone(),
        }
    }

    /// What the daemon settles the switch over at its start and at the deadline.
    fn target(&self) -> HubTarget {
        TARGETS.lock().unwrap().as_ref().unwrap()[&self.node.roles.state]()
    }

    fn journal(&self) -> Journal {
        Journal::open(&self.journal.path().join("orders")).unwrap()
    }

    /// Starts the agent as its daemon does: the saved switch is settled first and chooses the broker.
    async fn start(
        &self,
        uplink: Uplink,
        connect: impl AsyncFnOnce(&str) -> Option<async_nats::Client>,
    ) -> Run {
        let bootstrap = bootstrap_nats_url(&self.env).unwrap();
        // In the order of `main`: the firewall knows its Hub before the start settles the switch.
        let broker = Broker::new(&bootstrap);
        let firewall = confirm::Hub::over(confirm::Broker {
            active: broker.clone(),
            credentials: confirm::tests::credentials(&self.journal),
            node: NODE.into(),
            prefix: "orbit".into(),
        });
        let store = &self.node.store;
        let started = start(store, self.target(), &broker, Utc::now()).unwrap();
        let client = connect(&started.nats_url).await;
        if let Some(client) = &client {
            broker.connected(client.clone(), &started.nats_url);
        }
        let observer = match client {
            Some(_) => observer::Broker::new(broker.clone(), store.clone()),
            // As long as it dials.
            None => observer::Broker::with_state(broker.clone(), store.clone(), || {
                Some(orbit_proto::state::BrokerConnectionState::Disconnected)
            }),
        };
        let mut ctx = super::super::tests::ctx();
        ctx.roles = self.node.roles.clone();
        ctx.broker = broker.clone();
        let handler = LinuxOrderHandler {
            bus: Bus {
                uplink,
                prefix: "orbit".into(),
                node: NODE.into(),
                journal: self.journal(),
                changed: Arc::default(),
                running: Running::default(),
                seal: Arc::clone(&self.seal),
            },
            ctx: Arc::new(ctx),
            runner: super::super::dispatch,
        };
        let hub_key = HubKey::new(Some(public(&self.hub)));
        Run {
            broker,
            observer,
            firewall,
            nats: OrderConsumer {
                node: NODE.into(),
                journal: self.journal(),
                seal: Arc::clone(&self.seal),
                receipts: Receipts::default(),
                handler: handler.clone(),
            },
            orders: BusOrders::new(NODE, hub_key, self.journal(), handler, Receipts::default()),
        }
    }

    fn phase(&self) -> HubSwitchPhase {
        self.node.store.load().unwrap().unwrap().phase
    }

    fn saved(&self) -> Vec<u8> {
        std::fs::read(self.node.store.path()).unwrap()
    }

    /// The broker that the next start dials, unless a switch decides it.
    fn permanent(&self) -> String {
        bootstrap_nats_url(&self.env).unwrap()
    }
}

fn step_of(operation: u128) -> Value {
    json!({"operation_id": Uuid::from_u128(operation), "step_id": STEP})
}

fn prepare_of(operation: u128, moved: Move, broker: &str, seconds: i64) -> Value {
    let mut prepare = step_of(operation);
    prepare["deadline"] = json!(Utc::now() + chrono::Duration::seconds(seconds));
    prepare["destination"] = json!({"nats_url": broker});
    if moved == Move::Vpn {
        prepare["destination"]["vpn_hub_endpoint"] = json!("203.0.113.9:51820");
        prepare["destination"]["vpn_hub_public_key"] = json!(new_hub());
    }
    prepare
}

fn new_hub() -> String {
    orbit_agent_vpn::fixture::other_public()
}

fn signed(hub: &ed25519_dalek::SigningKey, id: &str, kind: &str, params: &Value) -> Vec<u8> {
    let order = order::Order {
        order_id: id.into(),
        kind: kind.into(),
        node: NODE.into(),
        expires_at: now() + 600,
        params: serde_json::to_vec(params).unwrap(),
    };
    order.sign(hub).unwrap()
}

/// Sends the order, and the same one again while the node does not serve yet on the connection it just made, as the Hub does.
async fn call(hub: &Client, signed: Vec<u8>) -> Result<ActionResult, Error> {
    let subject = fleet::to_node(NODE, fleet::ORDER);
    let until = tokio::time::Instant::now() + SOON;
    loop {
        match hub.call(&subject, signed.clone().into(), SOON).await {
            Err(error)
                if error.code() == Some(code::NO_SERVICE)
                    && tokio::time::Instant::now() < until =>
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            answer => return Ok(serde_json::from_slice(&answer?).unwrap()),
        }
    }
}

/// An agent on a bus of its own.
struct World {
    line: Line,
    disk: Disk,
    run: Run,
    _serving: Serving,
}

async fn no_client(_: &str) -> Option<async_nats::Client> {
    None
}

/// A real connection to the broker that the agent chose.
async fn dialed(url: &str) -> Option<async_nats::Client> {
    Some(async_nats::connect(url).await.unwrap())
}

impl World {
    async fn new() -> Self {
        Self::with(PRIOR, no_client).await
    }

    async fn with(
        broker: &str,
        connect: impl AsyncFnOnce(&str) -> Option<async_nats::Client>,
    ) -> Self {
        let line = Line::start().await;
        let disk = Disk::new(&line.fleet.hub_key, broker);
        let run = disk.start(line.uplink(), connect).await;
        let serving = run.orders.serve(&line.node).await.unwrap();
        Self {
            line,
            disk,
            run,
            _serving: serving,
        }
    }

    /// The agent starts again: only its disk and the tunnel are left.
    async fn restart(self) -> Self {
        let Self {
            line,
            disk,
            run,
            _serving: serving,
        } = self;
        drop((run, serving));
        let run = disk.start(line.uplink(), no_client).await;
        let serving = run.orders.serve(&line.node).await.unwrap();
        Self {
            line,
            disk,
            run,
            _serving: serving,
        }
    }

    /// The agent's connection to its broker.
    fn client(&self) -> async_nats::Client {
        {
            let connection = self.run.broker.0.connection.borrow();
            connection.as_ref().unwrap().client.clone()
        }
    }

    async fn send(&self, way: Way, id: &str, kind: &str, params: &Value) -> ActionResult {
        match way {
            Way::Bus => {
                let signed = signed(&self.disk.hub, id, kind, params);
                call(&self.line.hub, signed).await.unwrap()
            }
            Way::Nats => {
                let expires = Utc::now() + chrono::TimeDelta::minutes(5);
                let to = self.disk.seal.public();
                let order = Order::sealed(id.into(), kind.into(), NODE, params, expires, &to);
                let delivery = Delivery(serde_json::to_vec(&order.unwrap()).unwrap());
                self.run.nats.handle(delivery, ACK_WAIT).await;
                let receipts = self.run.nats.receipts.0.lock().unwrap();
                let receipt = receipts.iter().rfind(|receipt| receipt.order == id);
                receipt.unwrap().result.clone()
            }
        }
    }

    /// Prepares and executes a switch.
    async fn switched(&self, way: Way, operation: u128, prepare: &Value) {
        for (kind, params, phase) in [
            (action::HUB_SWITCH_PREPARE, prepare, "prepared"),
            (action::HUB_SWITCH_EXECUTE, &step_of(operation), "switched"),
        ] {
            let id = format!("op-{operation}.{kind}").replace('_', "-");
            let result = self.send(way, &id, kind, params).await;
            assert!(result.ok, "{way:?} {kind}: {result:?}");
            assert_eq!(result.output["phase"], phase);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn hub_switch_vpn_and_broker_orders_mean_the_same_over_each_transport() {
    for way in [Way::Bus, Way::Nats] {
        for moved in [Move::Vpn, Move::Broker] {
            let world = World::new().await;
            let disk = &world.disk;
            let (broker, tunnel, applied) = match moved {
                Move::Vpn => (PRIOR, new_hub(), 1),
                Move::Broker => (DEST, OLD_HUB.to_owned(), 0),
            };
            // An ordered rollback.
            world
                .switched(way, 1, &prepare_of(1, moved, broker, 300))
                .await;
            assert_eq!(disk.node.hub_keys(), [tunnel.as_str()], "{way:?} {moved:?}");
            assert_eq!(world.run.broker.url(), broker);
            assert_eq!(disk.permanent(), PRIOR, "nothing is permanent yet");
            let back = world
                .send(way, "op-1.back", action::HUB_SWITCH_ROLLBACK, &step_of(1))
                .await;
            assert_eq!(back.output["phase"], "rolled_back", "{back:?}");
            assert_eq!(disk.node.hub_keys(), [OLD_HUB]);
            assert_eq!(world.run.broker.url(), PRIOR);

            // A confirmed switch.
            world
                .switched(way, 2, &prepare_of(2, moved, broker, 300))
                .await;
            let kept = world
                .send(way, "op-2.keep", action::HUB_SWITCH_CONFIRM, &step_of(2))
                .await;
            assert_eq!(kept.output["phase"], "confirmed", "{kept:?}");
            assert_eq!(kept.output["nats_url"], broker);
            assert_eq!(disk.phase(), HubSwitchPhase::Confirmed);
            assert_eq!(disk.permanent(), broker);
            assert_eq!(disk.node.hub_keys(), [tunnel]);
            assert_eq!(
                disk.node.syncs(),
                applied * 3,
                "there, back and there again"
            );
        }
    }
}

/// The agent did not start again since the broker moved, and the Hub moves the VPN next. It names the broker the node is on.
#[tokio::test(flavor = "multi_thread")]
async fn hub_switch_after_a_broker_move_starts_from_the_new_broker() {
    let world = World::new().await;
    world
        .switched(Way::Bus, 1, &prepare_of(1, Move::Broker, DEST, 300))
        .await;
    let kept = world
        .send(
            Way::Bus,
            "op-1.keep",
            action::HUB_SWITCH_CONFIRM,
            &step_of(1),
        )
        .await;
    assert!(kept.ok, "{kept:?}");
    let prepare = prepare_of(2, Move::Vpn, DEST, 300);
    let staged = world
        .send(Way::Bus, "op-2.stage", action::HUB_SWITCH_PREPARE, &prepare)
        .await;
    assert_eq!(staged.output["nats_url"], DEST, "{staged:?}");
    world.switched(Way::Bus, 2, &prepare).await;
    world
        .send(
            Way::Bus,
            "op-2.back",
            action::HUB_SWITCH_ROLLBACK,
            &step_of(2),
        )
        .await;
    assert_eq!(world.run.broker.url(), DEST, "not the broker before that");
}

#[tokio::test(flavor = "multi_thread")]
async fn hub_switch_confirmation_needs_the_hub_and_the_prepared_step_and_counts_once() {
    let world = World::new().await;
    let disk = &world.disk;
    world
        .switched(Way::Bus, 1, &prepare_of(1, Move::Vpn, PRIOR, 300))
        .await;
    let before = disk.saved();

    let confirm = action::HUB_SWITCH_CONFIRM;
    let stranger = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
    let forged = signed(&stranger, "op-1.forged", confirm, &step_of(1));
    let refused = call(&world.line.hub, forged).await.unwrap_err();
    assert_eq!(refused.code(), Some("order.invalid"));
    let mut wrong = step_of(1);
    wrong["step_id"] = json!("another");
    for (at, way) in [Way::Bus, Way::Nats].into_iter().enumerate() {
        for (named, params) in [("step", &wrong), ("operation", &step_of(2))] {
            let id = format!("op-1.{named}.{at}");
            let refused = world.send(way, &id, confirm, params).await;
            assert_eq!(
                refused.error_code.as_deref(),
                Some("hub_switch.step_mismatch")
            );
        }
    }
    assert_eq!(disk.saved(), before, "none of them changed the switch");

    // The Hub sends one order over both ways at once, and again later.
    let named = step_of(1);
    let (bus, again) = tokio::join!(
        world.send(Way::Bus, "op-1.keep", confirm, &named),
        world.send(Way::Bus, "op-1.keep", confirm, &named),
    );
    assert_eq!(
        (&bus.output["phase"], &bus.output["replay"]),
        (&json!("confirmed"), &json!(false))
    );
    let after = (disk.saved(), modified(disk));
    let nats = world
        .send(Way::Nats, "op-1.keep", confirm, &step_of(1))
        .await;
    for answered in [again, nats] {
        assert_eq!(answered.id, bus.id, "the one run of the order answers");
        assert_eq!(answered.output, bus.output);
    }
    // Another order for the same step finds it confirmed.
    let other = world
        .send(Way::Bus, "op-1.keep.1", confirm, &step_of(1))
        .await;
    assert_eq!(
        (&other.output["phase"], &other.output["replay"]),
        (&json!("confirmed"), &json!(true))
    );
    let late = world
        .send(
            Way::Bus,
            "op-1.back",
            action::HUB_SWITCH_ROLLBACK,
            &step_of(1),
        )
        .await;
    assert_eq!(
        late.error_code.as_deref(),
        Some("hub_switch.already_confirmed")
    );
    assert_eq!((disk.saved(), modified(disk)), after, "it was written once");
    assert_eq!(disk.node.syncs(), 1);
}

fn modified(disk: &Disk) -> (std::time::SystemTime, std::time::SystemTime) {
    let of = |path: &std::path::Path| std::fs::metadata(path).unwrap().modified().unwrap();
    (of(disk.node.store.path()), of(&disk.env))
}

/// The connection goes and comes back, the Hub's process too. The switch still waits for the Hub's word.
#[tokio::test(flavor = "multi_thread")]
async fn hub_switch_a_connection_that_comes_back_confirms_nothing() {
    let mut world = World::new().await;
    world
        .switched(Way::Bus, 1, &prepare_of(1, Move::Vpn, PRIOR, 300))
        .await;
    let before = world.disk.saved();
    world.line.cut().await;
    world.line.mend().await;
    world.line.replace_hub().await;
    // An order that comes over the new connection is no confirmation either.
    let ping = world
        .send(Way::Bus, "op-2.ping", action::PING, &json!({}))
        .await;
    assert!(ping.ok, "{ping:?}");
    assert_eq!(world.disk.saved(), before);
    let world = world.restart().await;
    assert_eq!(
        world.disk.phase(),
        HubSwitchPhase::Switched,
        "nor is a start"
    );
    let kept = world
        .send(
            Way::Bus,
            "op-1.keep",
            action::HUB_SWITCH_CONFIRM,
            &step_of(1),
        )
        .await;
    assert_eq!(kept.output["phase"], "confirmed", "{kept:?}");
}

/// A certificate brings another address of the bus while a switch waits. Neither has to do with the other.
#[tokio::test(flavor = "multi_thread")]
async fn hub_switch_and_a_renewed_bus_address_leave_each_other_alone() {
    let fleet = Fleet::new();
    let (first, second) = (fleet.any_bus("one").await, fleet.any_bus("two").await);
    let hub = fleet.hub(&first).await;
    let seed = NodeKey::generate().unwrap();
    let http = Http::start(&fleet, seed.public(), &[&first]).await;
    let state = tempfile::tempdir().unwrap();
    let node = NodeBus::start(Settings {
        hub: orbit_agent::bus::HubOrigin::read(Some(&http.url)),
        address: None,
        node: NODE.into(),
        key: seed,
        hub_key: HubKey::new(Some(public(&fleet.hub_key))),
        state: state.path().to_owned(),
        pace: Pace {
            patience: Duration::from_millis(300),
            first_pause: Duration::from_millis(50),
            longest_pause: Duration::from_millis(200),
            tick: Duration::from_millis(100),
        },
    })
    .unwrap();
    let client = tokio::time::timeout(SOON, node.client()).await.unwrap();
    tokio::time::timeout(SOON, client.connected())
        .await
        .unwrap();
    let disk = Disk::new(&fleet.hub_key, PRIOR);
    let run = disk.start(node.uplink().await, no_client).await;
    let _serving = run.orders.serve(&client).await.unwrap();
    let send = async |hub: &Client, id: &str, kind: &str, params: &Value| {
        call(hub, signed(&fleet.hub_key, id, kind, params))
            .await
            .unwrap()
    };
    let prepare = prepare_of(1, Move::Broker, DEST, 300);
    assert!(
        send(&hub, "op-1.a", action::HUB_SWITCH_PREPARE, &prepare)
            .await
            .ok
    );
    assert!(
        send(&hub, "op-1.b", action::HUB_SWITCH_EXECUTE, &step_of(1))
            .await
            .ok
    );
    let before = disk.saved();

    let mut status = client.status();
    let was = status.borrow().connected.clone();
    let moved = endpoint(&second);
    *http.desk.endpoints.lock().unwrap() = vec![moved.to_string()];
    drop(hub);
    let hub = fleet.hub(&second).await;
    let there = status.wait_for(|status| {
        let at = status.connected.as_ref();
        at.is_some_and(|at| was.as_ref().is_some_and(|was| was.bus_id != at.bus_id))
    });
    tokio::time::timeout(SOON, there).await.unwrap().unwrap();
    assert_eq!(disk.saved(), before);
    assert_eq!(run.broker.url(), DEST);

    let kept = send(&hub, "op-1.c", action::HUB_SWITCH_CONFIRM, &step_of(1)).await;
    assert_eq!(kept.output["phase"], "confirmed", "{kept:?}");
    let saved = String::from_utf8(disk.saved()).unwrap();
    assert!(
        !saved.contains(&moved.to_string()),
        "the bus is no part of it"
    );
}

/// The confirmation is lost with the bus, and there is no broker. The agent goes back by itself, from its own disk.
#[tokio::test(flavor = "multi_thread")]
async fn hub_switch_rolls_back_at_the_deadline_with_both_ways_gone() {
    for moved in [Move::Vpn, Move::Broker] {
        let mut world = World::new().await;
        let broker = if moved == Move::Vpn { PRIOR } else { DEST };
        world
            .switched(Way::Bus, 1, &prepare_of(1, moved, broker, 3))
            .await;
        world.line.cut().await;
        let watch = watch_deadline(
            world.disk.node.store.clone(),
            world.disk.target().with_broker(&world.run.broker),
            Duration::from_secs(15),
        );
        let watch = tokio::spawn(watch);
        rolled_back(&world.disk).await;
        if moved == Move::Broker {
            // The daemon starts again on that.
            let ended = tokio::time::timeout(SOON, watch).await.unwrap().unwrap();
            assert!(ended.unwrap_err().to_string().contains(PRIOR));
        } else {
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(!watch.is_finished(), "nothing else had moved");
            watch.abort();
        }
        assert_eq!(world.run.broker.url(), PRIOR);
        assert_eq!(world.disk.node.hub_keys(), [OLD_HUB]);

        world.line.mend().await;
        let world = world.restart().await;
        assert_eq!(world.run.broker.url(), PRIOR);
        assert_eq!(world.disk.permanent(), PRIOR);
        let late = world
            .send(
                Way::Bus,
                "op-1.keep",
                action::HUB_SWITCH_CONFIRM,
                &step_of(1),
            )
            .await;
        assert_eq!(late.error_code.as_deref(), Some("hub_switch.rolled_back"));
        assert_eq!(world.disk.node.hub_keys(), [OLD_HUB]);
    }
}

/// The agent is down when the deadline comes. Its next start rolls back before it dials anybody, and what the Hub sends again
/// moves nothing.
#[tokio::test(flavor = "multi_thread")]
async fn hub_switch_restart_at_the_deadline_rolls_back_before_any_order() {
    let world = World::new().await;
    world
        .switched(Way::Bus, 1, &prepare_of(1, Move::Vpn, PRIOR, 2))
        .await;
    // A restart before it keeps the switch, with its deadline.
    let world = world.restart().await;
    assert_eq!(world.disk.phase(), HubSwitchPhase::Switched);
    let deadline = world
        .disk
        .node
        .store
        .load()
        .unwrap()
        .unwrap()
        .prepare
        .deadline;
    tokio::time::sleep((deadline - Utc::now()).to_std().unwrap_or_default()).await;
    let world = world.restart().await;
    assert_eq!(world.disk.phase(), HubSwitchPhase::RolledBack);
    assert_eq!(world.disk.node.hub_keys(), [OLD_HUB]);
    let after = world.disk.saved();

    // The journal answers the order that ran, and does not run it again.
    let id = format!("op-1.{}", action::HUB_SWITCH_EXECUTE).replace('_', "-");
    for way in [Way::Bus, Way::Nats] {
        let again = world
            .send(way, &id, action::HUB_SWITCH_EXECUTE, &step_of(1))
            .await;
        assert_eq!(again.output["phase"], "switched", "{again:?}");
    }
    for (id, kind) in [
        ("op-1.go.1", action::HUB_SWITCH_EXECUTE),
        ("op-1.keep", action::HUB_SWITCH_CONFIRM),
    ] {
        let refused = world.send(Way::Bus, id, kind, &step_of(1)).await;
        assert_eq!(
            refused.error_code.as_deref(),
            Some("hub_switch.rolled_back")
        );
    }
    assert_eq!(world.disk.saved(), after);
    assert_eq!(world.disk.node.hub_keys(), [OLD_HUB]);
}

/// How often `client` connected so far.
fn connects(client: &async_nats::Client) -> u64 {
    client
        .statistics()
        .connects
        .load(std::sync::atomic::Ordering::SeqCst)
}

fn port(url: &str) -> u16 {
    url.rsplit(':').next().unwrap().parse().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_hub_switch_over_the_bus_reconnects_the_broker_only_for_another_broker() {
    let (old, new) = tokio::join!(Nats::start(), Nats::start());
    let world = World::with(&old.url, dialed).await;
    let client = world.client();
    let bus = world.line.node.status().borrow().connected.clone();
    assert_eq!(connects(&client), 1);

    // The VPN moves there and back, and there for good.
    for (operation, end) in [
        (1, action::HUB_SWITCH_ROLLBACK),
        (2, action::HUB_SWITCH_CONFIRM),
    ] {
        let prepare = prepare_of(operation, Move::Vpn, &old.url, 300);
        world.switched(Way::Bus, operation, &prepare).await;
        let id = format!("op-{operation}.end");
        assert!(world.send(Way::Bus, &id, end, &step_of(operation)).await.ok);
    }
    client.flush().await.unwrap();
    assert_eq!(connects(&client), 1, "the broker stayed");

    let on = async |url: &str, connections: u64| {
        eventually("the broker connection moves", || {
            client.server_info().port == port(url) && connects(&client) == connections
        })
        .await;
    };
    // The broker moves there, back when the Hub says so, and there for good.
    world
        .switched(Way::Bus, 3, &prepare_of(3, Move::Broker, &new.url, 300))
        .await;
    on(&new.url, 2).await;
    // The same order again, and another one for the same step.
    world
        .switched(Way::Bus, 3, &prepare_of(3, Move::Broker, &new.url, 300))
        .await;
    let again = world
        .send(
            Way::Nats,
            "op-3.again",
            action::HUB_SWITCH_EXECUTE,
            &step_of(3),
        )
        .await;
    assert_eq!(again.output["replay"], true);
    world
        .send(
            Way::Bus,
            "op-3.back",
            action::HUB_SWITCH_ROLLBACK,
            &step_of(3),
        )
        .await;
    on(&old.url, 3).await;
    world
        .switched(Way::Bus, 4, &prepare_of(4, Move::Broker, &new.url, 300))
        .await;
    on(&new.url, 4).await;
    let kept = world
        .send(
            Way::Bus,
            "op-4.keep",
            action::HUB_SWITCH_CONFIRM,
            &step_of(4),
        )
        .await;
    assert!(kept.ok, "{kept:?}");
    client.flush().await.unwrap();
    assert_eq!(connects(&client), 4, "a confirmation moves nothing");
    assert_eq!(world.disk.permanent(), new.url);
    assert_eq!(
        world.line.node.status().borrow().connected,
        bus,
        "the bus connection stayed all along"
    );
}

/// The new broker never answered, so the client hears nothing any more. The agent starts again on the prior one.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_hub_switch_rollback_over_the_bus_leaves_a_broker_that_is_gone() {
    let old = Nats::start().await;
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let gone = format!("nats://{}", closed.local_addr().unwrap());
    drop(closed);
    let world = World::with(&old.url, dialed).await;
    let client = world.client();
    world
        .switched(Way::Bus, 1, &prepare_of(1, Move::Broker, &gone, 300))
        .await;
    eventually("the client left", || {
        client.connection_state() == State::Disconnected
    })
    .await;
    let stranded = tokio::time::timeout(Duration::from_millis(500), world.run.broker.stranded());
    assert!(stranded.await.is_err(), "the switch waits for its broker");
    let back = world
        .send(
            Way::Bus,
            "op-1.back",
            action::HUB_SWITCH_ROLLBACK,
            &step_of(1),
        )
        .await;
    assert_eq!(back.output["phase"], "rolled_back", "{back:?}");
    tokio::time::timeout(SOON, world.run.broker.stranded())
        .await
        .unwrap();
    assert_eq!(
        world.run.broker.url(),
        old.url,
        "the broker the restart dials"
    );
    let world = world.restart().await;
    assert_eq!(world.run.broker.url(), old.url);
}

/// The deadline as the daemon keeps it.
fn watched(world: &World) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    tokio::spawn(watch_deadline(
        world.disk.node.store.clone(),
        world.disk.target().with_broker(&world.run.broker),
        Duration::from_millis(100),
    ))
}

async fn rolled_back(disk: &Disk) {
    eventually("the deadline rolls back", || {
        disk.phase() == HubSwitchPhase::RolledBack
    })
    .await;
}

/// The Hub's word is lost, and that alone. The tunnel goes back, and nothing else of the agent notices.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_hub_switch_vpn_deadline_rolls_back_beside_a_healthy_broker() {
    let nats = Nats::start().await;
    let world = World::with(&nats.url, dialed).await;
    let client = world.client();
    let watch = watched(&world);
    let bus = world.line.node.status().borrow().connected.clone();
    for (operation, way) in [(1, Way::Bus), (2, Way::Nats)] {
        let prepare = prepare_of(operation, Move::Vpn, &nats.url, 2);
        world.switched(way, operation, &prepare).await;
        assert_eq!(world.disk.node.hub_keys(), [new_hub()]);
        rolled_back(&world.disk).await;
        eventually("the prior tunnel", || {
            world.disk.node.hub_keys() == [OLD_HUB]
        })
        .await;
        for late in [Way::Bus, Way::Nats] {
            let id = format!("op-{operation}.keep.{late:?}");
            let refused = world
                .send(late, &id, action::HUB_SWITCH_CONFIRM, &step_of(operation))
                .await;
            assert_eq!(
                refused.error_code.as_deref(),
                Some("hub_switch.rolled_back")
            );
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !watch.is_finished(),
            "the agent goes on, and watches the next"
        );
    }
    client.flush().await.unwrap();
    assert_eq!(
        (connects(&client), client.connection_state()),
        (1, State::Connected)
    );
    assert_eq!(world.line.node.status().borrow().connected, bus);
    assert_eq!(world.run.broker.url(), nats.url);
    let stranded = tokio::time::timeout(Duration::from_millis(100), world.run.broker.stranded());
    assert!(stranded.await.is_err());
    watch.abort();
}

/// Whatever a prepare names, nothing moved before its execute.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_hub_switch_expired_prepare_leaves_the_broker_connection_alone() {
    let nats = Nats::start().await;
    let world = World::with(&nats.url, dialed).await;
    let client = world.client();
    let watch = watched(&world);
    for (operation, moved, broker) in [(1, Move::Vpn, &*nats.url), (2, Move::Broker, DEST)] {
        let prepare = prepare_of(operation, moved, broker, 1);
        let id = format!("op-{operation}.stage");
        let staged = world
            .send(Way::Bus, &id, action::HUB_SWITCH_PREPARE, &prepare)
            .await;
        assert!(staged.ok, "{staged:?}");
        rolled_back(&world.disk).await;
        let id = format!("op-{operation}.go");
        let refused = world
            .send(
                Way::Bus,
                &id,
                action::HUB_SWITCH_EXECUTE,
                &step_of(operation),
            )
            .await;
        assert_eq!(
            refused.error_code.as_deref(),
            Some("hub_switch.rolled_back")
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!watch.is_finished(), "{moved:?}");
        assert_eq!(world.disk.node.hub_keys(), [OLD_HUB]);
        assert_eq!(world.disk.node.syncs(), 0);
    }
    client.flush().await.unwrap();
    assert_eq!(
        (connects(&client), client.connection_state()),
        (1, State::Connected)
    );
    assert_eq!(world.run.broker.url(), nats.url);
    watch.abort();
}

/// Everything of the agent that names or dials the broker does so at `url`, where the Hub answers.
async fn everything_is_on(world: &World, url: &str) {
    let hub = async_nats::connect(url).await.unwrap();
    let answers = confirm::tests::answers(&hub, NODE, |reply| reply).await;
    let run = &world.run;
    assert_eq!(run.broker.url(), url);
    let observed = run.observer.observe(Utc::now()).unwrap();
    let applied = serde_json::from_value(json!({"revision": 1, "digest": "0".repeat(64)})).unwrap();
    let confirmed =
        tokio::task::block_in_place(|| run.firewall.ask(applied, Duration::from_secs(3)));
    answers.abort();
    let named = (observed.target.as_deref(), run.firewall.port(), confirmed);
    assert_eq!(named, (Some(url), Ok(Some(port(url))), Ok(())));
}

/// The broker moved for good and the one before is gone. Then the VPN does not get through, and goes back.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_hub_switch_vpn_rollback_after_a_broker_move_keeps_every_connection_there() {
    for ordered in [true, false] {
        let (old, new) = tokio::join!(Nats::start(), Nats::start());
        let world = World::with(&old.url, dialed).await;
        let client = world.client();
        let watch = watched(&world);
        everything_is_on(&world, &old.url).await;
        world
            .switched(Way::Bus, 1, &prepare_of(1, Move::Broker, &new.url, 300))
            .await;
        eventually("the client is there", || {
            client.server_info().port == port(&new.url)
        })
        .await;
        let kept = world
            .send(
                Way::Bus,
                "op-1.keep",
                action::HUB_SWITCH_CONFIRM,
                &step_of(1),
            )
            .await;
        assert!(kept.ok, "{kept:?}");
        drop(old);
        everything_is_on(&world, &new.url).await;

        let seconds = if ordered { 300 } else { 2 };
        let prepare = prepare_of(2, Move::Vpn, &new.url, seconds);
        world.switched(Way::Bus, 2, &prepare).await;
        everything_is_on(&world, &new.url).await;
        if ordered {
            let back = world
                .send(
                    Way::Bus,
                    "op-2.back",
                    action::HUB_SWITCH_ROLLBACK,
                    &step_of(2),
                )
                .await;
            assert!(back.ok, "{back:?}");
        }
        rolled_back(&world.disk).await;
        everything_is_on(&world, &new.url).await;
        assert_eq!(client.server_info().port, port(&new.url));
        assert_eq!(connects(&client), 2, "there, and nowhere since");
        assert!(ordered || !watch.is_finished());
        watch.abort();
        // The next start reads it from the disk.
        let world = world.restart().await;
        everything_is_on(&world, &new.url).await;
    }
}

/// The agent died between making the new broker permanent and noting the confirmation, and starts after the deadline.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_hub_switch_recovery_of_a_cut_off_confirmation_dials_the_prior_broker() {
    let old = Nats::start().await;
    let world = World::with(&old.url, no_client).await;
    world
        .switched(Way::Bus, 1, &prepare_of(1, Move::Broker, DEST, 1))
        .await;
    std::fs::write(&world.disk.env, format!("ORBIT_NATS_URL={DEST}\n")).unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let world = world.restart().await;
    assert_eq!(world.disk.phase(), HubSwitchPhase::RolledBack);
    everything_is_on(&world, &old.url).await;
}

/// A start with no switch under way takes the broker from `agent.env`, also when that changed since the last switch ended.
#[tokio::test(flavor = "multi_thread")]
async fn hub_switch_a_clean_start_takes_the_broker_from_the_bootstrap_file() {
    const EDITED: &str = "nats://10.9.0.3:4333";
    let named = |world: &World, url: &str| {
        let run = &world.run;
        let observed = run.observer.observe(Utc::now()).unwrap();
        assert_eq!(run.broker.url(), url);
        assert_eq!(observed.target.as_deref(), Some(url));
        assert_eq!(run.firewall.port(), Ok(Some(port(url))));
    };
    let world = World::new().await;
    named(&world, PRIOR);
    world
        .switched(Way::Bus, 1, &prepare_of(1, Move::Broker, DEST, 300))
        .await;
    let back = world
        .send(
            Way::Bus,
            "op-1.back",
            action::HUB_SWITCH_ROLLBACK,
            &step_of(1),
        )
        .await;
    assert!(back.ok, "{back:?}");
    std::fs::write(&world.disk.env, format!("ORBIT_NATS_URL={EDITED}\n")).unwrap();
    let world = world.restart().await;
    named(&world, EDITED);
    // A confirmed switch goes on deciding it.
    world
        .switched(Way::Bus, 2, &prepare_of(2, Move::Broker, DEST, 300))
        .await;
    let kept = world
        .send(
            Way::Bus,
            "op-2.keep",
            action::HUB_SWITCH_CONFIRM,
            &step_of(2),
        )
        .await;
    assert!(kept.ok, "{kept:?}");
    std::fs::write(&world.disk.env, format!("ORBIT_NATS_URL={PRIOR}\n")).unwrap();
    let world = world.restart().await;
    named(&world, DEST);
}

/// The start rolls the switch back and cannot bring the tunnel back. What the agent dials and what it names is the prior
/// broker all the same, though the bootstrap file it read names the other one.
#[tokio::test(flavor = "multi_thread")]
async fn hub_switch_a_start_that_fails_to_restore_the_tunnel_still_goes_back_to_the_prior_broker() {
    let world = World::new().await;
    world
        .switched(Way::Bus, 1, &prepare_of(1, Move::Vpn, DEST, 1))
        .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let disk = &world.disk;
    disk.node.break_tunnel();
    let broker = Broker::new(DEST);
    let failed = start(&disk.node.store, disk.target(), &broker, Utc::now());
    assert!(failed.is_err());
    assert_eq!(disk.phase(), HubSwitchPhase::RolledBack);
    assert_eq!(
        (broker.url(), disk.permanent()),
        (PRIOR.into(), PRIOR.into())
    );
}

//! The agent's own way from NATS to the message bus ([`orbit_agent::transport`]), against this Hub: its records, its callout on a real
//! `nats-server`, its receipts and a real bus. The Hub can stop and start again, with new connections of its own.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Json, Router, http::StatusCode, routing::post};
use chrono::Utc;
use laravel::Application;
use nkeys::KeyPair;
use orbit_agent::bus::{Bus, HubOrigin, Pace, Settings};
use orbit_agent::bus_orders::{BusOrders, BusReceipts};
use orbit_agent::identity::{Mover, load, move_to_identity, resolve, store};
use orbit_agent::journal::Journal;
use orbit_agent::lane::HubKey;
use orbit_agent::orders::{ACK_WAIT, ClaimBusy, OrderDelivery, OrderHandler};
use orbit_agent::transport::{NatsOrders, Session, Start, reached, start};
use orbit_proto::identity::client;
use orbit_proto::node_key::{CERTIFY_PATH, Certify, NodeKey};
use orbit_proto::seal::SealKey;
use orbit_proto::{ActionRequest, ActionResult, Order, action, stream, subject};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::db::node_wire::{Phase, test_legacy};
use crate::live_bus::LiveBus;
use crate::nats_auth::tests::{Live, keys};
use crate::operations::{self, JobResult, Resumed, kind};
use crate::presence::{Presence, Transport};
use crate::{AppState, bus, bus_link, db, nats_auth};
use orbit_hub_core::node_id::NodeId;
use orbit_hub_core::{bus_access::Access, node_wire};

const NODE: &str = "beast";
const ADDRESS: &str = "10.44.0.50";
const PREFIX: &str = "alt";
const SOON: Duration = Duration::from_secs(20);

type Asked = (Certify, oneshot::Sender<Option<Value>>);

/// One run of the Hub. Dropped or stopped, nothing of it answers any more, and its connections are its own.
struct Hub {
    state: AppState,
    nats: async_nats::Client,
    tasks: Vec<JoinHandle<()>>,
}

impl Hub {
    async fn start(app: &Application, live: &Live, bus: Option<&LiveBus>) -> Self {
        let nats = async_nats::ConnectOptions::with_nkey(keys().connect_seed())
            .connect(&live.url)
            .await
            .unwrap();
        let state = AppState {
            nats: nats.clone(),
            subject_prefix: PREFIX.into(),
            nats_keys: Arc::new(keys()),
            bus: Arc::new(bus::Bus::new(nats.clone(), PREFIX)),
            bus_link: Arc::default(),
            bus_access: Arc::new(Access::new(None)),
            wires: Arc::default(),
            presence: Presence::default(),
            locks: Default::default(),
            operation_runs: Default::default(),
            ..(*crate::api::tests::state(app).await).clone()
        };
        let receipts = state.bus.setup().await.unwrap();
        let mut hub = Self {
            state: state.clone(),
            nats,
            tasks: Vec::new(),
        };
        let callout = nats_auth::subscribe(&state.nats).await.unwrap();
        let admits = state.clone();
        hub.run(async move { drop(nats_auth::serve(admits, callout).await) });
        let movers = node_wire::start(&state).await.unwrap();
        hub.run(node_wire::serve(state.clone(), movers));
        let router = state.clone();
        hub.run(async move {
            // As the Hub's own start does.
            let fate = |order: String| async move {
                let operation = order.split('.').next().and_then(|id| id.parse().ok());
                let Some(operation) = operation else {
                    return bus::ReceiptFate::Drop;
                };
                let found = db::get_operation(operation).await;
                bus::ReceiptFate::of(&order, found.map(|found| found.map(|op| op.status)))
            };
            drop(router.bus.route_receipts(receipts, fate).await);
        });
        if let Some(bus) = bus {
            bus.found_by(&state);
            hub.run(bus_link::follow(state));
        }
        hub
    }

    fn run(&mut self, task: impl Future<Output = ()> + Send + 'static) {
        self.tasks.push(laravel::task::spawn(task));
    }

    /// The process ends: its tasks, and its connections to NATS and to the bus.
    async fn stop(self) {
        for task in self.tasks {
            task.abort();
            let _ = task.await;
        }
        // Its client to the bus goes with its last holder.
        drop(self.state);
        self.nats.drain().await.unwrap();
        while self.nats.flush().await.is_ok() {}
    }
}

/// The node with its disk, its secrets and the Hub's HTTP.
struct Node {
    key: KeyPair,
    id: NodeId,
    seal: Arc<SealKey>,
    state: tempfile::TempDir,
    hub_key: HubKey,
    /// The Hub's origin.
    url: String,
    /// The answers of `node:bus-certificate`: whether each was a certificate.
    certified: Arc<Mutex<Vec<bool>>>,
}

impl Node {
    /// `NODE`, whose agent is from before the identities with `legacy`.
    async fn new(app: &Application, bus: &LiveBus, legacy: bool) -> Self {
        let (key, seal) = (KeyPair::new_user(), SealKey::generate());
        let now = Utc::now();
        db::insert_node(NODE, NODE, &[], now).await.unwrap();
        db::access::set_address(NODE, Some(ADDRESS)).await.unwrap();
        db::set_nats_key(NODE, &key.public_key()).await.unwrap();
        db::record_seal_key(NODE, &seal.public()).await.unwrap();
        let id = db::node_ids::require(NODE).await.unwrap();
        let disk = tempfile::tempdir().unwrap();
        if legacy {
            test_legacy(NODE, None).await;
        } else {
            store(&disk.path().join("node_id"), &id.to_string()).unwrap();
        }
        let certified: Arc<Mutex<Vec<bool>>> = Arc::default();
        // The answer needs the Hub's records, which only its own tasks reach.
        let (asks, mut asked) = mpsc::unbounded_channel::<Asked>();
        let (state, direct) = (
            (*crate::api::tests::state(app).await).clone(),
            format!("quic://{}", bus.direct),
        );
        let told = Arc::clone(&certified);
        laravel::task::spawn(async move {
            while let Some((request, answer)) = asked.recv().await {
                let peer = ADDRESS.parse().unwrap();
                let certified = bus_link::certify(&state, &request, peer, Utc::now()).await;
                told.lock().unwrap().push(certified.is_ok());
                let hub = db::hub_key::signing_key().await.unwrap();
                let body = certified.ok().map(|mut certified| {
                    // The address in the records is nobody's here.
                    certified.endpoints = vec![direct.clone()];
                    json!({"data": certified.sign(&hub, &request)})
                });
                let _ = answer.send(body);
            }
        });
        let route = post(move |Json(request): Json<Certify>| {
            let asks = asks.clone();
            async move {
                let (answer, answered) = oneshot::channel();
                asks.send((request, answer)).unwrap();
                match answered.await.unwrap() {
                    Some(body) => (StatusCode::OK, Json(body)),
                    None => (StatusCode::FORBIDDEN, Json(json!({}))),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let routes = Router::new().route(CERTIFY_PATH, route);
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        // A bus that runs hears of the node. One that starts later gets it with the rest.
        let records = crate::api::tests::state(app).await;
        bus_link::sync(&records).await.unwrap();
        let hub_key = db::hub_key::public_key().await.unwrap();
        Self {
            id,
            key,
            seal: Arc::new(seal),
            state: disk,
            hub_key: HubKey::new(orbit_proto::bulk::parse_hub_key(&hub_key)),
            url,
            certified,
        }
    }

    fn id_path(&self) -> PathBuf {
        self.state.path().join("node_id")
    }

    /// Who the agent is when it starts now, from its disk.
    fn wire(&self) -> (String, bool) {
        let stored = load(&self.id_path()).unwrap();
        let wire = resolve(NODE, &[("node_id", stored.as_deref())]).unwrap();
        (wire.token, wire.named)
    }

    async fn connect(&self, live: &Live, token: &str) -> anyhow::Result<async_nats::Client> {
        let options = async_nats::ConnectOptions::with_nkey(self.key.seed().unwrap())
            .custom_inbox_prefix(subject::inbox(token))
            .name(client(token));
        Ok(options.connect(&live.url).await?)
    }

    /// The agent's bus, as its start makes it: an agent under its name has none.
    fn bus(&self) -> Option<Bus> {
        let (node, named) = self.wire();
        let bus = || {
            Bus::start(Settings {
                hub: HubOrigin::read(Some(&self.url)),
                address: None,
                node,
                key: NodeKey::from_seed(&self.key.seed().unwrap()).unwrap(),
                hub_key: self.hub_key.clone(),
                state: self.state.path().to_owned(),
                pace: Pace {
                    first_pause: Duration::from_millis(100),
                    longest_pause: Duration::from_millis(400),
                    ..Pace::default()
                },
            })
            .unwrap()
        };
        (!named).then(bus)
    }

    async fn phase(&self) -> (Option<String>, Option<Phase>) {
        let wire = db::node_wire::of_id(self.id).await.unwrap().unwrap();
        (wire.legacy, wire.phase)
    }

    fn journal(&self) -> Journal {
        Journal::open(&self.state.path().join("journal")).unwrap()
    }
}

/// The fleet's bus, which no Hub found yet.
async fn a_bus(app: &Application) -> LiveBus {
    let (node, address, now) = ("bus-holder", "10.44.0.200", Utc::now());
    db::insert_node(node, node, &[], now).await.unwrap();
    db::access::set_address(node, Some(address)).await.unwrap();
    let state = (*crate::api::tests::state(app).await).clone();
    let mut bus = LiveBus::down(&state, address).await;
    db::set_role(node, orbit_proto::BUS_ROLE, "active", now)
        .await
        .unwrap();
    bus.start().await;
    bus
}

async fn eventually(what: &str, mut reached: impl AsyncFnMut() -> bool) {
    let wait = async {
        while !reached().await {
            sleep(Duration::from_millis(20)).await;
        }
    };
    let ended = timeout(SOON * 3, wait).await;
    assert!(ended.is_ok(), "never happened: {what}");
}

/// What the node does with its orders: each run has an effect of its own, and answers with that.
#[derive(Clone)]
struct Platform {
    running: Arc<Mutex<HashSet<String>>>,
    gate: Arc<Semaphore>,
    effects: Arc<Mutex<Vec<(String, String)>>>,
}

struct Claim(Arc<Mutex<HashSet<String>>>, String);

impl Drop for Claim {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

impl Platform {
    fn new(gate: usize) -> Self {
        Self {
            running: Arc::default(),
            gate: Arc::new(Semaphore::new(gate)),
            effects: Arc::default(),
        }
    }

    fn effects(&self) -> Vec<(String, String)> {
        self.effects.lock().unwrap().clone()
    }
}

impl OrderHandler for Platform {
    type Claim = Claim;
    type After = ();

    fn claim(&self, id: &str) -> Result<Claim, ClaimBusy> {
        if !self.running.lock().unwrap().insert(id.to_owned()) {
            return Err(ClaimBusy::Running);
        }
        Ok(Claim(Arc::clone(&self.running), id.to_owned()))
    }

    async fn execute<D: OrderDelivery>(
        &self,
        delivery: &D,
        claim: &Claim,
        _: bool,
        _: chrono::DateTime<Utc>,
        request: ActionRequest,
        ack_wait: Duration,
    ) -> (ActionResult, Option<()>) {
        let effect = uuid::Uuid::new_v4().to_string();
        let done = (claim.1.clone(), effect.clone());
        self.effects.lock().unwrap().push(done);
        let work = async { self.gate.acquire().await.unwrap().forget() };
        orbit_proto::jetstream::with_progress_ack(delivery, ack_wait, work).await;
        let output = json!({"effect": effect});
        (ActionResult::success(request.id, output), None)
    }

    async fn on_settled(&self, _: &Order, _: &ActionResult, _: bool, _: bool, _: Option<()>) {}
}

/// The agent on the bus finishes what waits for it in JetStream, over connections that `opened` gets.
fn leaves(
    node: &Node,
    live: &Live,
    platform: &Platform,
    opened: &Arc<Mutex<Vec<async_nats::Client>>>,
) -> JoinHandle<anyhow::Result<()>> {
    let (id, url, seed) = (
        node.id.to_string(),
        live.url.clone(),
        node.key.seed().unwrap(),
    );
    let seal = Arc::clone(&node.seal);
    let orders = NatsOrders::new(PREFIX, &id, node.journal(), seal, ACK_WAIT);
    let (platform, opened) = (platform.clone(), Arc::clone(opened));
    tokio::spawn(async move {
        let open = || async {
            let options = async_nats::ConnectOptions::with_nkey(seed.clone())
                .custom_inbox_prefix(subject::inbox(&id))
                .name(client(&id));
            let client = options.connect(&url).await?;
            opened.lock().unwrap().push(client.clone());
            Ok(Session {
                client,
                handler: platform.clone(),
                lost: Box::pin(std::future::pending()),
                beside: Box::new(()),
            })
        };
        orders.serve(None, watch::channel(true).1, open).await
    })
}

/// What the node's consumer says by itself: to deliver, and to be acknowledged. None without one.
async fn counts(live: &Live, node: &Node) -> Option<(u64, usize)> {
    let js = async_nats::jetstream::new(live.hub.clone());
    let orders = js.get_stream(stream::orders(PREFIX)).await.unwrap();
    let consumer = stream::node_consumer(&node.id.to_string());
    let info = orders.consumer_info(consumer).await.ok()?;
    Some((info.num_pending, info.num_ack_pending))
}

/// The receipts that wait for a Hub.
async fn stored_receipts(live: &Live) -> u64 {
    let js = async_nats::jetstream::new(live.hub.clone());
    let mut receipts = js.get_stream(stream::receipts(PREFIX)).await.unwrap();
    receipts.info().await.unwrap().state.messages
}

fn is_closed(client: &async_nats::Client) -> bool {
    use futures::FutureExt as _;
    let sent = client.flush().now_or_never();
    sent.is_some_and(|sent| sent.is_err())
}

/// The whole move of an agent under its node's name that knows the Hub's origin already. It stores its identity and starts again
/// while the Hub cannot finish its part. Neither that start nor the next, nor another Hub, brings it on the bus before the name is
/// gone. Once it moved, it starts on the bus without NATS.
#[laravel::test(app = crate::app::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_agent_finishes_its_move_to_the_identity_before_it_gets_on_the_bus(
    app: Application,
) {
    let live = Live::boot().await;
    let mut state = (*crate::api::tests::state(&app).await).clone();
    state.subject_prefix = PREFIX.into();
    let bus = LiveBus::serving(&state).await;
    let node = Node::new(&app, &bus, true).await;
    let mut hub = Hub::start(&app, &live, None).await;
    let id = node.id.to_string();

    // Under its name it is on NATS alone.
    assert_eq!(node.wire(), (NODE.to_owned(), true));
    assert!(node.bus().is_none());
    let former = node.connect(&live, NODE).await.unwrap();
    let mover = Mover {
        client: former.clone(),
        prefix: PREFIX.into(),
        node: NODE.into(),
        nats_key: node.key.public_key(),
        hub_key: node.hub_key.clone(),
    };
    let keep = |id: &str| store(&node.id_path(), id);
    let moved = move_to_identity(&mover, || async {}, keep);
    let moved = timeout(SOON, moved).await.unwrap().unwrap();
    assert_eq!((moved, node.wire()), (id.clone(), (id.clone(), false)));
    drop((former, mover));

    // The Hub cannot clear the name yet: a policy of it counts further than the one of the identity.
    let policies = async_nats::jetstream::new(live.hub.clone())
        .create_key_value(async_nats::jetstream::kv::Config {
            bucket: orbit_proto::egress::bucket(PREFIX),
            ..Default::default()
        })
        .await
        .unwrap();
    let policy = |revision: u64| {
        let policy = json!({"revision": revision, "origin": null, "instances": {}});
        serde_json::to_vec(&policy).unwrap()
    };
    for key in [format!("state.{NODE}"), NODE.to_owned()] {
        policies.put(key, policy(7).into()).await.unwrap();
    }
    for restarted in [false, true] {
        if restarted {
            hub.stop().await;
            hub = Hub::start(&app, &live, None).await;
        }
        let own = node.bus();
        let began = start(own.as_ref(), node.connect(&live, &id)).await;
        assert!(began.is_err(), "restarted: {restarted}: {began:?}");
        let asked = node.certified.lock().unwrap().clone();
        assert!(!asked.contains(&true), "it got a certificate: {asked:?}");
        assert_eq!(state.presence.transport(NODE), None, "it joined the bus");
        assert_eq!(
            node.phase().await,
            (Some(NODE.into()), Some(Phase::CuttingOver))
        );
    }

    policies
        .put(format!("state.{id}"), policy(8).into())
        .await
        .unwrap();
    let own = node.bus().unwrap();
    let began = start(Some(&own), node.connect(&live, &id)).await.unwrap();
    assert!(matches!(began, Start::Nats(_)), "NATS finishes the move");
    assert_eq!(node.phase().await, (None, None));
    timeout(SOON, reached(&own)).await.expect("it moves then");
    eventually("the Hub finds it on the bus", async || {
        state.presence.transport(NODE) == Some(Transport::Bus)
    })
    .await;
    drop((own, began));

    // A node that moved needs no NATS.
    hub.stop().await;
    let own = node.bus();
    let began = start(own.as_ref(), async { Err::<(), _>("NATS is down") }).await;
    assert!(matches!(began, Ok(Start::Bus(_))), "{began:?}");
}

/// The Hub never sent this node an order. Its admission makes the consumer, whose own zeros let the agent leave.
#[laravel::test(app = crate::app::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_fresh_node_leaves_nats_on_its_consumers_own_word(app: Application) {
    let live = Live::boot().await;
    let bus = a_bus(&app).await;
    let node = Node::new(&app, &bus, false).await;
    let _hub = Hub::start(&app, &live, None).await;
    assert_eq!(counts(&live, &node).await, None, "no order, no consumer");
    let (platform, opened) = (Platform::new(1), Arc::default());
    let left = leaves(&node, &live, &platform, &opened);
    timeout(SOON, left).await.unwrap().unwrap().unwrap();
    assert_eq!(counts(&live, &node).await, Some((0, 0)));
    let clients = opened.lock().unwrap().clone();
    assert!(clients.iter().all(is_closed));
    assert!(platform.effects().is_empty());
}

/// JetStream takes no consumer for a while. The node gets in all the same, and the consumer comes once it can.
#[laravel::test(app = crate::app::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_admission_does_not_wait_for_the_consumer_that_it_asks_for(app: Application) {
    let live = Live::boot().await;
    let bus = a_bus(&app).await;
    let node = Node::new(&app, &bus, false).await;
    let hub = Hub::start(&app, &live, None).await;
    let js = async_nats::jetstream::new(live.hub.clone());
    js.delete_stream(stream::orders(PREFIX)).await.unwrap();
    let (platform, opened) = (Platform::new(1), Arc::default());
    let left = leaves(&node, &live, &platform, &opened);
    eventually("it is admitted", async || {
        !opened.lock().unwrap().is_empty()
    })
    .await;
    sleep(Duration::from_millis(500)).await;
    assert!(!left.is_finished(), "nobody said that nothing is left");
    hub.state.bus.setup().await.unwrap();
    timeout(SOON, left).await.unwrap().unwrap().unwrap();
    assert_eq!(counts(&live, &node).await, Some((0, 0)));
}

async fn ping(state: &AppState, id: &str) -> JobResult {
    operations::send_order(state, NODE, action::PING, json!({}), id.to_owned()).await
}

/// The Hub stops before its order is delivered, while the order runs, and before it read the receipt. Each time the next one sends
/// the order again, and the last gets what the one run did. The agent is on the bus all the while, and leaves NATS after all of it.
#[laravel::test(app = crate::app::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_restarted_hub_gets_the_result_of_an_order_that_an_agent_finishes_as_it_leaves(
    app: Application,
) {
    fn resumable(state: &AppState, _: &db::Operation) -> Option<Resumed> {
        let state = state.clone();
        let job =
            async move { operations::send_action(&state, NODE, action::PING, json!({})).await };
        Some(Resumed::from(Box::pin(job) as operations::Job))
    }
    let live = Live::boot().await;
    let bus = a_bus(&app).await;
    let node = Node::new(&app, &bus, false).await;
    let id = node.id.to_string();
    let op = operations::record(NODE, kind::NODE_CONVERGE, json!({}))
        .await
        .unwrap();
    let order = operations::first_order_id(op.id, action::PING);
    let pinned = db::order_transports::pin(&order, NODE, Some(Transport::Nats)).await;
    assert_eq!(pinned.unwrap(), Transport::Nats);

    // Sent, and not delivered.
    let mut hub = Hub::start(&app, &live, Some(&bus)).await;
    let (state, sent) = (hub.state.clone(), order.clone());
    hub.run(async move { drop(ping(&state, &sent).await) });
    eventually("the order is stored", async || {
        counts(&live, &node).await == Some((1, 0))
    })
    .await;
    hub.stop().await;

    // The next Hub sends it again. The agent starts on the bus and takes both.
    let mut hub = Hub::start(&app, &live, Some(&bus)).await;
    let (state, sent) = (hub.state.clone(), order.clone());
    hub.run(async move { drop(ping(&state, &sent).await) });
    let own = node.bus().unwrap();
    let down = async { Err::<(), _>("NATS comes later") };
    let Ok(Start::Bus(on_bus)) = start(Some(&own), down).await else {
        panic!("the agent starts on the bus");
    };
    let platform = Platform::new(0);
    let served = BusOrders::new(
        &id,
        node.hub_key.clone(),
        node.journal(),
        platform.clone(),
        BusReceipts::new(on_bus.clone(), &id),
    );
    let _served = served.serve(&on_bus).await.unwrap();
    let opened: Arc<Mutex<Vec<async_nats::Client>>> = Arc::default();
    let left = leaves(&node, &live, &platform, &opened);
    eventually("the order runs, and its copy waits", async || {
        platform.effects().len() == 1 && counts(&live, &node).await == Some((0, 2))
    })
    .await;
    hub.stop().await;

    // It ends while there is no Hub. Nobody reads the receipt, and NATS stays for the copy.
    platform.gate.add_permits(1);
    eventually("the receipt is stored", async || {
        stored_receipts(&live).await == 1
    })
    .await;
    assert!(!left.is_finished(), "a copy has no acknowledgement yet");
    assert!(!is_closed(&opened.lock().unwrap()[0]));
    assert_ne!(counts(&live, &node).await, Some((0, 0)));

    // The last Hub goes on with the Operation itself.
    let hub = Hub::start(&app, &live, Some(&bus)).await;
    orbit_hub_core::operations::resume(&hub.state, resumable)
        .await
        .unwrap();
    let ended = operations::wait_settled(&hub.state, op.id, SOON).await;
    let ended = ended.unwrap();
    assert_eq!(ended.status, db::Status::Succeeded, "{ended:?}");
    let effects = platform.effects();
    let [(ran, effect)] = &effects[..] else {
        panic!("it ran more than once: {effects:?}");
    };
    assert_eq!(*ran, order);
    assert_eq!(ended.result, Some(json!({"effect": effect})));

    timeout(SOON * 3, left).await.unwrap().unwrap().unwrap();
    assert_eq!(counts(&live, &node).await, Some((0, 0)));
    assert!(opened.lock().unwrap().iter().all(is_closed));
    assert_eq!(platform.effects(), effects, "the copies ran nothing");
    eventually("the Hub drops the receipts of the copies", async || {
        stored_receipts(&live).await == 0
    })
    .await;

    // New orders come over the bus.
    eventually("the bus has the node", async || {
        hub.state.presence.transport(NODE) == Some(Transport::Bus)
    })
    .await;
    platform.gate.add_permits(1);
    let next = operations::record(NODE, kind::ACTION, json!({}))
        .await
        .unwrap();
    let next = operations::first_order_id(next.id, action::PING);
    let answer = timeout(SOON, ping(&hub.state, &next)).await.unwrap();
    assert_eq!(answer.unwrap()["effect"], platform.effects()[1].1);
}

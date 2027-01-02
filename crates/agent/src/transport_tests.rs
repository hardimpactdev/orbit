use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_nats::jetstream::{consumer, stream as js_stream};
use orbit_bus::Bus as Server;
use orbit_bus_client::proto::fleet;
use orbit_proto::node_key::NodeKey;
use orbit_proto::{ActionRequest, ActionResult, Order, action, subject};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_util::task::AbortOnDropHandle;

use super::*;
use crate::bus::{HubOrigin, Pace, Settings};
use crate::lane::HubKey;
use crate::orders::{ACK_WAIT, ClaimBusy};
use crate::test_bus::{Fleet, Http, NODE, SOON, endpoint, eventually, logs, public};
use crate::test_nats::Nats;

const PREFIX: &str = "orbit";
const SECRET: &str = "synthetic-hunter2";
/// For a test that waits until JetStream sends an unacknowledged order again. A busy machine may take longer for an order, so
/// every other test has the wait of production.
const SHORT_ACK_WAIT: Duration = Duration::from_secs(2);

/// What the node does with its orders. Copies share it, as the handlers of one agent do.
#[derive(Clone)]
struct Platform {
    running: Arc<Mutex<HashSet<String>>>,
    /// An action ends once it gets a permit.
    gate: Arc<Semaphore>,
    /// The id of each order that began to run.
    ran: Arc<Mutex<Vec<String>>>,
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
            ran: Arc::default(),
        }
    }

    fn ran(&self) -> Vec<String> {
        let mut ran = self.ran.lock().unwrap().clone();
        ran.sort();
        ran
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
        _resuming: bool,
        _expires_at: chrono::DateTime<chrono::Utc>,
        request: ActionRequest,
        ack_wait: Duration,
    ) -> (ActionResult, Option<()>) {
        self.ran.lock().unwrap().push(claim.1.clone());
        let work = async { self.gate.acquire().await.unwrap().forget() };
        orbit_proto::jetstream::with_progress_ack(delivery, ack_wait, work).await;
        (ActionResult::success(request.id, json!({})), None)
    }

    async fn on_settled(&self, _: &Order, _: &ActionResult, _: bool, _: bool, _: Option<()>) {}
}

/// JetStream as the Hub sets it up, and the node's disk. Each start of its agent is a new [`Agent`].
struct World {
    nats: Nats,
    hub: async_nats::Client,
    js: jetstream::Context,
    journal: tempfile::TempDir,
    seal: Arc<SealKey>,
    /// The acknowledgement wait of the node's consumer.
    ack_wait: Duration,
}

/// One run of an agent that leaves NATS.
struct Agent {
    platform: Platform,
    /// Every client it had.
    clients: Arc<Mutex<Vec<async_nats::Client>>>,
    /// How long it may take to leave: an order that comes again after [`SHORT_ACK_WAIT`] is soon, and a slow disk has time.
    patience: Duration,
    leaves: AbortOnDropHandle<anyhow::Result<()>>,
}

impl Agent {
    async fn left(self) {
        let left = tokio::time::timeout(self.patience, self.leaves).await;
        left.expect("the agent leaves NATS").unwrap().unwrap();
        for client in self.clients.lock().unwrap().iter() {
            assert!(
                client
                    .flush()
                    .now_or_never()
                    .is_some_and(|sent| sent.is_err()),
                "each connection is closed, also for who still holds it"
            );
        }
    }

    /// The process dies: with its connections, whatever of it still runs here tells JetStream nothing any more.
    async fn dies(self) {
        self.leaves.abort();
        let clients = self.clients.lock().unwrap().clone();
        for client in clients {
            client.drain().await.unwrap();
            while client.flush().await.is_ok() {}
        }
    }

    /// It does not leave within a while in which it looked many times.
    async fn stays(&self, why: &str) {
        sleep(Duration::from_millis(700)).await;
        assert!(!self.leaves.is_finished(), "{why}");
    }
}

use futures::FutureExt as _;

impl World {
    async fn new() -> Self {
        Self::with_ack_wait(ACK_WAIT).await
    }

    async fn with_ack_wait(ack_wait: Duration) -> Self {
        let nats = Nats::start().await;
        let hub = async_nats::connect(&nats.url).await.unwrap();
        let world = Self {
            js: jetstream::new(hub.clone()),
            hub,
            nats,
            journal: tempfile::tempdir().unwrap(),
            seal: Arc::new(SealKey::generate()),
            ack_wait,
        };
        world
            .stream(stream::orders(PREFIX), subject::orders_all(PREFIX))
            .await;
        world.receipts_stream().await;
        world
    }

    async fn stream(&self, name: String, subject: String) {
        let config = js_stream::Config {
            name,
            subjects: vec![subject],
            retention: js_stream::RetentionPolicy::WorkQueue,
            ..Default::default()
        };
        self.js.create_stream(config).await.unwrap();
    }

    async fn receipts_stream(&self) {
        self.stream(stream::receipts(PREFIX), subject::receipts_all(PREFIX))
            .await;
    }

    async fn consumer(&self) -> consumer::PullConsumer {
        let orders = self.js.get_stream(stream::orders(PREFIX)).await.unwrap();
        let name = stream::node_consumer(NODE);
        let config = consumer::pull::Config {
            durable_name: Some(name.clone()),
            filter_subject: subject::orders(PREFIX, NODE),
            ack_policy: consumer::AckPolicy::Explicit,
            ack_wait: self.ack_wait,
            max_ack_pending: stream::ORDER_ACK_PENDING,
            ..Default::default()
        };
        orders.get_or_create_consumer(&name, config).await.unwrap()
    }

    /// The Hub sends order `id`.
    async fn send(&self, id: &str) {
        self.consumer().await;
        let expires = chrono::Utc::now() + chrono::TimeDelta::minutes(5);
        let params = json!({"password": SECRET});
        let to = self.seal.public();
        let order = Order::sealed(id.into(), action::PING.into(), NODE, &params, expires, &to);
        let body = serde_json::to_vec(&order.unwrap()).unwrap();
        let sent = self.js.publish(subject::orders(PREFIX, NODE), body.into());
        sent.await.unwrap().await.unwrap();
    }

    /// What waits for delivery, and for an acknowledgement.
    async fn left(&self) -> (u64, usize) {
        let info = self.consumer().await.info().await.unwrap().clone();
        (info.num_pending, info.num_ack_pending)
    }

    /// The order of each receipt that JetStream stored.
    async fn receipts(&self) -> Vec<String> {
        let mut stored = self.js.get_stream(stream::receipts(PREFIX)).await.unwrap();
        let state = stored.info().await.unwrap().state.clone();
        let mut orders = Vec::new();
        for at in state.first_sequence..=state.last_sequence {
            let Ok(message) = stored.get_raw_message(at).await else {
                continue;
            };
            let receipt: Receipt = serde_json::from_slice(&message.payload).unwrap();
            assert!(receipt.result.ok);
            orders.push(receipt.order);
        }
        orders.sort();
        orders
    }

    /// An agent that is on the bus and finishes what is left here.
    fn agent(&self, platform: &Platform) -> Agent {
        self.agent_at(platform, self.nats.url.clone())
    }

    fn agent_at(&self, platform: &Platform, url: String) -> Agent {
        let orders = NatsOrders::new(
            PREFIX,
            NODE,
            Journal::open(self.journal.path()).unwrap(),
            Arc::clone(&self.seal),
            self.ack_wait,
        );
        let clients: Arc<Mutex<Vec<async_nats::Client>>> = Arc::default();
        let (handler, held) = (platform.clone(), Arc::clone(&clients));
        let leaves = tokio::spawn(async move {
            let open = || async {
                let client = async_nats::connect(&url).await?;
                held.lock().unwrap().push(client.clone());
                Ok(session(client, &handler))
            };
            orders.serve(None, watch::channel(true).1, open).await
        });
        Agent {
            platform: platform.clone(),
            clients,
            patience: SOON.max(self.ack_wait * 2),
            leaves: AbortOnDropHandle::new(leaves),
        }
    }
}

fn session(client: async_nats::Client, handler: &Platform) -> Session<Platform> {
    Session {
        client,
        handler: handler.clone(),
        lost: std::future::pending().boxed(),
        beside: Box::new(()),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_each_queued_order_runs_once_and_then_the_connection_closes() {
    let world = World::new().await;
    let consumer = world.consumer().await;
    assert_eq!(consumer.cached_info().config.ack_wait, ACK_WAIT);
    let ids: Vec<_> = (0..20).map(|at| format!("op.ping.{at:02}")).collect();
    for id in &ids {
        world.send(id).await;
    }
    let agent = world.agent(&Platform::new(1000));
    let platform = agent.platform.clone();
    agent.left().await;
    assert_eq!(platform.ran(), ids);
    assert_eq!(world.receipts().await, ids);
    assert_eq!(world.left().await, (0, 0));

    // The next start finds nothing and leaves at once.
    world.agent(&platform).left().await;
    assert_eq!(platform.ran(), ids);
}

/// A former process took the order and died. Pulls bring nothing until its acknowledgement wait is over.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_order_a_former_process_left_unacknowledged_is_finished_first() {
    let world = World::with_ack_wait(SHORT_ACK_WAIT).await;
    world.send("op.former.0").await;
    let taken = async_nats::connect(&world.nats.url).await.unwrap();
    let mut former = DirectPull::new(
        jetstream::new(taken),
        &stream::orders(PREFIX),
        &stream::node_consumer(NODE),
    );
    let PullStep::Message(_taken) = former.pull_one().await else {
        panic!("the former process took the order");
    };
    assert_eq!(world.left().await, (0, 1), "nothing is there to pull");

    let agent = world.agent(&Platform::new(1000));
    let platform = agent.platform.clone();
    agent.stays("an empty pull proves nothing").await;
    assert_eq!(platform.ran(), [""; 0]);
    agent.left().await;
    assert_eq!(platform.ran(), ["op.former.0"]);
    assert_eq!(world.receipts().await, ["op.former.0"]);
    assert_eq!(world.left().await, (0, 0));
}

/// The agent dies while it waits, while an order runs, and after an order ran whose receipt is not stored.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_restart_at_any_step_loses_and_repeats_nothing() {
    let world = World::with_ack_wait(SHORT_ACK_WAIT).await;
    world
        .js
        .delete_stream(stream::receipts(PREFIX))
        .await
        .unwrap();
    world.send("op.step.0").await;

    // It ran, and nobody stores the receipt.
    let first = world.agent(&Platform::new(1000));
    let platform = first.platform.clone();
    eventually("the order ran", || platform.ran().len() == 1).await;
    first.stays("its receipt is not stored").await;
    first.dies().await;

    // The next one is stopped while another order runs. An interrupted ping is safe to run again, and ends once.
    world.receipts_stream().await;
    world.send("op.step.1").await;
    let second = world.agent(&Platform::new(0));
    let cut = second.platform.clone();
    eventually("the order runs", || cut.ran() == ["op.step.1"]).await;
    second.stays("an order runs").await;
    second.dies().await;

    let third = world.agent(&Platform::new(1000));
    let resumed = third.platform.clone();
    third.left().await;
    assert_eq!(platform.ran(), ["op.step.0"], "the journal answered it");
    assert_eq!(resumed.ran(), ["op.step.1"]);
    assert_eq!(world.receipts().await, ["op.step.0", "op.step.1"]);
    assert_eq!(world.left().await, (0, 0));
}

/// The stream forgets an order while it runs, so JetStream says that nothing is left. The agent still owes the receipt.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_the_agent_stays_for_a_running_order_and_a_receipt_that_jetstream_forgot() {
    let world = World::new().await;
    world.send("op.aged.0").await;
    let agent = world.agent(&Platform::new(0));
    let platform = agent.platform.clone();
    eventually("the order runs", || platform.ran().len() == 1).await;
    let orders = world.js.get_stream(stream::orders(PREFIX)).await.unwrap();
    orders.purge().await.unwrap();
    assert_eq!(world.left().await, (0, 0));
    agent.stays("the order runs").await;

    world
        .js
        .delete_stream(stream::receipts(PREFIX))
        .await
        .unwrap();
    platform.gate.add_permits(1);
    agent.stays("nobody has the receipt").await;
    world.receipts_stream().await;
    agent.left().await;
    assert_eq!(world.receipts().await, ["op.aged.0"]);
    assert_eq!(platform.ran(), ["op.aged.0"]);
}

/// NATS is away, and then comes back with the order. An agent on the bus goes on all the while.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_drain_waits_for_an_unreachable_server_and_goes_on_after_a_lost_session() {
    let world = World::new().await;
    world.send("op.away.0").await;
    let orders = NatsOrders::new(
        PREFIX,
        NODE,
        Journal::open(world.journal.path()).unwrap(),
        Arc::clone(&world.seal),
        world.ack_wait,
    );
    let (platform, tries) = (Platform::new(1000), AtomicUsize::new(0));
    let (loses, mut lost) = tokio::sync::oneshot::channel();
    let mut loses = Some(loses);
    let lose = Mutex::new(&mut loses);
    let open = || {
        let at = tries.fetch_add(1, Ordering::SeqCst);
        let (url, platform, lose) = (&world.nats.url, &platform, &lose);
        async move {
            let url = if at < 3 { "nats://127.0.0.1:1" } else { url };
            let client = async_nats::connect(url).await?;
            let mut session = session(client, platform);
            if at == 3 {
                // This session is over before it brought anything, as when the broker moved and it cannot follow.
                lose.lock().unwrap().take().unwrap().send(()).unwrap();
                session.lost = std::future::ready(anyhow!("no way back")).boxed();
            }
            Ok(session)
        }
    };
    let served = orders.serve(None, watch::channel(true).1, open);
    tokio::time::timeout(SOON, served).await.unwrap().unwrap();
    assert!(lost.try_recv().is_ok());
    assert!(tries.load(Ordering::SeqCst) >= 5);
    assert_eq!(platform.ran(), ["op.away.0"]);
    assert_eq!(world.receipts().await, ["op.away.0"]);
}

/// Until the agent leaves, its connection stays although nothing waits, and its loss ends the agent.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_agent_on_nats_keeps_its_connection_until_it_leaves() {
    let world = World::new().await;
    world.consumer().await;
    let platform = Platform::new(1000);
    let orders = Arc::new(NatsOrders::new(
        PREFIX,
        NODE,
        Journal::open(world.journal.path()).unwrap(),
        Arc::clone(&world.seal),
        world.ack_wait,
    ));
    let never = || async { Err::<Session<Platform>, _>(anyhow!("it dials nothing")) };
    let client = async_nats::connect(&world.nats.url).await.unwrap();
    let (leave, leaving) = watch::channel(false);
    let (serving, first) = (Arc::clone(&orders), session(client.clone(), &platform));
    let serving = tokio::spawn(async move { serving.serve(Some(first), leaving, never).await });
    sleep(Duration::from_millis(500)).await;
    world.send("op.before.0").await;
    eventually("it runs", || platform.ran() == ["op.before.0"]).await;
    assert!(!serving.is_finished());
    client.flush().await.unwrap();
    leave.send_replace(true);
    tokio::time::timeout(SOON, serving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(client.flush().await.is_err());
    assert_eq!(world.receipts().await, ["op.before.0"]);

    let client = async_nats::connect(&world.nats.url).await.unwrap();
    let mut first = session(client, &platform);
    first.lost = std::future::ready(anyhow!("the prior broker")).boxed();
    let ended = orders
        .serve(Some(first), watch::channel(false).1, never)
        .await;
    assert_eq!(ended.unwrap_err().to_string(), "the prior broker");
}

/// The node's consumer is not there, so nobody says what is left. The agent stays until there is one that reports its zeros.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_missing_consumer_keeps_nats_until_there_is_one_that_has_nothing_left() {
    let world = World::new().await;
    let agent = world.agent(&Platform::new(1000));
    eventually("it is on NATS", || {
        !agent.clients.lock().unwrap().is_empty()
    })
    .await;
    agent.stays("nobody reported that nothing is left").await;
    let client = agent.clients.lock().unwrap()[0].clone();
    client.flush().await.unwrap();
    world.consumer().await;
    agent.left().await;
    assert_eq!(world.left().await, (0, 0));
}

/// Only the consumer's own word counts.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_only_a_consumer_that_reports_its_zeros_has_nothing_left() {
    let world = World::new().await;
    let info = |stream: &str| {
        format!(
            "$JS.API.CONSUMER.INFO.{stream}.{}",
            stream::node_consumer(NODE)
        )
    };
    assert!(!nothing_waits(&world.hub, &info(&stream::orders(PREFIX))).await);
    world.consumer().await;
    assert!(nothing_waits(&world.hub, &info(&stream::orders(PREFIX))).await);
    assert!(!nothing_waits(&world.hub, &info("NO_STREAM")).await);
    assert!(!nothing_waits(&world.hub, "nobody.answers").await);
    world.send("op.one.0").await;
    assert!(!nothing_waits(&world.hub, &info(&stream::orders(PREFIX))).await);
}

/// No parameter of an order reaches the log while the agent leaves NATS. On one thread, so that the log has all of it.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_no_parameter_reaches_the_log() {
    let (log, _logging) = logs();
    let world = World::new().await;
    world.send("op.secret.0").await;
    world.agent(&Platform::new(1000)).left().await;
    let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(logged.contains("the agent left NATS"));
    assert!(!logged.contains(SECRET));
}

/// A node that may ask for its certificate.
struct Node {
    http: Http,
    state: tempfile::TempDir,
    seed: zeroize::Zeroizing<String>,
    fleet: Arc<Fleet>,
}

impl Node {
    async fn new(fleet: &Arc<Fleet>, buses: &[&Server]) -> Self {
        let key = NodeKey::generate().unwrap();
        Self {
            http: Http::start(fleet, key.public(), buses).await,
            state: tempfile::tempdir().unwrap(),
            seed: key.seed(),
            fleet: Arc::clone(fleet),
        }
    }

    fn bus(&self, hub: HubOrigin) -> Bus {
        Bus::start(Settings {
            hub,
            address: None,
            node: NODE.into(),
            key: NodeKey::from_seed(&self.seed).unwrap(),
            hub_key: HubKey::new(Some(public(&self.fleet.hub_key))),
            state: self.state.path().to_owned(),
            pace: Pace {
                patience: Duration::from_millis(300),
                first_pause: Duration::from_millis(50),
                longest_pause: Duration::from_millis(200),
                tick: Duration::from_millis(100),
            },
        })
        .unwrap()
    }
}

fn order(origin: &str) -> Value {
    json!({"hub_url": origin})
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bus_comes_first_and_without_it_the_agent_works_over_nats_and_moves_later() {
    let fleet = Fleet::new();
    let server = fleet.any_bus("one").await;
    let node = Node::new(&fleet, &[&server]).await;
    let origin = HubOrigin::read(Some(&node.http.url));
    let bus = node.bus(origin.clone());

    // The bus is up, as its Hub left it, and the Hub is away. NATS works.
    fleet.hub(&server).await.close().await;
    let began = start(Some(&bus), async { Ok::<_, ()>("nats") }).await;
    assert!(matches!(began, Ok(Start::Nats("nats"))), "{began:?}");
    // Without NATS the agent waits for the Hub on the bus, and does not end.
    let began = start(Some(&bus), async { Err::<(), _>("down") }).await;
    assert!(matches!(began, Ok(Start::Bus(_))), "{began:?}");

    // The Hub comes, and NATS is not even asked.
    let _hub = fleet.hub(&server).await;
    tokio::time::timeout(SOON, reached(&bus)).await.unwrap();
    let asked = AtomicUsize::new(0);
    let nats = async {
        asked.fetch_add(1, Ordering::SeqCst);
        Err::<(), _>("down")
    };
    let began = start(Some(&bus), nats).await;
    assert!(matches!(began, Ok(Start::Bus(_))), "{began:?}");
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn neither_way_is_an_error_and_a_node_that_may_not_ask_loses_no_time() {
    let fleet = Fleet::new();
    let node = Node::new(&fleet, &[]).await;
    let down = || async { Err::<(), _>("down") };
    let bus = node.bus(HubOrigin::read(Some("http://127.0.0.1:1")));
    let since = tokio::time::Instant::now();
    assert_eq!(start(Some(&bus), down()).await.unwrap_err(), "down");
    assert!(since.elapsed() >= BUS_FIRST, "it waited for the bus");

    // A node that was told no origin, or a wrong one, and one that has yet to move to its identity.
    let untold = node.bus(HubOrigin::read(None));
    let wrong = node.bus(HubOrigin::read(Some("https://user:synthetic@hub")));
    for bus in [Some(&untold), Some(&wrong), None] {
        let since = tokio::time::Instant::now();
        let began = start(bus, async { Ok::<_, ()>(()) }).await;
        assert!(matches!(began, Ok(Start::Nats(()))));
        assert!(since.elapsed() < BUS_FIRST / 2);
    }
}

/// An old install learns the origin, on a port of its own, from an order, and is on the bus without a restart. A rejected origin
/// changes nothing, and another good one takes the place of the first.
#[tokio::test(flavor = "multi_thread")]
async fn an_origin_that_an_order_brings_takes_the_running_agent_to_the_bus() {
    let fleet = Fleet::new();
    let (one, two) = (fleet.any_bus("one").await, fleet.any_bus("two").await);
    let _hub = fleet.hub(&one).await;
    let node = Node::new(&fleet, &[&one]).await;
    let origin = HubOrigin::read(None);
    let bus = node.bus(origin.clone());
    sleep(Duration::from_millis(300)).await;
    assert_eq!(node.http.desk.asked(), 0, "it guesses nothing");

    let saved = Mutex::new(Vec::new());
    let save = |url: &str| {
        saved.lock().unwrap().push(url.to_owned());
        Ok(())
    };
    for bad in [order("https://user:synthetic@hub/"), json!({"hub_url": 7})] {
        let refused = origin.keep_ordered(&bad, save).unwrap_err();
        assert_eq!(refused.code(), "hub_url.invalid");
        assert!(!refused.to_string().contains("synthetic"));
    }
    let failed = origin.keep_ordered(&order(&node.http.url), |_| {
        Err(orbit_proto::ActionError::coded(
            "hub_url.save_failed",
            "full",
        ))
    });
    assert_eq!(failed.unwrap_err().code(), "hub_url.save_failed");
    origin.keep_ordered(&json!({"roles": []}), save).unwrap();
    assert_eq!((origin.get(), saved.lock().unwrap().len()), (None, 0));
    assert_eq!(node.http.desk.asked(), 0);

    origin.keep_ordered(&order(&node.http.url), save).unwrap();
    let client = tokio::time::timeout(SOON, reached(&bus)).await.unwrap();
    assert_eq!(origin.get().as_ref(), Some(&node.http.url));
    // The same one again is no change.
    origin.keep_ordered(&order(&node.http.url), save).unwrap();
    assert_eq!(saved.lock().unwrap().join(" "), node.http.url);

    // The Hub went elsewhere, and the running agent asks there.
    let next = Http::start(
        &fleet,
        NodeKey::from_seed(&node.seed).unwrap().public(),
        &[&two],
    )
    .await;
    let _second = fleet.hub(&two).await;
    origin.keep_ordered(&order(&next.url), save).unwrap();
    eventually("the node goes to the other bus", || {
        let status = client.status();
        let on = status.borrow().connected.clone();
        on.is_some_and(|on| on.bus_id == "two")
    })
    .await;
    assert!(next.desk.certified() >= 1);
    assert_eq!(
        endpoint(&two).to_string(),
        next.desk.endpoints.lock().unwrap()[0]
    );
}

/// Whoever holds a part of the line goes along, and sees one more connection.
#[tokio::test(flavor = "multi_thread")]
async fn everything_on_the_line_goes_along_when_the_way_changes() {
    let fleet = Fleet::new();
    let server = fleet.any_bus("one").await;
    let hub = fleet.hub(&server).await;
    let _asks = hub
        .serve_calls(&fleet::from_nodes("echo"), async |request| {
            Ok(request.payload)
        })
        .await
        .unwrap();
    let node = fleet.node(&server).await;
    // A way that is not connected stands for NATS.
    let options = async_nats::ConnectOptions::new().retry_on_initial_connect();
    let client = options.connect("nats://127.0.0.1:9").await.unwrap();
    let (state, connection) = watch::channel((7, true));
    let line = Line::new(Way::nats(
        Uplink::over_nats(client, PREFIX, NODE),
        connection,
    ));
    let (uplink, mut follower, mut reach) = (line.uplink(), line.connection(), line.reach());
    assert!(!uplink.is_bus() && uplink.nats().is_some() && !line.on_bus());
    assert_eq!(*follower.borrow_and_update(), (7, true));
    state.send_replace((8, false));
    follower.wait_for(|(_, online)| !online).await.unwrap();
    let before = follower.borrow_and_update().0;
    assert!(before > 7);
    let left = tokio::spawn({
        let uplink = uplink.clone();
        async move { uplink.left_nats().await }
    });
    let pinned = uplink.now();

    let heard = Arc::new(Mutex::new(Vec::new()));
    let told = Arc::clone(&heard);
    let bus = Way::bus(&node, NODE, move |on| told.lock().unwrap().push(on));
    bus.reach.clone().wait_for(|(_, on)| *on).await.unwrap();
    line.go(bus);
    for part in [&mut follower, &mut reach] {
        let moved = tokio::time::timeout(SOON, part.wait_for(|(_, online)| *online));
        assert!(moved.await.unwrap().unwrap().0 > before);
    }
    tokio::time::timeout(SOON, left).await.unwrap().unwrap();
    assert!(uplink.is_bus() && uplink.nats().is_none() && line.on_bus());
    assert_eq!(uplink.ask("echo", "hi", SOON).await.unwrap(), "hi");
    assert!(!pinned.is_bus(), "what began on NATS ends there");
    assert_eq!(*heard.lock().unwrap(), [true]);

    // What the way from before says counts no more.
    let now = *follower.borrow_and_update();
    state.send_replace((9, true));
    state.send_replace((10, false));
    sleep(Duration::from_millis(100)).await;
    assert_eq!(*follower.borrow_and_update(), now);
}

//! The Linux agent's own parts on a real NATS server and a real message bus. The tests named `live_nats_` need the server.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;

use async_nats::jetstream::{self, consumer, kv, stream as js_stream};
use futures::StreamExt as _;
use orbit_agent::lane::HubKey;
use orbit_agent_tools::agent_install::health_path;
use orbit_bus::Bus as Server;
use orbit_bus_client::client::Serving;
use orbit_bus_client::proto::{Refusal, fleet, order};
use orbit_proto::egress::Snapshot;
use orbit_proto::seal::SealKey;
use orbit_proto::state::NodeState;
use orbit_proto::{ActionResult, Order, Receipt, action, ask, stream};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use super::*;
use crate::executor::terminal::tests::Machine;
use crate::hub_switch::Side;
use crate::journal::Journal;
use crate::observer;
use crate::test_bus::{Fleet, Http, NODE, SOON, eventually, now, public};
use crate::test_nats::Nats;

const PREFIX: &str = "orbit";

type Answer = Result<Vec<u8>, Refusal>;

/// The Hub at both ends, and the node's disk.
struct World {
    nats: Nats,
    js: jetstream::Context,
    fleet: Arc<Fleet>,
    _server: Server,
    hub: Client,
    http: Http,
    dir: tempfile::TempDir,
    config: Config,
    seal: Arc<SealKey>,
    hub_key: HubKey,
}

/// One run of the agent, as far as its ways to the Hub go.
struct Agent {
    ways: Arc<Ways>,
    bus: Bus,
    changed: Arc<Notify>,
}

impl World {
    async fn new() -> Self {
        let nats = Nats::start().await;
        let js = jetstream::new(async_nats::connect(&nats.url).await.unwrap());
        for bucket in [
            orbit_proto::kv::presence_bucket(PREFIX),
            orbit_proto::kv::node_state_bucket(PREFIX),
        ] {
            let config = kv::Config {
                bucket,
                ..Default::default()
            };
            js.create_key_value(config).await.unwrap();
        }
        queues(&js).await;
        let fleet = Fleet::new();
        let server = fleet.any_bus("one").await;
        let hub = fleet.hub(&server).await;
        let key = NodeKey::generate().unwrap();
        let http = Http::start(&fleet, key.public(), &[&server]).await;
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("nats.nkey");
        std::fs::write(&seed, &*key.seed()).unwrap();
        std::fs::set_permissions(&seed, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let (url, seed) = (nats.url.clone(), seed.display().to_string());
        let mut config = Config::from_env_with(move |name| match name {
            "ORBIT_NODE" => Some("n1".into()),
            "ORBIT_NODE_ID" => Some(NODE.into()),
            "ORBIT_NATS_URL" => Some(url.clone()),
            "ORBIT_NATS_CREDENTIALS" => Some(seed.clone()),
            "ORBIT_NAME_PREFIX" => Some("orbit-ways-test".into()),
            _ => None,
        })
        .unwrap();
        config.roles.state = dir.path().join("state").display().to_string();
        std::fs::create_dir_all(config.roles.role_marks()).unwrap();
        let hub_key = HubKey::new(Some(public(&fleet.hub_key)));
        Self {
            nats,
            js,
            fleet,
            _server: server,
            hub,
            http,
            dir,
            config,
            seal: Arc::new(SealKey::generate()),
            hub_key,
        }
    }

    /// The agent of a process that starts on `line`. Its bus is there as soon as it was told the Hub's origin.
    fn agent(&self, bus: Bus, line: Line, terminal: TerminalLink, broker: &Broker) -> Agent {
        let changed = Arc::new(Notify::new());
        let mut ctx = executor::tests::ctx();
        ctx.node = NODE.into();
        ctx.roles = self.config.roles.clone();
        ctx.broker = broker.clone();
        ctx.hub_key = self.hub_key.clone();
        ctx.hub_origin = self.config.hub_origin.clone();
        ctx.terminal = Arc::clone(&terminal.terminal);
        ctx.link = Some(executor::Link::new(line.uplink()));
        ctx.logs = executor::logs::Hub::start();
        let ctx = Arc::new(ctx);
        let journal = Journal::open(&self.dir.path().join("journal")).unwrap();
        let running = executor::bus::Running::default();
        let relay = orbit_agent::conn_relay::Relay::new(
            observer::conn::Guests(ctx.roles.clone()),
            executor::roles::instances::WORKSPACE,
        );
        let calls = Calls(
            Arc::clone(&ctx),
            running.clone(),
            journal.clone(),
            Arc::new(relay.unwrap()),
        );
        let ways = Ways {
            config: self.config.clone(),
            broker: broker.clone(),
            leaving: watch::Sender::new(line.on_bus()),
            terminal,
            bus: executor::bus::Bus {
                uplink: line.uplink(),
                prefix: PREFIX.into(),
                node: NODE.into(),
                journal,
                changed: Arc::clone(&changed),
                running,
                seal: Arc::clone(&self.seal),
            },
            line,
            ctx,
            calls: Arc::new(calls),
        };
        Agent {
            ways: Arc::new(ways),
            bus,
            changed,
        }
    }

    /// The Hub answers `what` over the bus.
    async fn answers(
        &self,
        what: &str,
        answer: impl Fn(&[u8]) -> Answer + Send + Sync + 'static,
    ) -> Serving {
        let subject = fleet::to_hub(what, NODE);
        let serving = self.hub.serve_calls(&subject, move |request| {
            let answer = answer(&request.payload).map(Into::into);
            async move { answer }
        });
        serving.await.unwrap()
    }

    async fn queue(&self, id: &str) {
        queue(&self.js, &self.seal, id).await;
    }

    /// Sends a ping over the bus, again while the node does not serve there yet.
    async fn over_the_bus(&self, id: &str) -> ActionResult {
        let order = order::Order {
            order_id: id.into(),
            kind: action::PING.into(),
            node: NODE.into(),
            expires_at: now() + 600,
            params: b"{}".to_vec(),
        };
        let signed = order.sign(&self.fleet.hub_key).unwrap();
        let subject = fleet::to_node(NODE, fleet::ORDER);
        let answer = async {
            loop {
                match self.hub.call(&subject, signed.clone().into(), SOON).await {
                    Ok(answer) => return serde_json::from_slice(&answer).unwrap(),
                    Err(_) => sleep(Duration::from_millis(20)).await,
                }
            }
        };
        timeout(SOON, answer).await.unwrap()
    }

    async fn receipts(&self) -> Vec<String> {
        receipts(&self.js).await
    }

    fn told(&self) -> Value {
        json!({"hub_url": self.http.url})
    }
}

async fn queues(js: &jetstream::Context) {
    for (name, subject) in [
        (stream::orders(PREFIX), subject::orders_all(PREFIX)),
        (stream::receipts(PREFIX), subject::receipts_all(PREFIX)),
    ] {
        let config = js_stream::Config {
            name,
            subjects: vec![subject],
            retention: js_stream::RetentionPolicy::WorkQueue,
            ..Default::default()
        };
        js.create_stream(config).await.unwrap();
    }
}

async fn queue(js: &jetstream::Context, seal: &SealKey, id: &str) {
    let orders = js.get_stream(stream::orders(PREFIX)).await.unwrap();
    let name = stream::node_consumer(NODE);
    let config = consumer::pull::Config {
        durable_name: Some(name.clone()),
        filter_subject: subject::orders(PREFIX, NODE),
        ack_policy: consumer::AckPolicy::Explicit,
        ack_wait: crate::orders::ACK_WAIT,
        ..Default::default()
    };
    orders.get_or_create_consumer(&name, config).await.unwrap();
    let expires = chrono::Utc::now() + chrono::TimeDelta::minutes(5);
    let (kind, to) = (action::PING.into(), seal.public());
    let order = Order::sealed(id.into(), kind, NODE, &json!({}), expires, &to).unwrap();
    let body = serde_json::to_vec(&order).unwrap();
    let sent = js.publish(subject::orders(PREFIX, NODE), body.into());
    sent.await.unwrap().await.unwrap();
}

async fn receipts(js: &jetstream::Context) -> Vec<String> {
    let mut stored = js.get_stream(stream::receipts(PREFIX)).await.unwrap();
    let last = stored.info().await.unwrap().state.last_sequence;
    let mut orders = Vec::new();
    for at in 1..=last {
        let message = stored.get_raw_message(at).await.unwrap();
        let receipt: Receipt = serde_json::from_slice(&message.payload).unwrap();
        assert!(receipt.result.ok, "{receipt:?}");
        orders.push(receipt.order);
    }
    orders
}

fn closed(client: &async_nats::Client) -> bool {
    client
        .flush()
        .now_or_never()
        .is_some_and(|sent| sent.is_err())
}

/// An old install works over NATS and knows no origin. An order brings that, on a port of its own, and the running agent moves with
/// everything it has: orders, calls, its state, the Terminal. Then nothing is left on NATS, and only the bus proves its health.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_installed_agent_learns_the_origin_and_moves_to_the_bus_while_it_runs() {
    let world = World::new().await;
    let broker = Broker::new(&world.nats.url);
    let terminal = TerminalLink::new(Machine::new().terminal());
    let bus = start_bus(&world.config, &world.hub_key).unwrap();
    let (connection, connected) = watch::channel((0, false));
    let nats = crate::connect_nats(
        &world.config,
        &world.nats.url,
        connection,
        terminal.clone(),
        SOON,
    );
    let began = transport::start(Some(&bus), nats).await.unwrap();
    let transport::Start::Nats(client) = began else {
        panic!("without an origin NATS stays active");
    };
    let uplink = Uplink::over_nats(client.clone(), PREFIX, NODE);
    let agent = world.agent(
        bus,
        Line::new(Way::nats(uplink, connected)),
        terminal.clone(),
        &broker,
    );
    let ways = Arc::clone(&agent.ways);

    let facts = observer::Facts::read(
        NODE,
        chrono::Utc::now(),
        &world.config.roles,
        world.seal.public(),
        crate::ai_forwarder::DirectReady::new(Arc::default()),
        world.hub_key.clone(),
        world.config.hub_origin.clone(),
    );
    let presence = orbit_proto::kv::presence_subject(PREFIX, NODE);
    let heartbeats = tokio::spawn(observer::run(
        jetstream::new(client.clone()),
        presence.clone(),
        facts.clone(),
        ways.line.uplink(),
    ));
    let mut puts = async_nats::connect(&world.nats.url)
        .await
        .unwrap()
        .subscribe(orbit_proto::kv::node_state_subject(PREFIX, NODE))
        .await
        .unwrap();
    let states = tokio::spawn(observer::state::run(
        ways.line.uplink(),
        Default::default(),
        world.config.roles.clone(),
        NODE.into(),
        observer::state::SessionKey::new().unwrap(),
        Arc::clone(&agent.changed),
        ways.bus.running.clone(),
        Arc::default(),
        Arc::clone(&terminal.terminal),
        observer::state::Broker::new(
            broker.clone(),
            crate::hub_switch::Store::in_state_dir(&world.config.roles.state),
        ),
        facts,
        ways.line.reach(),
    ));
    let first = (client.clone(), world.nats.url.clone());
    let serving = Arc::clone(&ways);
    let on_nats = tokio::spawn(async move { serving.serve_nats(Some(first)).await });
    let (moving, served) = (Arc::clone(&ways), Arc::new(Mutex::new(None)));
    let (bus, held) = (agent.bus, Arc::clone(&served));
    let moves = tokio::spawn(async move {
        *held.lock().unwrap() = Some(moving.move_to_bus(&bus).await);
        bus
    });

    world.queue("op.before.0").await;
    let put = timeout(SOON, puts.next()).await.unwrap().unwrap();
    let before: NodeState = serde_json::from_slice(&put.payload).unwrap();
    assert!(before.broker.as_ref().unwrap().state.is_some());
    assert_eq!(before.agent.as_ref().unwrap().hub_url, None);
    let health = health_path(Path::new(&world.config.roles.state));
    eventually("a stored report proves the health", || health.exists()).await;
    let off = orbit_proto::remote_control::RemoteControlTerminalOrder::disabled();
    terminal.terminal.apply(off).await;
    assert!(terminal.terminal.report().digest.is_some());
    while world.receipts().await != ["op.before.0"] {
        sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(world.http.desk.asked(), 0);
    assert!(!on_nats.is_finished() && !ways.line.on_bus());

    // The Hub refuses what the node says over the bus at first.
    let reports: Arc<Mutex<Vec<NodeState>>> = Arc::default();
    let (takes, refused) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let (taken, take, no) = (
        Arc::clone(&reports),
        Arc::clone(&takes),
        Arc::clone(&refused),
    );
    let _state = world
        .answers(ask::STATE, move |report| {
            if !take.load(Ordering::SeqCst) {
                no.fetch_add(1, Ordering::SeqCst);
                return Err(Refusal::new("hub.not_ready", "synthetic"));
            }
            taken
                .lock()
                .unwrap()
                .push(serde_json::from_slice(report).unwrap());
            Ok(b"null".to_vec())
        })
        .await;
    let origin = &ways.ctx.hub_origin;
    origin.keep_ordered(&world.told(), |_| Ok(())).unwrap();
    let bus = timeout(SOON, moves).await.unwrap().unwrap();
    assert!(ways.line.on_bus());
    timeout(SOON, heartbeats).await.unwrap().unwrap();
    timeout(SOON, on_nats).await.unwrap().unwrap().unwrap();
    assert!(closed(&client), "the agent left NATS");
    assert_eq!(broker.state(), None);
    assert_eq!(
        terminal.terminal.report().digest,
        None,
        "it takes a new order"
    );

    // No report of it counts, so nothing proves its health now.
    eventually("the Hub refuses a report", || {
        refused.load(Ordering::SeqCst) > 0
    })
    .await;
    std::fs::remove_file(&health).unwrap();
    let again = refused.load(Ordering::SeqCst);
    agent.changed.notify_one();
    eventually("and the next", || refused.load(Ordering::SeqCst) > again).await;
    assert!(!health.exists());
    takes.store(true, Ordering::SeqCst);
    agent.changed.notify_one();
    eventually("a taken report proves the health", || health.exists()).await;
    let report = reports.lock().unwrap().last().unwrap().clone();
    assert_eq!(report.boot_id, before.boot_id, "one sequence for both ways");
    assert!(report.seq > before.seq);
    assert_eq!(report.broker, None);
    let kept = report.agent.unwrap().hub_url;
    assert_eq!(kept.as_ref(), Some(&world.http.url));

    // NATS may go for good. Orders and calls come over the bus.
    drop(world.nats);
    let subject = fleet::to_node(NODE, fleet::RPC);
    let signed = order::Order {
        order_id: "op.after.0".into(),
        kind: action::PING.into(),
        node: NODE.into(),
        expires_at: now() + 600,
        params: b"{}".to_vec(),
    };
    let signed = signed.sign(&world.fleet.hub_key).unwrap();
    let to = fleet::to_node(NODE, fleet::ORDER);
    let answer = world.hub.call(&to, signed.into(), SOON).await.unwrap();
    assert!(serde_json::from_slice::<ActionResult>(&answer).unwrap().ok);
    let call = json!({"call": "order.outcome", "params": {"id": "op.before.0", "wait_seconds": 0}});
    let call = serde_json::to_vec(&call).unwrap();
    assert!(world.hub.call(&subject, call.into(), SOON).await.is_ok());

    // Nobody serves the node once its agent ends.
    drop(served.lock().unwrap().take());
    eventually("it serves nothing", || {
        let to = to.clone();
        let asked = world
            .hub
            .call(&to, Default::default(), Duration::from_millis(200));
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(asked))
            .is_err_and(|error| error.code() == Some("bus.no_service"))
    })
    .await;
    states.abort();
    drop(bus);
}

fn on_the_bus(world: &World, client: &Client, terminal: &TerminalLink, broker: &Broker) -> Agent {
    let bus = start_bus(&world.config, &world.hub_key).unwrap();
    let line = Line::new(terminal.bus(client, NODE));
    world.agent(bus, line, terminal.clone(), broker)
}

fn serves(ways: &Arc<Ways>) -> JoinHandle<anyhow::Result<()>> {
    let ways = Arc::clone(ways);
    tokio::spawn(async move { ways.serve_nats(None).await })
}

/// An agent that starts on the bus while NATS is down works there. The orders in JetStream wait, and end once, when NATS is back.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_agent_that_starts_on_the_bus_needs_no_nats_and_drains_it_later() {
    let world = World::new().await;
    world.queue("op.left.0").await;
    let origin = &world.config.hub_origin;
    origin.keep_ordered(&world.told(), |_| Ok(())).unwrap();
    let bus = start_bus(&world.config, &world.hub_key).unwrap();
    let down = async { Err::<async_nats::Client, _>(anyhow!("NATS is down")) };
    let began = transport::start(Some(&bus), down).await.unwrap();
    let transport::Start::Bus(client) = began else {
        panic!("it starts on the bus");
    };
    let broker = Broker::new("nats://127.0.0.1:1");
    let terminal = TerminalLink::new(Machine::new().terminal());
    let agent = on_the_bus(&world, &client, &terminal, &broker);
    let on_nats = serves(&agent.ways);
    let (_, _served) = timeout(SOON, agent.ways.move_to_bus(&bus)).await.unwrap();
    assert!(world.over_the_bus("op.new.0").await.ok);
    sleep(Duration::from_millis(500)).await;
    assert!(!on_nats.is_finished(), "what may be left there waits");
    assert_eq!(broker.state(), None);

    // A hub switch names the broker that answers.
    broker.put(Side::Destination, &world.nats.url);
    timeout(SOON, on_nats).await.unwrap().unwrap().unwrap();
    assert_eq!(world.receipts().await, ["op.left.0"]);
    assert_eq!(broker.state(), None);
}

/// The broker of a staged switch is gone before the orders there ended, and the switch rolls back. An agent on NATS starts again
/// for that. One on the bus goes on, and only its NATS connection goes to the prior broker.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_rolled_back_broker_takes_a_draining_agent_back_without_a_restart() {
    let world = World::new().await;
    let origin = &world.config.hub_origin;
    origin.keep_ordered(&world.told(), |_| Ok(())).unwrap();
    let moved = Nats::start().await;
    let hub = async_nats::connect(&moved.url).await.unwrap();
    let js = jetstream::new(hub);
    queues(&js).await;
    queue(&js, &world.seal, "op.moved.0").await;
    world.queue("op.prior.0").await;
    // A former process took it, so this agent cannot leave before the acknowledgement wait is over.
    let former = async_nats::connect(&moved.url).await.unwrap();
    let mut pull = orbit_proto::jetstream::DirectPull::new(
        jetstream::new(former),
        &stream::orders(PREFIX),
        &stream::node_consumer(NODE),
    );
    let _taken = orbit_proto::jetstream::PullSource::pull_one(&mut pull).await;

    let client = {
        let bus = start_bus(&world.config, &world.hub_key).unwrap();
        timeout(SOON, transport::reached(&bus)).await.unwrap()
    };
    let broker = Broker::new(&moved.url);
    let terminal = TerminalLink::new(Machine::new().terminal());
    let agent = on_the_bus(&world, &client, &terminal, &broker);
    let on_nats = serves(&agent.ways);
    eventually("it is on the moved broker", || {
        broker.state() == Some(async_nats::connection::State::Connected)
    })
    .await;
    drop(moved);
    eventually("that is gone", || {
        broker.state() == Some(async_nats::connection::State::Disconnected)
    })
    .await;

    let rolled = Arc::new(AtomicUsize::new(0));
    let (watched, back, prior) = (Arc::clone(&rolled), broker.clone(), world.nats.url.clone());
    let uplink = agent.ways.line.uplink();
    let watching = tokio::spawn({
        let broker = broker.clone();
        async move {
            let watch = || async {
                if watched.fetch_add(1, Ordering::SeqCst) > 0 {
                    std::future::pending::<()>().await;
                }
                back.put(Side::Prior, &prior);
                Err(anyhow!("the hub switch rolled back"))
            };
            watch_switch(watch, &broker, &uplink).await
        }
    });
    timeout(SOON, on_nats).await.unwrap().unwrap().unwrap();
    assert_eq!(world.receipts().await, ["op.prior.0"]);
    assert!(!watching.is_finished(), "a healthy agent is not restarted");
    assert_eq!(
        rolled.load(Ordering::SeqCst),
        2,
        "the next switch is watched too"
    );
    watching.abort();

    // On NATS the same rollback ends the agent.
    let nats = async_nats::connect(&world.nats.url).await.unwrap();
    let uplink = Uplink::over_nats(nats, PREFIX, NODE);
    let watch = || async { Err(anyhow!("the hub switch rolled back")) };
    let ended = watch_switch(watch, &broker, &uplink).await.unwrap_err();
    assert!(format!("{ended:#}").contains("rolled back"));
}

/// Whoever follows the Hub hears over the bus once the agent is there, with NATS gone.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_the_settings_an_agent_follows_come_over_the_bus_once_it_is_there() {
    let world = World::new().await;
    let nats = async_nats::connect(&world.nats.url).await.unwrap();
    let uplink = Uplink::over_nats(nats, PREFIX, NODE);
    let (_connection, connected) = watch::channel((1, true));
    let line = Line::new(Way::nats(uplink, connected));
    let policies = PathBuf::from(world.dir.path());
    let revision = Arc::new(Mutex::new(1));
    let says = Arc::clone(&revision);
    let _egress = world
        .answers(ask::EGRESS, move |_| {
            let policy = Snapshot {
                revision: *says.lock().unwrap(),
                origin: None,
                instances: Default::default(),
            };
            Ok(policy.encode(4096).unwrap().0.into())
        })
        .await;
    let egress = crate::egress_policy::follow(line.uplink(), line.connection(), policies.clone());
    let egress = tokio::spawn(egress);

    let public = world.seal.public();
    let snapshots = Arc::new(AtomicUsize::new(0));
    let asked = Arc::clone(&snapshots);
    let _apps = world
        .answers(ask::WEBSOCKET_APPS, move |_| {
            asked.fetch_add(1, Ordering::SeqCst);
            let page = json!({"epoch": "e", "revision": 1, "apps": [], "next": null});
            let page = serde_json::to_vec(&page).unwrap();
            Ok(orbit_proto::seal::seal(&public, &page).unwrap().into())
        })
        .await;
    let (_enable, enabled) = watch::channel(true);
    let (ready, _readiness) = watch::channel(false);
    let apps = tokio::spawn(observer::websocket_apps::run(
        world.config.clone(),
        Broker::new(&world.nats.url),
        line.uplink(),
        line.connection(),
        Arc::clone(&world.seal),
        enabled,
        ready,
    ));
    sleep(Duration::from_millis(500)).await;
    let saved = || {
        let held = std::fs::read(policies.join("egress.json")).ok()?;
        Some(Snapshot::decode(&held).ok()?.revision)
    };
    assert_eq!((saved(), snapshots.load(Ordering::SeqCst)), (None, 0));

    let node = world.fleet.node(&world._server).await;
    line.go(Way::bus(&node, NODE, |_| {}));
    drop(world.nats);
    eventually("the policy comes over the bus", || saved() == Some(1)).await;
    eventually("the apps too", || snapshots.load(Ordering::SeqCst) > 0).await;
    *revision.lock().unwrap() = 2;
    let notice = fleet::Notice::Egress.subject(NODE);
    world
        .hub
        .publish(&notice, Default::default())
        .await
        .unwrap();
    eventually("and its notices", || saved() == Some(2)).await;
    assert!(!egress.is_finished() && !apps.is_finished());
    egress.abort();
    apps.abort();
}

/// A node with its settings, which knows the Hub's origin and key, and no NATS.
fn settled(dir: &tempfile::TempDir, key: &NodeKey, origin: &str) -> Config {
    let seed = dir.path().join("nats.nkey");
    std::fs::write(&seed, &*key.seed()).unwrap();
    std::fs::set_permissions(&seed, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let (seed, origin) = (seed.display().to_string(), origin.to_owned());
    let mut config = Config::from_env_with(move |name| match name {
        "ORBIT_NODE" => Some("n1".into()),
        "ORBIT_NODE_ID" => Some(NODE.into()),
        "ORBIT_NATS_CREDENTIALS" => Some(seed.clone()),
        "ORBIT_NAME_PREFIX" => Some("orbit-ways-test".into()),
        "ORBIT_HUB_URL" => Some(origin.clone()),
        _ => None,
    })
    .unwrap();
    config.roles.state = dir.path().join("state").display().to_string();
    std::fs::create_dir_all(config.roles.role_marks()).unwrap();
    config
}

/// The agent neither asks for a certificate nor connects with the one it kept before its firewall is back, and not at all when that
/// fails. Then it starts on the bus.
#[tokio::test(flavor = "multi_thread")]
async fn the_bus_hears_nothing_of_a_node_before_its_firewall_is_restored() {
    use orbit_bus_client::client::Event;

    for kept in [false, true] {
        let fleet = Fleet::new();
        let server = fleet.any_bus("one").await;
        let hub = fleet.hub(&server).await;
        let key = NodeKey::generate().unwrap();
        let http = Http::start(&fleet, key.public(), &[&server]).await;
        let dir = tempfile::tempdir().unwrap();
        let config = Arc::new(settled(&dir, &key, &http.url));
        let pin = HubKey::new(Some(public(&fleet.hub_key)));
        if kept {
            let former = start_bus(&config, &pin).unwrap();
            let client = timeout(SOON, transport::reached(&former)).await.unwrap();
            let certificate = Path::new(&config.roles.state).join("bus/certificate.json");
            eventually("the certificate is kept", || certificate.exists()).await;
            drop(former);
            client.close().await;
        }
        let mut nodes = hub.watch_presence().await.unwrap();
        let joined = Arc::new(AtomicUsize::new(0));
        let joins = Arc::clone(&joined);
        tokio::spawn(async move {
            while let Ok(event) = nodes.next().await {
                if let Event::Item(presence) = event
                    && presence.connection_id.is_some()
                {
                    joins.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        let asked = http.desk.asked();
        let quiet = |why: &str| {
            let seen = (http.desk.asked(), joined.load(Ordering::SeqCst));
            assert_eq!(seen, (asked, 0), "kept: {kept}, {why}");
        };
        let no_nats = || async { Err::<async_nats::Client, _>(anyhow!("NATS is down")) };

        let failed = crate::reach_hub(&config, &pin, |_| Err("synthetic".into()), no_nats()).await;
        assert!(format!("{:#}", failed.unwrap_err()).contains("restore host firewall"));
        sleep(Duration::from_secs(1)).await;
        quiet("the restore failed");

        let (restored, restoring) = std::sync::mpsc::channel::<()>();
        let (own, pinned) = (Arc::clone(&config), pin.clone());
        let starts = tokio::spawn(async move {
            let blocked = move |_: &executor::roles::Settings| {
                tokio::task::block_in_place(|| restoring.recv()).map_err(|error| error.to_string())
            };
            crate::reach_hub(&own, &pinned, blocked, no_nats()).await
        });
        sleep(Duration::from_secs(1)).await;
        assert!(!starts.is_finished());
        quiet("the restore goes on");

        restored.send(()).unwrap();
        let (bus, began) = timeout(SOON, starts).await.unwrap().unwrap().unwrap();
        assert!(bus.is_some() && matches!(began, transport::Start::Bus(_)));
        eventually("the node is on the bus", || {
            joined.load(Ordering::SeqCst) > 0
        })
        .await;
    }
}

/// One of the two parts of the agent that write the health file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Writer {
    Heartbeat,
    State,
}

impl Writer {
    fn bucket(self) -> String {
        match self {
            Self::Heartbeat => orbit_proto::kv::presence_bucket(PREFIX),
            Self::State => orbit_proto::kv::node_state_bucket(PREFIX),
        }
    }

    fn subject(self) -> String {
        match self {
            Self::Heartbeat => orbit_proto::kv::presence_subject(PREFIX, NODE),
            Self::State => orbit_proto::kv::node_state_subject(PREFIX, NODE),
        }
    }

    /// Starts it alone, as a new agent does, over the connection `client` to NATS.
    fn start(self, world: &World, client: &async_nats::Client) -> AbortOnDropHandle<()> {
        let uplink = Uplink::over_nats(client.clone(), PREFIX, NODE);
        let facts = observer::Facts::read(
            NODE,
            chrono::Utc::now(),
            &world.config.roles,
            world.seal.public(),
            crate::ai_forwarder::DirectReady::new(Arc::default()),
            world.hub_key.clone(),
            world.config.hub_origin.clone(),
        );
        AbortOnDropHandle::new(match self {
            Self::Heartbeat => tokio::spawn(observer::run(
                jetstream::new(client.clone()),
                self.subject(),
                facts,
                uplink,
            )),
            Self::State => tokio::spawn(observer::state::run(
                uplink,
                Default::default(),
                world.config.roles.clone(),
                NODE.into(),
                observer::state::SessionKey::new().unwrap(),
                Arc::default(),
                executor::bus::Running::default(),
                Arc::default(),
                Machine::new().terminal(),
                observer::state::Broker::new(
                    Broker::new(&world.nats.url),
                    crate::hub_switch::Store::in_state_dir(&world.config.roles.state),
                ),
                facts,
                watch::channel((1, true)).1,
            )),
        })
    }
}

fn health(world: &World) -> Option<Vec<u8>> {
    std::fs::read(health_path(Path::new(&world.config.roles.state))).ok()
}

/// While the agent is on NATS only a report that the bucket stored writes the health file. One that JetStream refuses, and one to a
/// broker that is gone, neither makes the file nor makes it newer.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_report_that_nats_did_not_store_proves_no_health_whoever_sent_it() {
    async fn proves_nothing(writer: Writer) {
        let world = World::new().await;
        let path = health_path(Path::new(&world.config.roles.state));
        let client = async_nats::connect(&world.nats.url).await.unwrap();
        let confirmed = writer.start(&world, &client);
        eventually("a stored report proves it", || health(&world).is_some()).await;
        drop(confirmed);
        let proven = health(&world);

        // The bucket is there and takes no value of this size.
        world.js.delete_key_value(writer.bucket()).await.unwrap();
        let config = kv::Config {
            bucket: writer.bucket(),
            max_value_size: 1,
            ..Default::default()
        };
        world.js.create_key_value(config).await.unwrap();
        let hub = async_nats::connect(&world.nats.url).await.unwrap();
        let mut reports = hub.subscribe(writer.subject()).await.unwrap();
        hub.flush().await.unwrap();
        let refused = writer.start(&world, &client);
        timeout(SOON, reports.next()).await.unwrap().unwrap();
        sleep(Duration::from_secs(1)).await;
        assert_eq!(
            health(&world),
            proven,
            "{writer:?}: a refusal made it newer"
        );
        std::fs::remove_file(&path).unwrap();
        timeout(SOON, reports.next()).await.unwrap().unwrap();
        sleep(Duration::from_secs(1)).await;
        assert_eq!(health(&world), None, "{writer:?}: a refusal made it");
        drop(refused);

        // The broker takes every report again, and goes away.
        world.js.delete_key_value(writer.bucket()).await.unwrap();
        let config = kv::Config {
            bucket: writer.bucket(),
            ..Default::default()
        };
        world.js.create_key_value(config).await.unwrap();
        let World { nats, .. } = &world;
        nats.stop();
        eventually("the broker is gone", || {
            client.connection_state() == async_nats::connection::State::Disconnected
        })
        .await;
        for before in [None, proven] {
            if let Some(before) = &before {
                std::fs::write(&path, before).unwrap();
            }
            let unheard = writer.start(&world, &client);
            sleep(Duration::from_secs(7)).await;
            assert_eq!(health(&world), before, "{writer:?}: nobody heard it");
            drop(unheard);
        }
    }
    tokio::join!(
        proves_nothing(Writer::Heartbeat),
        proves_nothing(Writer::State)
    );
}

/// The node as the swap of an update sees it: the new version is this very process, and its health is what the agent wrote. The
/// previous version runs well.
struct Updated {
    plan: orbit_agent_tools::agent_install::swap::Plan,
    restarts: u32,
    /// The swap's clock. It waits for nobody.
    now: std::time::Instant,
}

const NEXT: &str = "v2";
const PREVIOUS: &str = "v1";

impl Updated {
    fn new(world: &World) -> Self {
        let root = world.dir.path().join("agent");
        for version in [PREVIOUS, NEXT] {
            let binary = orbit_agent_tools::agent_install::runtime::agent(&root, version);
            std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
            std::fs::write(&binary, version).unwrap();
            let runs = std::os::unix::fs::PermissionsExt::from_mode(0o755);
            std::fs::set_permissions(&binary, runs).unwrap();
        }
        orbit_agent_tools::agent_install::runtime::flip(&root, PREVIOUS).unwrap();
        Self {
            plan: orbit_agent_tools::agent_install::swap::Plan {
                id: uuid::Uuid::new_v4(),
                root,
                version: NEXT.into(),
                previous: PREVIOUS.into(),
                unit: "orbit-ways-test.service".into(),
                state: world.config.roles.state.clone().into(),
                target_mode: Default::default(),
                previous_mode: Default::default(),
                target_binary_sha256: None,
                previous_binary_sha256: None,
                recovery_version: None,
            },
            restarts: 0,
            now: std::time::Instant::now(),
        }
    }

    fn current(&self) -> String {
        let runs = orbit_agent_tools::agent_install::runtime::current(&self.plan.root);
        runs.unwrap().unwrap()
    }

    /// How the update ends, and how long the swap waited for the agent.
    fn ends(mut self) -> (orbit_proto::InstallOutcome, String) {
        let plan = self.plan.clone();
        let record = orbit_agent_tools::agent_install::swap::run(&plan, &mut self).unwrap();
        (record.outcome, self.current())
    }
}

impl orbit_agent_tools::agent_install::swap::Host for Updated {
    fn restart(&mut self, _: &str) -> bool {
        self.restarts += 1;
        true
    }

    fn main_pid(&mut self, _: &str) -> Option<u32> {
        Some(match self.restarts {
            0 => 1,
            1 => std::process::id(),
            _ => 2,
        })
    }

    fn active(&mut self, _: &str) -> bool {
        true
    }

    fn exe(&mut self, _: u32) -> Option<PathBuf> {
        let current = self.current();
        Some(orbit_agent_tools::agent_install::runtime::agent(
            &self.plan.root,
            &current,
        ))
    }

    fn health(&mut self) -> Option<orbit_agent_tools::agent_install::Health> {
        if self.restarts == 1 {
            return serde_json::from_slice(&std::fs::read(health_path(&self.plan.state)).ok()?)
                .ok();
        }
        Some(orbit_agent_tools::agent_install::Health {
            pid: 2,
            runtime_version: Some(PREVIOUS.into()),
            sent_at: chrono::Utc::now(),
            sha256: None,
            exe: None,
        })
    }

    fn now(&self) -> std::time::Instant {
        self.now
    }

    fn sleep(&mut self, duration: Duration) {
        self.now += duration;
    }
}

/// An updated agent that cannot reach the bus proves its health over NATS within the time that the swap gives it, by either report
/// alone. Without one that was stored the previous version comes back.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_update_is_confirmed_after_a_failed_bus_attempt_or_rolled_back() {
    use orbit_agent_tools::agent_install::swap::HEALTH_WAIT;
    use orbit_proto::InstallOutcome::{Installed, RolledBack};

    async fn updates(writer: Writer, stores: bool) {
        let mut world = World::new().await;
        world.config.roles.agent = executor::roles::AgentBinary {
            path: format!(
                "{}/{NEXT}/bin/orbit-agent",
                world.config.roles.agent_folder()
            ),
        };
        if !stores {
            world.js.delete_key_value(writer.bucket()).await.unwrap();
        }
        let origin = &world.config.hub_origin;
        let nowhere = json!({"hub_url": "http://127.0.0.1:1"});
        origin.keep_ordered(&nowhere, |_| Ok(())).unwrap();

        let started = tokio::time::Instant::now();
        let (connection, _connected) = watch::channel((0, false));
        let terminal = TerminalLink::new(Machine::new().terminal());
        let nats = crate::connect_nats(
            &world.config,
            &world.nats.url,
            connection,
            terminal,
            Duration::from_secs(10),
        );
        let began = crate::reach_hub(&world.config, &world.hub_key, |_| Ok(()), nats).await;
        let (_bus, transport::Start::Nats(client)) = began.unwrap() else {
            panic!("there is no bus");
        };
        assert!(
            started.elapsed() >= transport::BUS_FIRST,
            "it tried the bus"
        );
        let _writes = writer.start(&world, &client);
        if stores {
            eventually("it is healthy", || health(&world).is_some()).await;
            assert!(started.elapsed() < HEALTH_WAIT, "{:?}", started.elapsed());
        } else {
            sleep(HEALTH_WAIT.saturating_sub(started.elapsed())).await;
        }
        let ended = tokio::task::block_in_place(|| Updated::new(&world).ends());
        let expected = if stores {
            (Installed, NEXT)
        } else {
            (RolledBack, PREVIOUS)
        };
        assert_eq!((ended.0, ended.1.as_str()), expected, "{writer:?}");
    }
    tokio::join!(
        updates(Writer::Heartbeat, true),
        updates(Writer::State, true),
        updates(Writer::Heartbeat, false),
        updates(Writer::State, false),
    );
}

/// An agent that has yet to move to its node's identity is nobody on the bus.
#[tokio::test]
async fn an_agent_under_its_legacy_name_stays_off_the_bus() {
    let dir = tempfile::tempdir().unwrap();
    let seed = dir.path().join("nats.nkey");
    std::fs::write(&seed, &*NodeKey::generate().unwrap().seed()).unwrap();
    std::fs::set_permissions(&seed, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let config = |id: &'static str| {
        let seed = seed.display().to_string();
        let mut config = Config::from_env_with(move |name| match name {
            "ORBIT_NODE" => Some("n1".into()),
            "ORBIT_NODE_ID" => Some(id.into()),
            "ORBIT_NATS_CREDENTIALS" => Some(seed.clone()),
            "ORBIT_NAME_PREFIX" => Some("orbit-ways-test".into()),
            "ORBIT_HUB_URL" => Some("http://127.0.0.1:1".into()),
            _ => None,
        })
        .unwrap();
        config.roles.state = dir.path().display().to_string();
        config
    };
    let key = HubKey::new(Some([0; 32]));
    let named = config("");
    assert!(named.named && start_bus(&named, &key).is_none());
    // It starts again as its identity, and may then.
    let moved = config(NODE);
    let bus = start_bus(&moved, &key).unwrap();
    assert!(bus.can_ask());
    std::fs::write(&seed, "synthetic-damage").unwrap();
    assert!(start_bus(&moved, &key).is_none(), "it stays on NATS");
}

#[allow(dead_code, reason = "a compile-time check")]
fn the_ways_can_be_shared(ways: Arc<Ways>) -> impl Send + Sync {
    ways
}

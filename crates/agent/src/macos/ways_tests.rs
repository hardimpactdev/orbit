//! The whole agent of a Mac on its ways to the Hub: a real message bus and, in the tests named `live_nats_`, a real NATS server.
//!
//! The tunnel is WireGuard's own state machine on a device of the test's. Its address is an IPv6 one alone: the agent registers the
//! Conn Server of its host from its IPv4 address, and these tests must do nothing for the Mac that they run on.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use chrono::Utc;
use orbit_agent::bus::Pace;
use orbit_agent::transport::Way;
use orbit_agent_tools::agent_install::{self, Health, runtime, swap};
use orbit_bus_client::client::Serving;
use orbit_bus_client::proto::{Refusal, code, fleet, order};
use orbit_proto::state::NodeState;
use orbit_proto::{ActionResult, InstallOutcome, action, ask};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::macos::bus_tests::{Broker, on_a_host};
use crate::macos::vmpal::{self, tunnel_tests};
use crate::macos::wireguard::WireGuardManager;
use crate::macos::{AgentFacts, config, report_state, run_daemon};
use crate::test_bus::{Fleet, Http, NODE, OTHER, SOON, eventually, now, public};
use crate::test_nats::Nats as Server;

/// No server listens there.
const NOWHERE: &str = "nats://127.0.0.1:9";
/// As the agent waits for the bus before it turns to NATS, and some time to get there.
const TURNS: Duration = Duration::from_secs(40);

type States = Arc<Mutex<Vec<NodeState>>>;

/// The Hub at its end of the bus, and a Mac with its disk and tunnel.
struct World {
    fleet: Arc<Fleet>,
    /// None while the bus is away.
    server: Option<orbit_bus::Bus>,
    address: SocketAddr,
    hub: Option<Client>,
    http: Http,
    dir: tempfile::TempDir,
    state: String,
    wg: WireGuardManager,
    /// What was run to set the tunnel up, and to take it down.
    commands: Box<dyn Fn() -> Vec<String>>,
    _tunnel: Box<dyn std::any::Any>,
    seal: SealKey,
    /// How often the Mac asked for each thing over the bus.
    asks: Arc<Mutex<BTreeMap<&'static str, usize>>>,
    /// The states that the Hub took over the bus.
    states: States,
    /// Whether it takes them.
    takes: Arc<AtomicBool>,
    serving: Vec<Serving>,
    log: Arc<Mutex<Vec<u8>>>,
}

/// One run of the Mac's agent.
struct Agent {
    task: JoinHandle<anyhow::Result<()>>,
    shutdown: CancellationToken,
    socket: PathBuf,
    interface: String,
    /// How many commands had been run for the tunnel by then.
    commands: usize,
}

fn on_a_mac(test: impl AsyncFnOnce(&mut World)) {
    let runtime = on_a_host(async |dir, log| {
        let mut world = World::new(dir, log).await;
        test(&mut world).await;
    });
    // The agent scans its host for Tools on threads of their own. Nobody waits for that.
    runtime.shutdown_background();
}

impl World {
    /// The bus is away at first, and the Hub's HTTP is there.
    async fn new(dir: tempfile::TempDir, log: Arc<Mutex<Vec<u8>>>) -> Self {
        let fleet = Fleet::new();
        let server = fleet.any_bus("one").await;
        let key = NodeKey::generate().unwrap();
        let http = Http::start(&fleet, key.public(), &[&server]).await;
        let address = server.address;
        server.stop().await;
        let state = dir.path().join("state").display().to_string();
        std::fs::create_dir(&state).unwrap();
        config::write_nats_seed(&state, &key.seed()).unwrap();
        let (wg, sys, ends) = WireGuardManager::mock_for_test(&state);
        wg.import(
            "home",
            Some("Home"),
            "[Interface]\nPrivateKey = +NPQcuzZ3QCwQS9EmrPeLMNElFiWqoMU/kOXySjukKw=\nAddress = fd44::6/128\n\
             [Peer]\nPublicKey = DII9OX2SIjj1FA1UTRN2OpoLMojiAwyTZDbbM5K6FGQ=\nAllowedIPs = fd44::/64\n",
        )
        .unwrap();
        std::fs::write(Path::new(&state).join("wireguard/active"), "home").unwrap();
        let seal = credentials::seal_key(&credentials::seal_key_path(&state)).unwrap();
        Self {
            fleet,
            server: None,
            address,
            hub: None,
            http,
            dir,
            state,
            wg,
            commands: Box::new(move || sys.commands()),
            _tunnel: Box::new(ends),
            seal,
            asks: Arc::default(),
            states: Arc::default(),
            takes: Arc::new(AtomicBool::new(true)),
            serving: Vec::new(),
            log,
        }
    }

    /// The settings of an enrolled Mac.
    fn enrolled(&self, nats: Option<&str>, hub: bool) -> config::SavedConfig {
        config::SavedConfig {
            node: Some("mini".into()),
            node_id: Some(NODE.into()),
            nats_url: nats.map(str::to_owned),
            hub_url: hub.then(|| self.http.url.clone()),
            hub_public_key: Some(orbit_proto::bulk::encode_hub_key(&public(
                &self.fleet.hub_key,
            ))),
            ..Default::default()
        }
    }

    /// Starts the agent, and returns once its tunnel is up.
    async fn start(&self, saved: config::SavedConfig) -> Agent {
        config::save(&self.state, &saved).unwrap();
        // A socket's path has to be short.
        let socket = PathBuf::from(format!("/tmp/orbit-ways-{}.sock", uuid::Uuid::new_v4()));
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(run_daemon(
            self.state.clone(),
            socket.clone(),
            saved,
            Utc::now(),
            self.wg.clone(),
            true,
            shutdown.clone(),
        ));
        eventually("the tunnel is up", || self.wg.interface().is_some()).await;
        Agent {
            task,
            shutdown,
            socket,
            interface: self.wg.interface().unwrap(),
            commands: (self.commands)().len(),
        }
    }

    /// The bus and the Hub on it.
    async fn bus_comes(&mut self) {
        let server = self.fleet.bus("one", self.address).await;
        let hub = self.fleet.hub(&server).await;
        self.server = Some(server);
        self.answers(&hub).await;
        self.hub = Some(hub);
    }

    /// `hub` answers what the agent asks for by itself.
    async fn answers(&mut self, hub: &Client) {
        for what in [
            ask::MANAGED,
            ask::CONN_INVENTORY,
            ask::EGRESS,
            ask::MODEL_ACCESS,
            ask::INSTANCES,
        ] {
            let asks = Arc::clone(&self.asks);
            self.answer(hub, what, move |_| {
                *asks.lock().unwrap().entry(what).or_default() += 1;
                match what {
                    ask::CONN_INVENTORY => Ok(br#"{"instances":[]}"#.to_vec()),
                    ask::MANAGED => Ok(br#"{"tools":[],"processes":[]}"#.to_vec()),
                    _ => Err(Refusal::new("hub.not_ready", "synthetic")),
                }
            })
            .await;
        }
        let (states, takes) = (Arc::clone(&self.states), Arc::clone(&self.takes));
        self.answer(hub, ask::STATE, move |report| {
            if !takes.load(Ordering::SeqCst) {
                return Err(Refusal::new("hub.not_ready", "synthetic"));
            }
            let state = serde_json::from_slice(report).unwrap();
            states.lock().unwrap().push(state);
            Ok(b"null".to_vec())
        })
        .await;
    }

    async fn answer(
        &mut self,
        hub: &Client,
        what: &str,
        answer: impl Fn(&[u8]) -> Result<Vec<u8>, Refusal> + Send + Sync + 'static,
    ) {
        let subject = fleet::to_hub(what, NODE);
        let serving = hub.serve_calls(&subject, move |request| {
            let answer = answer(&request.payload).map(Into::into);
            async move { answer }
        });
        self.serving.push(serving.await.unwrap());
    }

    fn asked(&self, what: &str) -> usize {
        self.asks.lock().unwrap().get(what).copied().unwrap_or(0)
    }

    fn signed(&self, id: &str, kind: &str, params: &Value) -> Vec<u8> {
        let order = order::Order {
            order_id: id.into(),
            kind: kind.into(),
            node: NODE.into(),
            expires_at: now() + 600,
            params: serde_json::to_vec(params).unwrap(),
        };
        order.sign(&self.fleet.hub_key).unwrap()
    }

    /// The result of an order over the bus, sent again while the Mac does not serve it yet.
    async fn order(&self, id: &str, kind: &str, params: &Value) -> ActionResult {
        let signed = self.signed(id, kind, params);
        let subject = fleet::to_node(NODE, fleet::ORDER);
        let answer = async {
            loop {
                let hub = self.hub.as_ref().unwrap();
                match hub.call(&subject, signed.clone().into(), TURNS).await {
                    Ok(answer) => return serde_json::from_slice(&answer).unwrap(),
                    Err(_) => sleep(Duration::from_millis(50)).await,
                }
            }
        };
        timeout(TURNS, answer).await.expect("the order ends")
    }

    /// An order that somebody changed, that is for another node, that has expired or that another Hub signed does nothing.
    async fn refuses_what_the_hub_did_not_send(&self) {
        let sign = |change: fn(&mut order::Order), key: &ed25519_dalek::SigningKey| {
            let mut order = order::Order {
                order_id: "op.bad.0".into(),
                kind: action::PING.into(),
                node: NODE.into(),
                expires_at: now() + 600,
                params: b"{}".to_vec(),
            };
            change(&mut order);
            order.sign(key).unwrap()
        };
        let own = &self.fleet.hub_key;
        let mut tampered = sign(|_| {}, own);
        *tampered.last_mut().unwrap() ^= 1;
        let stranger = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
        let subject = fleet::to_node(NODE, fleet::ORDER);
        for (signed, refusal) in [
            (tampered, code::ORDER_INVALID),
            (sign(|_| {}, &stranger), code::ORDER_INVALID),
            (sign(|o| o.node = OTHER.into(), own), code::ORDER_WRONG_NODE),
            (sign(|o| o.expires_at = now(), own), code::ORDER_EXPIRED),
        ] {
            let hub = self.hub.as_ref().unwrap();
            let refused = hub.call(&subject, signed.into(), SOON).await.unwrap_err();
            assert_eq!(refused.code(), Some(refusal));
        }
        let journal = Journal::open(&crate::macos::context::journal_dir(&self.state)).unwrap();
        assert!(journal.get("op.bad.0").unwrap().is_none());
    }

    fn sealed(&self, id: &str, kind: &str, params: &Value) -> Vec<u8> {
        let expires = Utc::now() + chrono::TimeDelta::minutes(5);
        let to = self.seal.public();
        let order = orbit_proto::Order::sealed(id.into(), kind.into(), NODE, params, expires, &to);
        serde_json::to_vec(&order.unwrap()).unwrap()
    }

    fn health(&self) -> PathBuf {
        agent_install::health_path(Path::new(&self.state))
    }

    /// How often VMPal was asked to stop the VM of Instance 9, which it does once [`Self::go_on`] was called.
    fn stops(&self) -> usize {
        let runs = std::fs::read_to_string(self.dir.path().join("runs")).unwrap();
        runs.matches("stop orbit-task-9").count()
    }

    fn go_on(&self) {
        std::fs::write(self.dir.path().join("go-on"), "").unwrap();
    }

    /// The agent's process goes on with the tunnel it had from the start.
    fn assert_undisturbed(&self, agent: &Agent) {
        assert!(!agent.task.is_finished(), "the agent goes on");
        assert_eq!(self.wg.interface().as_ref(), Some(&agent.interface));
        let commands = (self.commands)();
        let down = commands
            .iter()
            .skip(agent.commands)
            .find(|command| command.contains("delete") || command.contains("remove State:"));
        assert_eq!(down, None, "nothing of the tunnel was taken down");
    }

    fn logged(&self, text: &str) -> bool {
        String::from_utf8_lossy(&self.log.lock().unwrap()).contains(text)
    }
}

impl Agent {
    /// Whether Orbit.app shows the Mac as online.
    async fn online(&self) -> bool {
        online(&self.socket).await
    }

    async fn comes_online(&self) {
        let online = async {
            while !self.online().await {
                sleep(Duration::from_millis(50)).await;
            }
        };
        timeout(TURNS, online).await.expect("the Mac comes online");
    }

    async fn ends(self) {
        self.shutdown.cancel();
        let ended = timeout(SOON, self.task).await;
        ended.expect("the agent ends").unwrap().unwrap();
        let _ = std::fs::remove_file(&self.socket);
    }
}

async fn online(socket: &Path) -> bool {
    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    stream
        .write_all(b"{\"method\":\"status\"}\n")
        .await
        .unwrap();
    let line = tokio::io::BufReader::new(stream).lines().next_line().await;
    let status: Value = serde_json::from_str(&line.unwrap().unwrap()).unwrap();
    status["data"]["online"].as_bool().unwrap()
}

/// A way to a NATS server that counts who takes it.
struct Door {
    url: String,
    open: Arc<AtomicUsize>,
    ever: Arc<AtomicUsize>,
    _accepts: AbortOnDropHandle<()>,
}

impl Door {
    async fn to(url: &str) -> Self {
        let to = url.trim_start_matches("nats://").to_owned();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("nats://{}", listener.local_addr().unwrap());
        let (open, ever) = (Arc::<AtomicUsize>::default(), Arc::<AtomicUsize>::default());
        let (now, all) = (Arc::clone(&open), Arc::clone(&ever));
        let accepts = tokio::spawn(async move {
            while let Ok((mut from, _)) = listener.accept().await {
                now.fetch_add(1, Ordering::SeqCst);
                all.fetch_add(1, Ordering::SeqCst);
                let (to, now) = (to.clone(), Arc::clone(&now));
                tokio::spawn(async move {
                    if let Ok(mut to) = tokio::net::TcpStream::connect(to).await {
                        let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
                    }
                    now.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Self {
            url,
            open,
            ever,
            _accepts: AbortOnDropHandle::new(accepts),
        }
    }

    fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    fn ever(&self) -> usize {
        self.ever.load(Ordering::SeqCst)
    }
}

/// A Mac that no NATS server was named to guesses none. Its tunnel is up while the bus is away, and it comes online there. What the Hub
/// does not take proves no health. Then the bus moves, and the agent and its tunnel stay as they are.
#[test]
fn a_mac_without_a_nats_server_waits_for_the_bus_with_its_tunnel_up_and_follows_it() {
    on_a_mac(async |mac| {
        let agent = mac.start(mac.enrolled(None, true)).await;
        eventually("it asks for its certificate", || mac.http.desk.asked() > 0).await;
        sleep(Duration::from_secs(2)).await;
        assert!(!agent.online().await);
        mac.assert_undisturbed(&agent);

        mac.takes.store(false, Ordering::SeqCst);
        mac.bus_comes().await;
        agent.comes_online().await;
        assert!(mac.order("op.ping.0", action::PING, &json!({})).await.ok);
        mac.refuses_what_the_hub_did_not_send().await;
        eventually("the Hub refuses a state", || {
            mac.logged("the Hub did not confirm the node state")
        })
        .await;
        assert!(!mac.health().exists(), "nobody took a state");
        mac.takes.store(true, Ordering::SeqCst);
        eventually("a taken state proves its health", || mac.health().exists()).await;
        let first = mac.states.lock().unwrap().last().unwrap().clone();
        assert_eq!(first.agent.unwrap().hub_url.as_ref(), Some(&mac.http.url));
        for what in [
            ask::MANAGED,
            ask::CONN_INVENTORY,
            ask::EGRESS,
            ask::MODEL_ACCESS,
        ] {
            eventually(what, || mac.asked(what) > 0).await;
        }
        mac.assert_undisturbed(&agent);

        // The Hub and its bus go elsewhere. An order that still comes over the first one says where the Hub is.
        let second = mac.fleet.any_bus("two").await;
        let hub = mac.fleet.hub(&second).await;
        mac.answers(&hub).await;
        let key = NodeKey::from_seed(
            &credentials::nats_seed(&config::nats_key_path(&mac.state)).unwrap(),
        );
        let http = Http::start(&mac.fleet, key.unwrap().public(), &[&second]).await;
        let moves = json!({"hub_url": http.url});
        let signed = mac.signed("op.moves.0", action::NODE_CONVERGE, &moves);
        let subject = fleet::to_node(NODE, fleet::ORDER);
        // Its answer may be lost with the connection that the node leaves for it. The next Hub sends the order again.
        let sent = mac.hub.as_ref().unwrap();
        let _ = sent
            .call(&subject, signed.into(), Duration::from_secs(2))
            .await;
        mac.hub = Some(hub);
        assert!(
            mac.order("op.moves.0", action::NODE_CONVERGE, &moves)
                .await
                .ok
        );
        assert!(mac.order("op.ping.1", action::PING, &json!({})).await.ok);
        agent.comes_online().await;
        let reports_there = || {
            let states = mac.states.lock().unwrap();
            let last = states.last().unwrap();
            last.agent.as_ref().unwrap().hub_url.as_ref() == Some(&http.url)
        };
        eventually("it reports to the Hub there", reports_there).await;
        let seqs: Vec<_> = mac.states.lock().unwrap().iter().map(|s| s.seq).collect();
        assert!(seqs.is_sorted_by(|one, next| one < next), "{seqs:?}");
        mac.assert_undisturbed(&agent);

        assert!(!mac.logged("async_nats"), "no NATS client was ever made");
        agent.ends().await;
    });
}

/// A Mac that has both starts while the bus is away. It works over NATS, which is away too here, and moves as soon as the bus is there,
/// with everything that follows the Hub: none waits for NATS to close.
#[test]
fn a_mac_that_cannot_reach_the_bus_turns_to_nats_and_moves_while_it_runs() {
    on_a_mac(async |mac| {
        let agent = mac.start(mac.enrolled(Some(NOWHERE), true)).await;
        eventually("it tries the bus first", || {
            mac.logged("the message bus is not reached; trying NATS")
        })
        .await;
        eventually("it works over NATS", || mac.logged("Uplink(nats")).await;
        assert!(!agent.online().await);
        assert_eq!(mac.states.lock().unwrap().len(), 0);

        mac.bus_comes().await;
        eventually("it moves", || {
            mac.logged("the agent moved to the message bus")
        })
        .await;
        agent.comes_online().await;
        assert!(mac.order("op.ping.0", action::PING, &json!({})).await.ok);
        eventually("it is healthy", || mac.health().exists()).await;
        for what in [ask::CONN_INVENTORY, ask::EGRESS, ask::MODEL_ACCESS] {
            eventually(what, || mac.asked(what) > 0).await;
        }
        // The follower of the policy hears the bus's notices, and not only of the new connection.
        let mut before = mac.asked(ask::MANAGED);
        loop {
            sleep(Duration::from_secs(1)).await;
            let now = mac.asked(ask::MANAGED);
            if now > 0 && now == before {
                break;
            }
            before = now;
        }
        let notice = fleet::Notice::Managed.subject(NODE);
        let hub = mac.hub.as_ref().unwrap();
        hub.publish(&notice, Default::default()).await.unwrap();
        eventually("the noticed policy", || mac.asked(ask::MANAGED) > before).await;
        mac.assert_undisturbed(&agent);
        agent.ends().await;
    });
}

/// A Mac under its node's name has yet to move to the identity, over NATS. It is nobody on the bus, and does not ask to be.
#[test]
fn a_mac_under_its_legacy_name_stays_off_the_bus() {
    on_a_mac(async |mac| {
        mac.bus_comes().await;
        let named = config::SavedConfig {
            node_id: None,
            ..mac.enrolled(Some(NOWHERE), true)
        };
        let agent = mac.start(named).await;
        eventually("it works over NATS", || mac.logged("Uplink(nats")).await;
        sleep(Duration::from_secs(2)).await;
        assert_eq!(mac.http.desk.asked(), 0);
        assert!(!agent.online().await);
        agent.ends().await;

        // Without a NATS server it has no way at all, and keeps the tunnel.
        let named = config::SavedConfig {
            node_id: None,
            ..mac.enrolled(None, true)
        };
        let agent = mac.start(named).await;
        eventually("it waits", || {
            mac.logged("neither a NATS server nor the message bus")
        })
        .await;
        sleep(Duration::from_secs(1)).await;
        assert_eq!(mac.http.desk.asked(), 0);
        mac.assert_undisturbed(&agent);
        agent.ends().await;
    });
}

/// The Hub that is away, or refuses the receipt of a `node.remove`, has not heard that the Mac leaves. So the Mac stays, with its
/// tunnel, keys and settings.
#[test]
fn a_mac_stays_while_the_hub_does_not_confirm_its_removal() {
    on_a_mac(async |mac| {
        mac.bus_comes().await;
        let agent = mac.start(mac.enrolled(None, true)).await;
        agent.comes_online().await;
        let refused = Arc::new(AtomicUsize::new(0));
        let counts = Arc::clone(&refused);
        let hub = mac.hub.clone().unwrap();
        mac.answer(&hub, ask::RECEIPT, move |_| {
            counts.fetch_add(1, Ordering::SeqCst);
            Err(Refusal::new(ask::DENIED, "synthetic"))
        })
        .await;
        let signed = mac.signed("op.remove.0", action::NODE_REMOVE, &json!({}));
        let subject = fleet::to_node(NODE, fleet::ORDER);
        assert!(mac.order("op.ping.0", action::PING, &json!({})).await.ok);
        let answer = hub.call(&subject, signed.into(), SOON).await.unwrap_err();
        assert_eq!(answer.code(), Some(orbit_proto::ORDER_UNAVAILABLE));
        eventually("it offers the receipt again", || {
            refused.load(Ordering::SeqCst) > 1
        })
        .await;
        mac.assert_undisturbed(&agent);
        assert!(config::config_path(&mac.state).exists());
        assert!(config::nats_key_path(&mac.state).exists());
        assert!(mac.order("op.ping.1", action::PING, &json!({})).await.ok);
        agent.ends().await;
    });
}

/// An installed Mac knows no origin and works over NATS, with one connection for everything. An order brings the origin, and the running
/// agent moves: online all the while, with the tunnel it had. The order that runs then ends where it came from, and runs once although
/// it comes over the bus too. Then NATS is closed.
#[test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
fn live_nats_an_installed_mac_learns_the_origin_and_moves_with_its_tunnel_up() {
    on_a_mac(async |mac| {
        let nats = Server::start().await;
        let broker = Broker::new(&nats).await;
        let door = Door::to(&nats.url).await;
        mac.bus_comes().await;
        let agent = mac.start(mac.enrolled(Some(&door.url), false)).await;
        agent.comes_online().await;
        let ping = mac.sealed("op.before.0", action::PING, &json!({}));
        assert!(broker.order("op.before.0", ping).await.ok);
        eventually("a stored state proves its health", || mac.health().exists()).await;
        let before = broker.state().await;
        assert_eq!((door.open(), door.ever()), (1, 1), "one connection for all");
        assert_eq!(mac.http.desk.asked(), 0, "it guesses no origin");

        let nine = json!({"instance_id": 9});
        broker
            .queue(mac.sealed("op.long", action::INSTANCE_SLEEP, &nine))
            .await;
        eventually("the long order runs", || mac.stops() == 1).await;
        let (offline, watched) = (Arc::<AtomicUsize>::default(), agent.socket.clone());
        let seen = Arc::clone(&offline);
        let watching = AbortOnDropHandle::new(tokio::spawn(async move {
            loop {
                seen.fetch_add(usize::from(!online(&watched).await), Ordering::SeqCst);
                sleep(Duration::from_millis(20)).await;
            }
        }));
        let told = json!({"hub_url": mac.http.url});
        let told = mac.sealed("op.told.0", action::NODE_CONVERGE, &told);
        assert!(broker.order("op.told.0", told).await.ok);
        let kept = config::load(&mac.state).unwrap().hub_url;
        assert_eq!(kept.as_ref(), Some(&mac.http.url));
        eventually("it moves", || {
            mac.logged("the agent moved to the message bus")
        })
        .await;
        let reports = || !mac.states.lock().unwrap().is_empty();
        eventually("it reports over the bus", reports).await;
        assert!(mac.order("op.bus.0", action::PING, &json!({})).await.ok);
        sleep(Duration::from_secs(2)).await;
        assert_eq!(door.open(), 1, "the order that came from there still runs");

        let release = async {
            sleep(Duration::from_millis(500)).await;
            mac.go_on();
        };
        let joined = mac.order("op.long", action::INSTANCE_SLEEP, &nine);
        let (joined, ()) = tokio::join!(joined, release);
        assert!(joined.ok, "{joined:?}");
        assert_eq!(broker.receipt("op.long").await, joined);
        assert_eq!(mac.stops(), 1, "it ran once");
        eventually("NATS is closed", || door.open() == 0).await;
        drop(watching);
        assert_eq!(
            offline.load(Ordering::SeqCst),
            0,
            "it was online throughout"
        );

        // NATS may go for good.
        drop(nats);
        assert!(mac.order("op.bus.1", action::PING, &json!({})).await.ok);
        let after = mac.states.lock().unwrap().last().unwrap().clone();
        assert_eq!(after.boot_id, before.boot_id, "one sequence for both ways");
        assert!(after.seq > before.seq);
        sleep(Duration::from_secs(1)).await;
        assert_eq!((door.open(), door.ever()), (0, 1), "it came back to NATS");
        assert!(agent.online().await);
        mac.assert_undisturbed(&agent);
        agent.ends().await;
    });
}

/// A Mac that keeps the origin starts on the bus. What a former run left in JetStream is finished once, and then NATS is closed.
#[test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
fn live_nats_a_mac_that_keeps_the_origin_starts_on_the_bus_and_drains_nats_once() {
    on_a_mac(async |mac| {
        let nats = Server::start().await;
        let broker = Broker::new(&nats).await;
        let door = Door::to(&nats.url).await;
        mac.bus_comes().await;
        let ids = ["op.left.0", "op.left.1", "op.left.2"];
        for id in ids {
            broker.queue(mac.sealed(id, action::PING, &json!({}))).await;
        }
        let agent = mac.start(mac.enrolled(Some(&door.url), true)).await;
        agent.comes_online().await;
        assert!(mac.logged("Uplink(bus"), "it began there");
        assert!(mac.order("op.bus.0", action::PING, &json!({})).await.ok);
        for id in ids {
            assert!(broker.receipt(id).await.ok);
        }
        eventually("NATS is closed", || door.ever() > 0 && door.open() == 0).await;
        assert_eq!(broker.receipts().await, ids, "each ran once");
        assert!(!mac.logged("trying NATS"));
        sleep(Duration::from_secs(1)).await;
        assert_eq!((door.open(), door.ever()), (0, 1));
        eventually("it is healthy", || mac.health().exists()).await;
        mac.assert_undisturbed(&agent);
        agent.ends().await;
    });
}

/// The swap of an update that started this very process as the new version, with what the agent wrote as its health.
struct Update {
    plan: swap::Plan,
    restarts: u32,
    /// The swap's clock. It waits for nobody.
    now: std::time::Instant,
}

const NEXT: &str = "v2";
const PREVIOUS: &str = "v1";

impl Update {
    /// How an update ends whose new agent left its health in `state`.
    fn ends(dir: &Path, state: &Path) -> InstallOutcome {
        let root = dir.join(format!("agent-{}", uuid::Uuid::new_v4()));
        for version in [PREVIOUS, NEXT] {
            let binary = runtime::agent(&root, version);
            std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
            std::fs::write(&binary, version).unwrap();
            let runs = std::os::unix::fs::PermissionsExt::from_mode(0o755);
            std::fs::set_permissions(&binary, runs).unwrap();
        }
        runtime::flip(&root, PREVIOUS).unwrap();
        let plan = swap::Plan {
            id: uuid::Uuid::new_v4(),
            root,
            version: NEXT.into(),
            previous: PREVIOUS.into(),
            unit: "orbit-ways-test".into(),
            state: state.to_owned(),
            target_mode: Default::default(),
            previous_mode: Default::default(),
            target_binary_sha256: None,
            previous_binary_sha256: None,
            recovery_version: None,
        };
        let mut update = Self {
            plan: plan.clone(),
            restarts: 0,
            now: std::time::Instant::now(),
        };
        swap::run(&plan, &mut update).unwrap().outcome
    }
}

impl swap::Host for Update {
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
        let current = runtime::current(&self.plan.root).unwrap().unwrap();
        Some(runtime::agent(&self.plan.root, &current))
    }

    fn health(&mut self) -> Option<Health> {
        if self.restarts == 1 {
            let held = std::fs::read(agent_install::health_path(&self.plan.state)).ok()?;
            return serde_json::from_slice(&held).ok();
        }
        // The previous version runs well.
        Some(Health {
            pid: 2,
            runtime_version: Some(PREVIOUS.into()),
            sent_at: Utc::now(),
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

/// NATS stores a state that the agent sent before it moved, and says so after that. That proves nothing about the bus: the update that
/// waits for the agent's health rolls back, until the Hub takes a state there.
#[test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
fn live_nats_a_state_that_nats_stored_after_the_move_confirms_no_update() {
    use futures::StreamExt as _;

    on_a_mac(async |mac| {
        let nats = Server::start().await;
        let hub = async_nats::connect(&nats.url).await.unwrap();
        // The test says when the bucket has it.
        let puts = kv::node_state_subject("orbit", NODE);
        let mut puts = hub.subscribe(puts).await.unwrap();
        hub.flush().await.unwrap();
        mac.bus_comes().await;
        let node = mac.fleet.node(mac.server.as_ref().unwrap()).await;
        let client = async_nats::connect(&nats.url).await.unwrap();
        let over = Uplink::over_nats(client, "orbit", NODE);
        let line = Line::new(Way::nats(over, watch::channel((1, true)).1));
        let (state, facts) = (PathBuf::from(&mac.state), facts());
        let report = crate::macos::context::tests::ctx().fast_baseline_node_state();
        let stored = async |put: async_nats::Message| {
            let stored = json!({"stream": "KV_orbit_node_state", "seq": 1}).to_string();
            hub.publish(put.reply.unwrap(), stored.into())
                .await
                .unwrap();
        };

        let uplink = line.uplink();
        let reports = report_state(&uplink, &state, &facts, &report);
        let moves = async {
            let put = puts.next().await.unwrap();
            line.go(Way::bus(&node, NODE, |_| {}));
            stored(put).await;
        };
        let (taken, ()) = tokio::join!(reports, moves);
        assert!(!taken, "it has to be told again over the bus");
        mac.takes.store(false, Ordering::SeqCst);
        assert!(!report_state(&uplink, &state, &facts, &report).await);
        assert!(!mac.health().exists());
        let ended = Update::ends(mac.dir.path(), &state);
        assert_eq!(ended, InstallOutcome::RolledBack);

        mac.takes.store(true, Ordering::SeqCst);
        assert!(report_state(&uplink, &state, &facts, &report).await);
        let ended = Update::ends(mac.dir.path(), &state);
        assert_eq!(ended, InstallOutcome::Installed);

        // While the agent is on NATS, a stored state proves it there.
        std::fs::remove_file(mac.health()).unwrap();
        let client = async_nats::connect(&nats.url).await.unwrap();
        let over = Uplink::over_nats(client, "orbit", NODE);
        let reports = report_state(&over, &state, &facts, &report);
        let (taken, ()) = tokio::join!(reports, async {
            let put = puts.next().await.unwrap();
            stored(put).await;
        });
        assert!(taken && mac.health().exists());
    });
}

fn facts() -> AgentFacts {
    AgentFacts {
        runtime_version: Some(NEXT.into()),
        ..Default::default()
    }
}

/// A Mac whose tunnel is WireGuard's own app, as far as it has to lead to where the agent goes.
struct Independent {
    probe: Arc<tunnel_tests::FakeProbe>,
    http: Arc<crate::test_bus::Desk>,
    origin: HubOrigin,
    /// Where the Hub's HTTP is, by a name that leads to [`HUB`].
    url: String,
    bus: Arc<Bus>,
    events: Arc<BusEvents>,
    /// Of a Mac that has both ways.
    both: ControlTargets,
}

const LISTEN: Ipv4Addr = Ipv4Addr::new(10, 200, 0, 6);
const NATS: Ipv4Addr = Ipv4Addr::new(10, 200, 0, 2);
const HUB: Ipv4Addr = Ipv4Addr::new(10, 200, 0, 3);
/// Where the bus is. The certificates name these, and nobody connects there.
const ONE: Ipv4Addr = Ipv4Addr::new(10, 200, 0, 7);
const TWO: Ipv4Addr = Ipv4Addr::new(10, 200, 0, 8);

impl Independent {
    /// Only NATS is reached through the tunnel, the bus is at [`ONE`], and the Mac knows no origin.
    fn new(mac: &World) -> Self {
        let probe = Arc::new(tunnel_tests::FakeProbe::healthy(LISTEN, "utun4", NATS));
        let port = mac.http.url.rsplit(':').next().unwrap().parse().unwrap();
        let resolved = Ok(vec![IpAddr::V4(HUB)]);
        probe
            .state
            .lock()
            .unwrap()
            .resolved
            .insert(("localhost".into(), port), resolved);
        let origin = HubOrigin::default();
        let seed = credentials::nats_seed(&config::nats_key_path(&mac.state)).unwrap();
        let bus = Bus::start(Settings {
            hub: origin.clone(),
            address: None,
            node: NODE.into(),
            key: NodeKey::from_seed(&seed).unwrap(),
            hub_key: HubKey::new(Some(public(&mac.fleet.hub_key))),
            state: PathBuf::from(&mac.state),
            pace: Pace {
                patience: Duration::from_millis(300),
                first_pause: Duration::from_millis(50),
                longest_pause: Duration::from_millis(200),
                tick: Duration::from_millis(100),
            },
        });
        let bus = Arc::new(bus.unwrap());
        let events = crate::macos::tests::events();
        let own = Self {
            probe,
            http: Arc::clone(&mac.http.desk),
            url: format!("http://localhost:{port}"),
            both: ControlTargets {
                nats: Some(format!("nats://{NATS}:4222")),
                hub: origin.clone(),
                bus: Some(Arc::clone(&bus)),
                events: Arc::clone(&events),
            },
            origin,
            bus,
            events,
        };
        for ip in [HUB, ONE, TWO] {
            own.route(ip, "en0");
        }
        own.bus_is_at(&[ONE]);
        own
    }

    fn route(&self, ip: Ipv4Addr, interface: &str) {
        let fixture = tunnel_tests::route_get_fixture(ip.into(), interface, "UP,HOST,DONE");
        let mut state = self.probe.state.lock().unwrap();
        state.routes.insert(ip.into(), Ok(fixture));
    }

    /// What the next certificate says.
    fn bus_is_at(&self, ips: &[Ipv4Addr]) {
        let endpoints = ips.iter().map(|ip| format!("quic://{ip}:4470"));
        *self.http.endpoints.lock().unwrap() = endpoints.collect();
    }

    fn told(&self) {
        let told = json!({"hub_url": self.url});
        self.origin.keep_ordered(&told, |_| Ok(())).unwrap();
    }

    /// The Hub's origin, and the bus at `ips`.
    fn to(&self, ips: &[Ipv4Addr]) -> Vec<String> {
        let bus = ips.iter().map(|ip| format!("quic://{ip}:4470"));
        std::iter::once(self.url.clone()).chain(bus).collect()
    }

    async fn certified(&self, control: &ControlTargets, ips: &[Ipv4Addr]) {
        eventually("the bus is certified", || control.now() == self.to(ips)).await;
    }

    /// The production check, on this Mac's probes.
    fn admitter(&self, control: &ControlTargets) -> vmpal::TunnelAdmitter {
        let (control, probe) = (control.clone(), Arc::clone(&self.probe));
        vmpal::TunnelAdmitter::with_probe(|| None, move || control.now(), probe)
    }
}

/// An independent WireGuard tunnel has to lead to where the agent reaches its Hub at that moment: to NATS alone, then to the Hub's
/// origin and every certified address of the bus, and to the next one once the bus moved. Who asks is the production check, for the
/// clones' routes and the device relay alike.
#[test]
fn an_independent_tunnel_must_lead_to_wherever_the_agent_goes_now() {
    on_a_mac(async |mac| {
        let own = Independent::new(mac);
        let (both, nats) = (own.both.clone(), format!("nats://{NATS}:4222"));
        let bus_only = ControlTargets {
            nats: None,
            ..both.clone()
        };
        let check =
            |control: &ControlTargets| vmpal::Admitter::check(&own.admitter(control), LISTEN);
        let refused = |control: &ControlTargets, why: &str| {
            let error = check(control).unwrap_err();
            assert!(error.contains(why), "{error}");
        };

        // An upgraded Mac that was told no origin yet.
        assert_eq!(both.now(), [nats]);
        assert_eq!(check(&both), Ok(()));
        assert_eq!(bus_only.now(), [""; 0]);
        refused(&bus_only, "knows no Orbit control endpoint");

        // Told, and still on NATS.
        own.told();
        assert_eq!(check(&both), Ok(()));
        refused(&bus_only, &format!("{HUB} routes via en0"));
        own.certified(&bus_only, &[ONE]).await;
        assert_eq!(both.now().len(), 1);

        // On the bus: NATS counts no more, whether its route is good or not.
        let _way = own.events.bus(&own.bus.client().await, NODE);
        assert_eq!(both.now(), own.to(&[ONE]));
        refused(&both, &format!("{HUB} routes via en0"));
        own.route(HUB, "utun4");
        refused(&both, &format!("{ONE} routes via en0"));
        own.route(ONE, "utun4");
        own.route(NATS, "en0");
        assert_eq!(check(&both), Ok(()));
        assert_eq!(check(&bus_only), Ok(()));

        // The bus moves, for a while to where no tunnel leads.
        own.bus_is_at(&[ONE, TWO]);
        own.certified(&both, &[ONE, TWO]).await;
        refused(&both, &format!("{TWO} routes via en0"));
        own.route(TWO, "utun4");
        assert_eq!(check(&both), Ok(()));
        own.bus_is_at(&[TWO]);
        own.certified(&both, &[TWO]).await;
        own.route(ONE, "en0");
        assert_eq!(check(&both), Ok(()));
    });
}

/// The device relay listens all the while, for the same order of the Hub. It lets nobody new in from the moment that the agent goes to
/// where the tunnel does not lead, and again once it does. Who watches already goes on. A token that it refused for that is still good.
#[test]
fn a_listening_device_relay_admits_nobody_while_the_tunnel_leads_elsewhere() {
    use crate::macos::devices::tests::relay::Rig;
    use tokio::io::AsyncReadExt as _;

    on_a_mac(async |mac| {
        let own = Independent::new(mac);
        let tunnel = own.admitter(&own.both);
        // The relay of a test listens on loopback, which is on no tunnel.
        let relay = Rig::start_behind(false, move |ip| {
            assert_eq!(ip, Ipv4Addr::LOCALHOST);
            vmpal::Admitter::check(&tunnel, LISTEN)
        })
        .await;
        let admits = async |why: &str| {
            assert_eq!(relay.looks(&relay.pass()).await.0, 200, "{why}");
            assert!(relay.opens_typed().await, "{why}");
        };
        let refuses = async |why: &str| {
            let pass = relay.pass();
            let (_, before) = relay.looks("").await;
            assert_eq!(relay.looks(&pass).await, (503, before), "{why}");
            assert!(!relay.opens_typed().await, "{why}");
            pass
        };
        admits("on NATS").await;
        let mut video = relay.watches().await;

        // The switch.
        own.told();
        let client = own.bus.client().await;
        admits("told, and still on NATS").await;
        let _way = own.events.bus(&client, NODE);
        refuses("neither the Hub nor the bus is behind the tunnel").await;
        own.route(HUB, "utun4");
        let pass = refuses("the bus is not").await;
        own.route(ONE, "utun4");
        assert_eq!(relay.looks(&pass).await.0, 200, "it was not used up");
        admits("both are").await;

        // The bus moves.
        own.bus_is_at(&[ONE, TWO]);
        own.certified(&own.both, &[ONE, TWO]).await;
        refuses("the second address is not").await;
        own.route(TWO, "utun4");
        admits("every address is").await;
        own.bus_is_at(&[TWO]);
        own.certified(&own.both, &[TWO]).await;
        own.route(ONE, "en0");
        admits("the one before counts no more").await;

        let mut more = vec![0; 1024 * 1024];
        timeout(SOON, video.read_exact(&mut more))
            .await
            .unwrap()
            .unwrap();
        let log = String::from_utf8_lossy(&mac.log.lock().unwrap()).into_owned();
        let listens = log.matches("the device relay listens on the Mac's WireGuard address");
        assert_eq!(listens.count(), 1, "one listener served all of it");
    });
}

/// The managed tunnel needs no other proof than its own interface: a request to the relay runs no command and looks up no target.
#[test]
fn the_device_relay_of_a_managed_tunnel_asks_nobody() {
    use crate::macos::devices::tests::relay::Rig;

    on_a_mac(async |_| {
        let probe = Arc::new(tunnel_tests::FakeProbe::healthy(LISTEN, "utun4", NATS));
        let interface = Arc::new(Mutex::new("utun4".to_owned()));
        let (managed, probes) = (Arc::clone(&interface), Arc::clone(&probe));
        let tunnel = vmpal::TunnelAdmitter::with_probe(
            move || Some(managed.lock().unwrap().clone()),
            || panic!("the managed tunnel needs no control target"),
            probes,
        );
        let relay =
            Rig::start_behind(false, move |_| vmpal::Admitter::check(&tunnel, LISTEN)).await;
        for _ in 0..3 {
            assert_eq!(relay.looks(&relay.pass()).await.0, 200);
        }
        // The address is on another interface than the tunnel's now.
        *interface.lock().unwrap() = "utun9".into();
        assert_eq!(relay.looks(&relay.pass()).await.0, 503);
        *interface.lock().unwrap() = "utun4".into();
        assert_eq!(relay.looks(&relay.pass()).await.0, 200);
        assert_eq!(probe.scutil_calls.load(Ordering::SeqCst), 0);
        assert_eq!(probe.route_calls.load(Ordering::SeqCst), 0);
    });
}

/// The one NATS connection also carries who may use the models, so the agent notices soon that it died.
#[test]
fn a_nats_connection_that_died_silently_is_noticed_soon() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().display().to_string();
    let seed = config::write_nats_seed(&state, &NodeKey::generate().unwrap().seed()).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _runtime = runtime.enter();
    let nats = super::Nats {
        url: NOWHERE.into(),
        node: NODE.into(),
        seed,
        events: crate::macos::tests::events(),
    };
    let (options, _) = nats.options().unwrap();
    assert!(format!("{options:?}").contains("\"ping_interval\": 5s"));
}

#[allow(dead_code, reason = "a compile-time check")]
fn the_ways_can_be_shared(ways: Arc<Ways>) -> impl Send + Sync {
    ways
}

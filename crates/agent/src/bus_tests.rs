use std::fs;
use std::os::unix::fs::symlink;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use ed25519_dalek::SigningKey;
use orbit_bus_client::client::{Connected, Event};
use orbit_bus_client::proto::fleet;
use orbit_proto::bulk::encode_hub_key;

use super::*;
use crate::test_bus::{Fleet, Http, NODE, OTHER, SOON, endpoint, eventually, logs, public};

const QUICK: Pace = Pace {
    patience: Duration::from_millis(300),
    first_pause: Duration::from_millis(50),
    longest_pause: Duration::from_millis(200),
    tick: Duration::from_millis(100),
};

/// A node with its secret and its disk. Each start of its agent is a new [`Bus`].
struct Node {
    seed: Zeroizing<String>,
    state: tempfile::TempDir,
}

impl Node {
    fn new() -> Self {
        Self {
            seed: NodeKey::generate().unwrap().seed(),
            state: tempfile::tempdir().unwrap(),
        }
    }

    fn key(&self) -> NodeKey {
        NodeKey::from_seed(&self.seed).unwrap()
    }

    fn settings(&self, hub: &str, pinned: Option<[u8; 32]>) -> Settings {
        Settings {
            hub: HubOrigin::read(Some(hub)),
            address: None,
            node: NODE.into(),
            key: self.key(),
            hub_key: HubKey::new(pinned),
            state: self.state.path().to_owned(),
            pace: QUICK,
        }
    }

    fn kept(&self) -> PathBuf {
        self.state.path().join(FOLDER).join(KEPT)
    }

    /// Whether an agent that starts with `settings` finds something to connect with on its disk.
    fn restores(settings: Settings) -> bool {
        let keeper = Keeper {
            settings,
            http: orbit_http::hardened_client(ANSWER, ANSWER).build().unwrap(),
        };
        let shown = watch::Sender::new(None);
        let renew_at = keeper.restore(&shown);
        let restored = shown.borrow().is_some();
        assert_eq!(restored, renew_at > 0);
        restored
    }
}

async fn connected(bus: &Bus) -> (Client, Connected) {
    let connected = async {
        let client = bus.client().await;
        let connected = client.connected().await;
        (client, connected)
    };
    tokio::time::timeout(SOON, connected).await.unwrap()
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test(flavor = "multi_thread")]
async fn the_node_signs_its_question_and_ignores_an_answer_the_pinned_key_did_not_sign() {
    let fleet = Fleet::new();
    let server = fleet.any_bus("one").await;
    let _hub = fleet.hub(&server).await;
    let node = Node::new();
    let http = Http::start(&fleet, node.key().public(), &[&server]).await;
    *http.desk.signs.lock().unwrap() = SigningKey::from_bytes(&[8; 32]);

    let named = Settings {
        node: "mini".into(),
        ..node.settings(&http.url, None)
    };
    assert!(Bus::start(named).is_err(), "a name is nobody on the bus");

    let pinned = Some(public(&fleet.hub_key));
    let bus = Bus::start(node.settings(&http.url, pinned)).unwrap();
    // The route certifies only what the node's own key signed.
    eventually("the node asks again", || http.desk.certified() >= 3).await;
    assert!(bus.client.borrow().is_none());
    assert!(!node.kept().exists());

    *http.desk.signs.lock().unwrap() = fleet.hub_key.clone();
    let (_, connection) = connected(&bus).await;
    assert_eq!(connection.principal, Principal::Node(NODE.into()));
    assert_eq!(http.desk.certified(), http.desk.asked());
    drop(bus);

    // A key that is not the one in the records gets nothing.
    let stranger = Node::new();
    let before = (http.desk.certified(), http.desk.asked());
    let bus = Bus::start(stranger.settings(&http.url, pinned)).unwrap();
    eventually("the stranger asks", || http.desk.asked() > before.1 + 1).await;
    assert_eq!(http.desk.certified(), before.0);
    assert!(bus.client.borrow().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_malformed_or_changed_pin_connects_to_nothing() {
    let fleet = Fleet::new();
    let server = fleet.any_bus("one").await;
    let _hub = fleet.hub(&server).await;
    let node = Node::new();
    let http = Http::start(&fleet, node.key().public(), &[&server]).await;
    let pinned = public(&fleet.hub_key);
    connected(&Bus::start(node.settings(&http.url, Some(pinned))).unwrap()).await;
    assert!(Node::restores(node.settings(&http.url, Some(pinned))));

    // What the disk keeps does not help a node without the pin, and the node does not even ask.
    let asked = http.desk.asked();
    let settings = node.settings(&http.url, None);
    let pin = settings.hub_key.clone();
    let refused = pin.pin("no key", |_| panic!("a malformed key was saved"));
    assert!(refused.unwrap_err().to_string().contains("hub_key.invalid"));
    let bus = Bus::start(settings).unwrap();
    tokio::time::sleep(QUICK.patience).await;
    assert!(bus.client.borrow().is_none());
    assert_eq!(http.desk.asked(), asked);
    // A converge pins it, and the running agent goes on.
    pin.pin(&encode_hub_key(&pinned), |_| Ok(())).unwrap();
    connected(&bus).await;
    drop(bus);

    // Neither what is kept nor a new answer counts for another pin, also one that is no key at all.
    for other in [public(&SigningKey::from_bytes(&[8; 32])), [0xff; 32]] {
        assert!(!Node::restores(node.settings(&http.url, Some(other))));
        let certified = http.desk.certified();
        let bus = Bus::start(node.settings(&http.url, Some(other))).unwrap();
        eventually("the node asks", || http.desk.certified() > certified + 1).await;
        assert!(bus.client.borrow().is_none());
    }
}

/// What proves that the node still gets to its Hub is a connection that was not there before. The agent's own one stays as it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_dialed_connection_is_a_new_one_beside_the_agents_own() {
    let fleet = Fleet::new();
    let server = fleet.any_bus("one").await;
    let hub = fleet.hub(&server).await;
    let _asks = hub
        .serve_calls(&fleet::from_nodes("echo"), async |request| {
            Ok(request.payload)
        })
        .await
        .unwrap();
    let node = Node::new();
    let http = Http::start(&fleet, node.key().public(), &[&server]).await;
    let unpinned = Bus::start(node.settings(&http.url, None)).unwrap();
    let refused = unpinned.dial()().await.unwrap_err();
    assert!(refused.contains("no certificate"), "{refused}");

    let pinned = Some(public(&fleet.hub_key));
    let bus = Bus::start(node.settings(&http.url, pinned)).unwrap();
    let (client, own) = connected(&bus).await;
    let mut nodes = hub.watch_presence().await.unwrap();
    let mut newest = async || loop {
        if let Event::Item(presence) = nodes.next().await.unwrap() {
            return presence.connection_id.unwrap();
        }
    };
    assert_eq!(newest().await, own.connection_id);
    let dialed = tokio::time::timeout(SOON, bus.dial()()).await.unwrap();
    let dialed = dialed.unwrap();
    assert_ne!(newest().await, own.connection_id);
    for uplink in [&dialed, &bus.uplink().await] {
        assert_eq!(uplink.ask("echo", "hi", SOON).await.unwrap(), "hi");
    }
    dialed.close().await;
    assert_eq!(newest().await, own.connection_id, "the Hub has it back");
    assert_eq!(client.status().borrow().connected, Some(own));
}

/// Before the agent has a connection of its own, a question can go over one that the kept certificate opens. That asks the Hub's HTTP
/// for nothing, and nothing happens until someone dials.
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_certificate_opens_a_connection_for_a_question_alone() {
    let fleet = Fleet::new();
    let server = fleet.any_bus("one").await;
    let hub = fleet.hub(&server).await;
    let _asks = hub
        .serve_calls(&fleet::from_nodes("echo"), async |request| {
            Ok(request.payload)
        })
        .await
        .unwrap();
    let node = Node::new();
    let http = Http::start(&fleet, node.key().public(), &[&server]).await;
    let hub_key = || HubKey::new(Some(public(&fleet.hub_key)));
    let dial = dial_kept(node.state.path(), NODE, node.key(), hub_key());
    let refused = dial().await.unwrap_err();
    assert!(refused.contains("kept no certificate"), "{refused}");

    let bus = Bus::start(node.settings(&http.url, hub_key().get())).unwrap();
    let (client, _) = connected(&bus).await;
    eventually("it is kept", || node.kept().exists()).await;
    drop(bus);
    client.close().await;
    let asked = http.desk.asked();
    let uplink = tokio::time::timeout(SOON, dial()).await.unwrap().unwrap();
    assert_eq!(uplink.ask("echo", "hi", SOON).await.unwrap(), "hi");
    uplink.close().await;
    assert_eq!(http.desk.asked(), asked);
    // The pin decides here too.
    let other = HubKey::new(Some([8; 32]));
    let other = dial_kept(node.state.path(), NODE, node.key(), other);
    assert!(other().await.is_err());
}

/// The first certificate has ended when the bus restarts, and nobody gives another one: only the renewed one gets in.
#[tokio::test(flavor = "multi_thread")]
async fn the_certificate_is_renewed_before_it_ends_and_the_connection_stays() {
    let fleet = Fleet::new();
    let server = fleet.any_bus("one").await;
    let hub = fleet.hub(&server).await;
    let node = Node::new();
    let http = Http::start(&fleet, node.key().public(), &[&server]).await;
    http.desk.lifetime.store(4, Ordering::SeqCst);
    let settings = Settings {
        // Nothing but the time makes this one ask.
        pace: Pace {
            patience: SOON * 2,
            ..QUICK
        },
        ..node.settings(&http.url, Some(public(&fleet.hub_key)))
    };
    let bus = Bus::start(settings).unwrap();
    let (client, first) = connected(&bus).await;
    let ends = load(&node.state.path().join(FOLDER)).unwrap().unwrap();
    let ends = ends.answer.expires_at;
    http.desk.lifetime.store(3600, Ordering::SeqCst);
    eventually("the certificate is renewed", || http.desk.certified() == 2).await;
    assert!(now() < ends);
    eventually("the new one is kept", || {
        let held = load(&node.state.path().join(FOLDER)).unwrap().unwrap();
        held.answer.expires_at > ends
    })
    .await;
    http.stop().await;
    eventually("the first one ended", || now() > ends).await;
    assert_eq!(client.status().borrow().connected, Some(first));

    let address = server.address;
    server.stop().await;
    let _server = fleet.bus("one", address).await;
    let mut status = client.status();
    drop(hub);
    let _hub = fleet.hub(&_server).await;
    let back = status.wait_for(|status| status.reconnect_count == 1 && status.connected.is_some());
    tokio::time::timeout(SOON, back).await.unwrap().unwrap();
}

/// The Hub went to another bus while the one before still runs, and then that one stops. The client, and what it serves, is the
/// same one all along.
#[tokio::test(flavor = "multi_thread")]
async fn the_connection_follows_the_bus_without_a_restart() {
    let fleet = Fleet::new();
    let (one, two, three) = (
        fleet.any_bus("one").await,
        fleet.any_bus("two").await,
        fleet.any_bus("three").await,
    );
    let hub = fleet.hub(&one).await;
    let node = Node::new();
    let http = Http::start(&fleet, node.key().public(), &[&one]).await;
    let pinned = Some(public(&fleet.hub_key));
    let bus = Bus::start(node.settings(&http.url, pinned)).unwrap();
    let (client, connection) = connected(&bus).await;
    assert_eq!(connection.bus_id, "one");
    let subject = fleet::to_node(NODE, fleet::RPC);
    let _serving = client
        .serve_calls(&subject, async |request| Ok(request.payload))
        .await
        .unwrap();
    let is_on = |id: &str| {
        let status = client.status();
        let status = status.borrow();
        status.connected.as_ref().is_some_and(|on| on.bus_id == id)
    };
    let answers = async |hub: &Client| {
        let ask = async {
            let limit = Duration::from_secs(1);
            while hub.call(&subject, "x".into(), limit).await.is_err() {
                sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(SOON, ask).await.unwrap();
    };

    *http.desk.endpoints.lock().unwrap() = vec![endpoint(&two).to_string()];
    let second = fleet.hub(&two).await;
    hub.close().await;
    eventually("the node left the bus that the Hub left", || is_on("two")).await;
    answers(&second).await;

    *http.desk.endpoints.lock().unwrap() = vec![endpoint(&three).to_string()];
    let third = fleet.hub(&three).await;
    two.stop().await;
    eventually("the node left the bus that stopped", || is_on("three")).await;
    answers(&third).await;
    drop(one);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_agent_is_back_from_its_kept_answer_while_the_hub_is_away() {
    let fleet = Fleet::new();
    let server = fleet.any_bus("one").await;
    let _hub = fleet.hub(&server).await;
    let node = Node::new();
    let http = Http::start(&fleet, node.key().public(), &[&server]).await;
    let (url, pinned) = (http.url.clone(), Some(public(&fleet.hub_key)));
    // A folder somebody made too open is closed.
    let folder = node.state.path().join(FOLDER);
    fs::create_dir(&folder).unwrap();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    let bus = Bus::start(node.settings(&url, pinned)).unwrap();
    let (client, first) = connected(&bus).await;
    eventually("the answer is kept", || node.kept().exists()).await;
    assert_eq!((mode(&folder), mode(&node.kept())), (0o700, 0o600));
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
    drop(bus);
    client.close().await;
    http.stop().await;

    let bus = Bus::start(node.settings(&url, pinned)).unwrap();
    let (_, second) = connected(&bus).await;
    assert_ne!(first.connection_id, second.connection_id);
}

/// What is damaged, open to others, over, or somebody else's is as good as nothing, and a whole answer takes its place.
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_answer_counts_only_whole_private_in_time_and_for_this_node() {
    let fleet = Fleet::new();
    let server = fleet.any_bus("one").await;
    let node = Node::new();
    let http = Http::start(&fleet, node.key().public(), &[&server]).await;
    let pinned = Some(public(&fleet.hub_key));
    let settings = || node.settings(&http.url, pinned);
    let ask = async || {
        let keeper = Keeper {
            http: orbit_http::hardened_client(ANSWER, ANSWER).build().unwrap(),
            settings: settings(),
        };
        keeper.ask().await.unwrap()
    };
    let (folder, kept) = (node.state.path().join(FOLDER), node.kept());
    assert!(!Node::restores(settings()), "nothing is kept yet");
    let held = ask().await;
    store(&folder, &held).unwrap();
    assert!(Node::restores(settings()));

    // A write that was cut off left a part beside it, and the whole one from before stays.
    let whole = fs::read(&kept).unwrap();
    let part = folder.join(".certificate.json.1-0.tmp");
    fs::write(&part, &whole[..whole.len() / 2]).unwrap();
    assert!(Node::restores(settings()));

    fs::write(&kept, &whole[..whole.len() / 2]).unwrap();
    assert!(!Node::restores(settings()), "a part");
    store(&folder, &held).unwrap();
    fs::set_permissions(&kept, fs::Permissions::from_mode(0o640)).unwrap();
    assert!(!Node::restores(settings()), "others may read it");
    store(&folder, &held).unwrap();
    assert_eq!(mode(&kept), 0o600);
    assert!(Node::restores(settings()));
    let elsewhere = node.state.path().join("elsewhere");
    fs::rename(&kept, &elsewhere).unwrap();
    symlink(&elsewhere, &kept).unwrap();
    assert!(!Node::restores(settings()), "a link");
    store(&folder, &held).unwrap();
    assert!(kept.symlink_metadata().unwrap().is_file());

    let other = Settings {
        node: OTHER.into(),
        ..settings()
    };
    assert!(!Node::restores(other), "of another node");
    let other = Settings {
        key: NodeKey::generate().unwrap(),
        ..settings()
    };
    assert!(!Node::restores(other), "of the key before");

    let mut swapped = ask().await;
    swapped.key = held.key.clone();
    store(&folder, &swapped).unwrap();
    assert!(!Node::restores(settings()), "with another key");
    let mut altered = ask().await;
    altered.answer.endpoints = vec!["quic://10.6.0.9:4470".into()];
    store(&folder, &altered).unwrap();
    assert!(!Node::restores(settings()), "with another address");
    for endpoints in [vec![], vec!["https://10.6.0.1:4470".to_owned()]] {
        *http.desk.endpoints.lock().unwrap() = endpoints;
        store(&folder, &ask().await).unwrap();
        assert!(!Node::restores(settings()), "without an address");
    }
    *http.desk.endpoints.lock().unwrap() = vec![endpoint(&server).to_string()];
    http.desk.lifetime.store(1, Ordering::SeqCst);
    let short = ask().await;
    store(&folder, &short).unwrap();
    eventually("it ended", || now() >= short.answer.expires_at).await;
    assert!(!Node::restores(settings()), "that is over");

    // An answer that cannot be kept still connects.
    http.desk.lifetime.store(3600, Ordering::SeqCst);
    fs::remove_dir_all(&folder).unwrap();
    fs::write(&folder, "in the way").unwrap();
    let _hub = fleet.hub(&server).await;
    connected(&Bus::start(settings()).unwrap()).await;
    assert_eq!(fs::read(&folder).unwrap(), b"in the way");
}

/// On one thread, so that the log has all of it.
#[tokio::test]
async fn no_secret_of_the_node_reaches_a_log_an_error_or_the_hub() {
    let (log, _logging) = logs();
    let fleet = Fleet::new();
    let server = fleet.any_bus("one").await;
    let _hub = fleet.hub(&server).await;
    let node = Node::new();
    let http = Http::start(&fleet, node.key().public(), &[&server]).await;
    let pinned = Some(public(&fleet.hub_key));
    // Refused, ignored, damaged, and at last good.
    drop(Bus::start(node.settings("http://127.0.0.1:1", pinned)).unwrap());
    *http.desk.signs.lock().unwrap() = SigningKey::from_bytes(&[8; 32]);
    let bus = Bus::start(node.settings(&http.url, pinned)).unwrap();
    eventually("an answer is ignored", || http.desk.certified() > 1).await;
    *http.desk.signs.lock().unwrap() = fleet.hub_key.clone();
    connected(&bus).await;
    eventually("the answer is kept", || node.kept().exists()).await;
    let shown = format!("{bus:?} {:?}", node.key());
    drop(bus);
    let folder = node.state.path().join(FOLDER);
    let held = load(&folder).unwrap().unwrap();
    // The parser would quote a text where it expects a number.
    let damaged = serde_json::json!({"request": {"issued_at": *node.seed}, "key": held.key});
    fs::write(node.kept(), damaged.to_string()).unwrap();
    let error = format!("{:#}", load(&folder).err().unwrap());
    let (_, _) = connected(&Bus::start(node.settings(&http.url, pinned)).unwrap()).await;

    let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    for said in ["is ignored", "does not count", "has a certificate"] {
        assert!(logged.contains(said), "{said}");
    }
    let asked = http.desk.asked.lock().unwrap().join("\n");
    let tls_key = held.key.lines().nth(1).unwrap();
    for text in [&logged, &shown, &error, &asked] {
        assert!(!text.contains(node.seed.as_str()));
        assert!(!text.contains(tls_key) && !text.contains("PRIVATE KEY"));
    }
}

/// NATS alone serves the agent on a Mac, which only keeps the Hub's origin for later. The change that moves its traffic to the
/// bus takes this away.
#[test]
fn the_mac_agent_opens_no_bus_connection() {
    fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|kind| kind == "rs") {
                found.push(path);
            }
        }
    }
    let mac = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/macos");
    let own = mac.join("bus_tests.rs");
    let mut files = Vec::new();
    sources(&mac, &mut files);
    assert!(files.contains(&own) && files.contains(&mac.join("mod.rs")));
    // The one thing of the bus module that it takes. Everything else there makes a connection or asks for a certificate.
    const ORIGIN: &str = "orbit_agent::bus::HubOrigin";
    let uses = [
        "orbit_agent::bus",
        "bus::Bus",
        "bus::Settings",
        "Bus::start",
        "dial_kept",
        "orbit_agent::transport",
        "orbit_bus_client",
        "bus_orders::",
        "BusOrders",
        "follow_bus",
        "CERTIFY_PATH",
        "nodes/bus-certificate",
        // What carries the agent's own questions, settings and reports. It makes only the one over NATS.
        "over_bus",
        "bus_connection(&",
        "bus_reach(&",
        "hub_calls::serve",
    ];
    for file in files.iter().filter(|file| **file != own) {
        let text = fs::read_to_string(file).unwrap();
        // The documentation names the modules.
        let code = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"));
        for line in code {
            let rest = line.replace(ORIGIN, "");
            let found = uses.iter().find(|name| rest.contains(**name));
            assert_eq!(found, None, "{}: {line}", file.display());
        }
    }
    // The binary imports the library by name, and never all of it. What its Linux part starts is no Mac's.
    let main = fs::read_to_string(mac.with_file_name("main.rs")).unwrap();
    assert!(main.contains("use orbit_agent::{credentials, journal, orders};"));
    assert!(main.contains("#[cfg(target_os = \"linux\")]\nmod ways;"));
    assert!(main.contains("#[cfg(target_os = \"linux\")]\nuse orbit_agent::transport::"));
}

#[allow(dead_code, reason = "a compile-time check")]
fn the_bus_can_be_held_by_a_task(bus: Arc<Bus>) -> impl Send + Sync {
    bus
}

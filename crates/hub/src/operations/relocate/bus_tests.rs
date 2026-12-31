//! `bus` relocation against the fake agent: the one row that moves at the cutover, the target's config in its order, a target
//! that does not start or a source that does not stop, either of which leaves the source in charge until a new request moves
//! the bus, the Hub's own agentless node as the source, and the targets refused before anything is recorded.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_bus_client::{Client, client::Serving};
use orbit_bus_proto::{fleet, order::Order};
use orbit_hub_core::firewall::{exposures::refresh, fake, paths};
use orbit_proto::bus_role::BusRole;
use orbit_proto::server_binary::BinaryPin;
use orbit_proto::state::KnownRoles;
use orbit_proto::{ActionError, ActionResult, action};
use serde_json::{Value, json};

use crate::api::tests::{SERVING_NODE, TestState, call, finished, state};
use crate::bus::fake::Agent;
use crate::live_bus::{LiveBus, identity};
use crate::presence::Transport;
use crate::{AppState, bus_link, db, operations};

const WORKS: u8 = 0;
const NEVER_STARTS: u8 = 1;
const STAYS_ONCE: u8 = 2;
const NO_BUILD: u8 = 3;
/// The source neither says that its bus stopped nor starts it again.
const BROKEN: u8 = 4;

/// What `sudo` answers and was given on each test's Hub, by its bus.
static HOSTS: Mutex<Vec<(usize, bool, Vec<String>)>> = Mutex::new(Vec::new());

fn hub(state: &AppState) -> usize {
    std::sync::Arc::as_ptr(&state.bus) as usize
}

fn host(state: &AppState, allows: bool) {
    let mut hosts = HOSTS.lock().unwrap();
    hosts.retain(|(id, ..)| *id != hub(state));
    hosts.push((hub(state), allows, Vec::new()));
}

pub(super) fn sudo(state: &AppState, args: &[&str]) -> Result<(), String> {
    let mut hosts = HOSTS.lock().unwrap();
    let (_, allows, ran) = hosts
        .iter_mut()
        .find(|(id, ..)| *id == hub(state))
        .expect("this test's source has an agent");
    ran.push(args.join(" "));
    if *allows {
        Ok(())
    } else {
        Err("a password is required".into())
    }
}

fn ran(state: &AppState) -> Vec<String> {
    let hosts = HOSTS.lock().unwrap();
    let found = hosts.iter().find(|(id, ..)| *id == hub(state));
    found.map(|(.., ran)| ran.clone()).unwrap_or_default()
}

fn app<const MODE: u8>() -> Application {
    crate::app::testing_with(|state| {
        let removes = AtomicUsize::new(0);
        let agent = Agent::new_with_node(move |node, kind, _| match kind {
            action::ROLE_ADD | action::ROLE_REMOVE if MODE == BROKEN && node == "src" => {
                Err(ActionError::coded("bus.service_failed", "systemd is gone"))
            }
            action::ROLE_ADD if MODE == NEVER_STARTS => Err(ActionError::coded(
                "bus.service_failed",
                "it does not listen",
            )),
            action::ROLE_REMOVE
                if MODE == STAYS_ONCE && removes.fetch_add(1, Ordering::Relaxed) == 0 =>
            {
                Err(ActionError::coded("bus.stop_failed", "it still runs"))
            }
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
        state.hooks.server_pin = Some(|_, server, node| {
            let url = format!("https://hub.test/{}/{node}", server.binary());
            Box::pin(async move {
                (MODE != NO_BUILD).then(|| BinaryPin {
                    commit: "c".repeat(40),
                    sha256: "a".repeat(64),
                    url,
                })
            })
        });
    })
}

async fn online(s: &TestState, name: &str, address: Option<&str>) {
    let now = Utc::now();
    db::insert_node(name, name, &[], now).await.unwrap();
    db::access::set_address(name, address).await.unwrap();
    db::record_seal_key(name, &s.bus.agent().unwrap().seal_key(name))
        .await
        .unwrap();
    crate::presence::test_heartbeat(name, now).await.unwrap();
}

/// The node's agent said which roles it accepts: those of this release.
fn upgraded(s: &TestState, node: &str) {
    let known = KnownRoles {
        known_roles: Some(orbit_proto::ROLES.iter().map(|&r| r.to_owned()).collect()),
        ..KnownRoles::default()
    };
    s.node_states.record_known_roles(node, known);
}

async fn holds(s: &TestState, holder: &str) {
    online(s, "src", Some("10.44.0.2")).await;
    online(s, "dst", Some("10.44.0.5")).await;
    upgraded(s, "dst");
    db::set_role(holder, "bus", "active", Utc::now())
        .await
        .unwrap();
}

async fn request(s: &TestState, to: &str, from: &str) -> (StatusCode, Value) {
    let path = format!("/api/v1/nodes/{to}/roles/bus/relocate");
    let body = json!({"force": true, "from": from});
    call(s, Method::POST, &path, Some(body)).await
}

async fn relocate(s: &TestState, from: &str) -> Value {
    let (status, reply) = request(s, "dst", from).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    finished(s, reply["data"]["id"].as_str().unwrap()).await
}

async fn holders() -> Vec<(String, String)> {
    db::node_settings::role_holders("bus").await.unwrap()
}

fn active(node: &str) -> Vec<(String, String)> {
    vec![(node.to_owned(), "active".to_owned())]
}

fn orders(s: &TestState) -> Vec<String> {
    let runs = s.bus.agent().unwrap().runs();
    runs.iter()
        .map(|run| format!("{} {}", run.node, run.kind))
        .collect()
}

#[laravel::test(app = app::<WORKS>)]
async fn the_target_starts_then_takes_the_role_and_the_source_stops(app: Application) {
    let s = state(&app).await;
    holds(&s, "src").await;
    let (now, bus) = (Utc::now(), "quic://10.44.0.2:4470".parse().unwrap());
    let end = now.timestamp() + 900;
    db::bus_access::ticketed("dst", &bus, &[7; 16], end, now)
        .await
        .unwrap();
    let done = relocate(&s, "src").await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let left = db::bus_access::ticketed_at("dst", now).await.unwrap();
    assert!(left.is_empty(), "the source's bus stopped: {left:?}");
    assert_eq!(orders(&s), ["dst role.add", "src role.remove"]);
    assert_eq!(holders().await, active("dst"));
    assert!(
        ran(&s).is_empty(),
        "a source with an agent stops its own bus"
    );

    // The server's key is in the target's order, and in no record.
    let params = &s.bus.agent().unwrap().runs()[0].params;
    let role: BusRole = serde_json::from_value(params["bus"].clone()).unwrap();
    assert_eq!(role.server.listen.to_string(), "10.44.0.5:4470");
    assert_eq!(role.release.unwrap().url, "https://hub.test/orbit-bus/dst");
    let key = role.server.key.0.clone();
    assert!(key.contains("PRIVATE KEY"));
    assert!(!done.to_string().contains("PRIVATE KEY"));
}

#[laravel::test(app = app::<NEVER_STARTS>)]
async fn a_target_that_does_not_start_leaves_the_source_in_charge(app: Application) {
    let s = state(&app).await;
    holds(&s, "src").await;
    let done = relocate(&s, "src").await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "bus.service_failed");
    // The target's own server goes; the source gets no order at all.
    assert_eq!(orders(&s), ["dst role.add", "dst role.remove"]);
    assert_eq!(holders().await, active("src"));
}

/// The source refuses to stop: it keeps the role, gets its bus back in case it stopped halfway, and the target's goes.
#[laravel::test(app = app::<STAYS_ONCE>)]
async fn a_source_that_does_not_stop_keeps_the_role_and_a_new_request_moves_it(app: Application) {
    let s = state(&app).await;
    holds(&s, "src").await;
    let done = relocate(&s, "src").await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "bus.stop_failed");
    let failed = [
        "dst role.add",
        "src role.remove",
        "src role.add",
        "dst role.remove",
    ];
    assert_eq!(orders(&s), failed);
    assert_eq!(holders().await, active("src"));
    let restored: BusRole =
        serde_json::from_value(s.bus.agent().unwrap().runs()[2].params["bus"].clone()).unwrap();
    assert_eq!(restored.server.listen.to_string(), "10.44.0.2:4470");

    let done = relocate(&s, "src").await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(orders(&s)[4..], ["dst role.add", "src role.remove"]);
    assert_eq!(holders().await, active("dst"));
}

/// The source loses its connection while the target installs: it is told nothing and keeps the role and its bus.
#[laravel::test(app = app::<WORKS>)]
async fn a_source_lost_during_the_install_keeps_the_role(app: Application) {
    let s = state(&app).await;
    holds(&s, "src").await;
    let agent = s.bus.agent().unwrap();
    agent.hold(true);
    let (status, reply) = request(&s, "dst", "src").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    assert_eq!(holders().await, active("src"), "no second row meanwhile");
    s.presence.forget("src");
    agent.hold(false);
    s.bus.release_held();
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(orders(&s), ["dst role.add", "dst role.remove"]);
    assert_eq!(holders().await, active("src"));
}

const PORT: &str = "bus-4470-udp-wireguard";

/// `node` has strict access, and its agent takes snapshots and knows the role.
async fn strict(s: &TestState, node: &str) {
    s.bus
        .agent()
        .unwrap()
        .keep_firewall(node, fake::Node::default());
    fake::announce_strict(s, node).await;
    let mut known = s.node_states.known_roles(node);
    known.known_roles = Some(orbit_proto::ROLES.iter().map(|&r| r.to_owned()).collect());
    s.node_states.record_known_roles(node, known);
}

/// Whether `node` holds a snapshot that opens the bus's port.
fn open(s: &TestState, node: &str) -> bool {
    let agent = s.bus.agent().unwrap();
    let held = agent.firewall(node, |f| f.held.clone());
    held.is_some_and(|held| held.exposures.iter().any(|e| e.name == PORT))
}

/// Both nodes admit the fleet to the bus until the relocation ends, whichever of them has the role on record.
#[laravel::test(app = app::<WORKS>)]
async fn a_strict_target_opens_its_port_first_and_a_strict_source_keeps_its_own(app: Application) {
    let s = state(&app).await;
    holds(&s, "src").await;
    for node in ["src", "dst"] {
        strict(&s, node).await;
    }
    refresh(&s).await;
    assert!(open(&s, "src") && !open(&s, "dst"));
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::ROLE_REMOVE);
    let (status, reply) = request(&s, "dst", "src").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    // Before the cutover: the target opened its port, and only then got the order to start its bus.
    assert_eq!(holders().await, active("src"));
    let ran = orders(&s);
    let at = |order: &str| ran.iter().position(|ran| ran == order).unwrap();
    assert!(
        at("dst firewall.apply") < at("dst role.add"),
        "the target opens first: {ran:?}"
    );
    assert!(open(&s, "src") && open(&s, "dst"));
    // The role goes to the target for a trial, and back.
    for (from, to) in [("src", "dst"), ("dst", "src")] {
        super::move_role(from, to).await.unwrap();
        refresh(&s).await;
        assert!(open(&s, "src") && open(&s, "dst"), "the role is on {to}");
    }
    s.bus.release_held();
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(holders().await, active("dst"));
    refresh(&s).await;
    assert!(!open(&s, "src") && open(&s, "dst"));
}

#[laravel::test(app = app::<WORKS>)]
async fn a_strict_target_that_does_not_open_its_port_leaves_the_bus_where_it_is(app: Application) {
    let s = state(&app).await;
    holds(&s, "src").await;
    for node in ["src", "dst"] {
        strict(&s, node).await;
    }
    refresh(&s).await;
    let agent = s.bus.agent().unwrap();
    agent.firewall("dst", |f| f.fails = Some("firewall.apply_failed"));
    let done = relocate(&s, "src").await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    // Neither node got an order about the role, not even to take it off the target again.
    let ran = orders(&s);
    assert!(ran.iter().all(|r| r.contains(" firewall.")), "{ran:?}");
    assert_eq!(holders().await, active("src"));
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    agent.firewall("dst", |f| f.fails = None);
    refresh(&s).await;
    assert!(open(&s, "src") && !open(&s, "dst"));
}

/// The Hub is not root: its host lets it run exactly the command that stops the bus beside it. Refused, it keeps that bus.
#[laravel::test(app = app::<WORKS>)]
async fn the_hub_stops_the_bus_beside_it_with_the_one_command_its_host_allows(app: Application) {
    let s = state(&app).await;
    holds(&s, SERVING_NODE).await;
    host(&s, false);
    let done = relocate(&s, SERVING_NODE).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "bus.source_not_stopped");
    let command = "-n /usr/bin/systemctl disable --now orbit-bus.service";
    assert_eq!(ran(&s), [command]);
    assert_eq!(orders(&s), ["dst role.add", "dst role.remove"]);
    assert_eq!(holders().await, active(SERVING_NODE));

    host(&s, true);
    let done = relocate(&s, SERVING_NODE).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(ran(&s), [command]);
    assert_eq!(orders(&s)[2..], ["dst role.add"], "none to the Hub's node");
    assert_eq!(holders().await, active("dst"));
}

#[laravel::test(app = app::<WORKS>)]
async fn a_target_that_cannot_run_the_bus_is_refused_and_nothing_changes(app: Application) {
    let s = state(&app).await;
    holds(&s, "src").await;
    online(&s, "lost", None).await;
    online(&s, "outside", Some("192.168.6.5")).await;
    online(&s, "agentless", Some("10.44.0.27")).await;
    assert!(db::return_node_to_agentless("agentless").await.unwrap());
    for (to, from) in [
        ("lost", "src"),
        ("outside", "src"),
        ("agentless", "src"),
        ("src", "src"),
        ("dst", "lost"),
    ] {
        let (status, reply) = request(&s, to, from).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{to}: {reply}");
    }
    online(&s, "old", Some("10.44.0.28")).await;
    let (_, reply) = request(&s, "old", "src").await;
    assert_eq!(reply["error"]["code"], "bus.agent_unsupported", "{reply}");
    assert_eq!(holders().await, active("src"));

    // An agentless source other than the Hub's own node could not be stopped.
    db::delete_role("src", "bus").await.unwrap();
    db::set_role("agentless", "bus", "active", Utc::now())
        .await
        .unwrap();
    let (_, reply) = request(&s, "dst", "agentless").await;
    assert_eq!(reply["error"]["code"], "role.relocate_agentless_remote");
    assert_eq!(holders().await, active("agentless"));
    assert!(orders(&s).is_empty());
}

#[laravel::test(app = app::<NO_BUILD>)]
async fn without_a_verified_build_the_bus_does_not_move(app: Application) {
    let s = state(&app).await;
    holds(&s, "src").await;
    let (status, reply) = request(&s, "dst", "src").await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "bus.pin_missing");
    assert_eq!(holders().await, active("src"));
    assert!(orders(&s).is_empty());
}

/// `node:role:add` gives the role its first holder, and refuses a second one without touching the first.
#[laravel::test(app = app::<WORKS>)]
async fn role_add_installs_the_first_bus_and_refuses_a_second(app: Application) {
    let s = state(&app).await;
    online(&s, "src", Some("10.44.0.2")).await;
    online(&s, "dst", Some("10.44.0.5")).await;
    let add = async |node: &str| {
        let path = format!("/api/v1/nodes/{node}/roles");
        call(&s, Method::POST, &path, Some(json!({"role": "bus"}))).await
    };
    let (status, reply) = add("src").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(holders().await, active("src"));
    let params = &s.bus.agent().unwrap().runs()[0].params;
    let role: BusRole = serde_json::from_value(params["bus"].clone()).unwrap();
    assert_eq!(role.server.listen.to_string(), "10.44.0.2:4470");

    let (status, reply) = add("dst").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    let message = reply["error"]["details"]["role"].to_string();
    assert!(
        message.contains("already assigned to node [src]"),
        "{message}"
    );
    assert_eq!(holders().await, active("src"));
    assert_eq!(orders(&s), ["src role.add"]);
}

/// A first install that fails leaves no working holder behind, and the role can be taken off again.
#[laravel::test(app = app::<NEVER_STARTS>)]
async fn a_failed_first_install_can_be_removed(app: Application) {
    let s = state(&app).await;
    online(&s, "src", Some("10.44.0.2")).await;
    let path = "/api/v1/nodes/src/roles";
    let (_, reply) = call(&s, Method::POST, path, Some(json!({"role": "bus"}))).await;
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["error_code"], "bus.service_failed", "{done}");
    assert_eq!(holders().await, [("src".into(), "failed".into())]);
    let path = "/api/v1/nodes/src/roles/bus";
    let (_, reply) = call(&s, Method::DELETE, path, Some(json!({"force": true}))).await;
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(holders().await.is_empty());
}

/// A fleet whose bus really runs on `src`, with the agents of both nodes on it. `src` is on NATS as well, unless it is `alone`.
struct Live {
    source: LiveBus,
    target: LiveBus,
    came: Came,
    _agents: Vec<(Client, Serving)>,
}

/// What the nodes got over the bus.
#[derive(Clone, Default)]
struct Came {
    /// Each order as `<node> <kind>`, and its id.
    orders: Arc<Mutex<Vec<(String, String)>>>,
    /// `src` began to stop its bus.
    stopping: Arc<tokio::sync::Notify>,
}

impl Came {
    fn names(&self) -> Vec<String> {
        let orders = self.orders.lock().unwrap();
        orders.iter().map(|(name, _)| name.clone()).collect()
    }
}

/// The agent of `node` serves its orders on `bus`. On its own bus `src` never gets to answer `role.remove`: it stops that first.
/// On any other its journal has the answer.
async fn serves(
    s: &TestState,
    bus: &LiveBus,
    node: &'static str,
    own: bool,
    came: &Came,
) -> (Client, Serving) {
    let hub = db::hub_key::signing_key().await.unwrap().verifying_key();
    let client = bus.enroll(s, node).await;
    let came = came.clone();
    let id = identity(node).await;
    let subject = fleet::to_node(&id, fleet::ORDER);
    let serving = client.serve_calls(&subject, move |request| {
        let now = Utc::now().timestamp();
        let order = Order::verify(&request.payload, hub.as_bytes(), &id, now);
        let came = came.clone();
        async move {
            let order = order?;
            let name = format!("{node} {}", order.kind);
            came.orders.lock().unwrap().push((name, order.order_id));
            if own && order.kind == action::ROLE_REMOVE {
                came.stopping.notify_one();
                std::future::pending::<()>().await;
            }
            let done = ActionResult::success(uuid::Uuid::nil(), json!({"removed": true}));
            Ok(serde_json::to_vec(&done).unwrap().into())
        }
    });
    let serving = within("serving", serving).await.unwrap();
    within("the bus", async {
        while s.presence.transport(node) != Some(Transport::Bus) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    (client, serving)
}

const LIMIT: Duration = Duration::from_secs(20);

async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
    let ended = tokio::time::timeout(LIMIT, future).await;
    ended.unwrap_or_else(|_| panic!("{what} takes too long"))
}

async fn live(s: &TestState, alone: bool) -> Live {
    holds(s, "src").await;
    let mut source = LiveBus::down(s, "10.44.0.2").await;
    let mut target = LiveBus::down(s, "10.44.0.5").await;
    source.start().await;
    // It listens before the target's `role.add` answers.
    target.start().await;
    laravel::task::spawn(bus_link::follow((**s).clone()));
    usable(s, "10.44.0.2").await;
    if alone {
        crate::presence::test_go_offline(s, "src", Utc::now()).await;
    }
    let came = Came::default();
    let agents = vec![
        serves(s, &source, "src", true, &came).await,
        serves(s, &source, "dst", false, &came).await,
    ];
    assert_eq!(s.presence.on_nats("src"), !alone);
    Live {
        source,
        target,
        came,
        _agents: agents,
    }
}

async fn usable(s: &TestState, address: &str) {
    let at = format!("quic://{address}:4470");
    within("the Hub's way to the bus", async {
        while bus_link::usable(s)
            .await
            .map(|bus| bus.endpoint.to_string())
            != Some(at.clone())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

/// `src` stops the bus it is on itself, as its agent does before it answers, and only then answers `role.remove`.
async fn stops_its_bus(s: &TestState, live: &mut Live) {
    let agent = s.bus.agent().unwrap();
    agent.wait_for_held_receipt().await;
    assert!(holders().await.iter().any(|(node, _)| node == "src"));
    live.source.stop().await;
    s.bus.release_held();
}

/// The source's agent is on the bus that it stops, and every connection to that ends before the agent answers.
#[laravel::test(app = app::<WORKS>)]
async fn a_source_on_its_own_bus_still_answers_that_it_stopped(app: Application) {
    let s = state(&app).await;
    let mut live = live(&s, false).await;
    s.bus.agent().unwrap().hold_kind(action::ROLE_REMOVE);
    let (done, ()) = tokio::join!(
        within("the relocation", relocate(&s, "src")),
        within("the stop", stops_its_bus(&s, &mut live))
    );
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(holders().await, active("dst"));
    assert_eq!(live.came.names(), ["dst role.add"]);
    assert_eq!(orders(&s), ["src role.remove"]);
    usable(&s, "10.44.0.5").await;
    live.target.stop().await;
}

/// The same without a target. Nobody gets an order over the bus that is gone afterwards, whatever the Hub still sees on it.
#[laravel::test(app = app::<WORKS>)]
async fn the_node_that_runs_the_bus_answers_that_it_removed_it(app: Application) {
    let s = state(&app).await;
    let mut live = live(&s, false).await;
    s.bus.agent().unwrap().hold_kind(action::ROLE_REMOVE);
    let remove = async {
        let path = "/api/v1/nodes/src/roles/bus";
        let (status, reply) = call(&s, Method::DELETE, path, Some(json!({"force": true}))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        finished(&s, reply["data"]["id"].as_str().unwrap()).await
    };
    let (done, ()) = tokio::join!(
        within("the removal", remove),
        within("the stop", stops_its_bus(&s, &mut live))
    );
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(holders().await.is_empty());
    crate::presence::test_bus(&s, "dst", Some(9)).await;
    assert_eq!(s.presence.transport("dst"), Some(Transport::Bus));
    for node in ["src", "dst"] {
        let sent = operations::send_action(&s, node, action::PING, json!({}));
        within("the next order", sent).await.unwrap();
    }
    assert!(live.came.names().is_empty());
    assert_eq!(orders(&s), ["src role.remove", "src ping", "dst ping"]);
}

/// The source is on nothing but the bus that it stops. Its answer has no way back until the role moved, and the same order gets
/// it over the target's bus.
#[laravel::test(app = app::<WORKS>)]
async fn a_source_on_nothing_but_its_own_bus_confirms_it_on_the_targets(app: Application) {
    let s = state(&app).await;
    let mut live = live(&s, true).await;
    let (now, bus) = (Utc::now(), "quic://10.44.0.2:4470".parse().unwrap());
    let end = now.timestamp() + 900;
    db::bus_access::ticketed("dst", &bus, &[7; 16], end, now)
        .await
        .unwrap();
    let source = async {
        live.came.stopping.notified().await;
        assert_eq!(holders().await, active("src"));
        live.source.stop().await;
        // Its agent asks where the bus is, and comes back there. Until then nobody knows whether it finished.
        while holders().await != active("dst") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let noted = db::bus_access::ticketed_at("dst", now).await.unwrap();
        assert_eq!(noted.len(), 1, "the source did not confirm it yet");
        serves(&s, &live.target, "src", false, &live.came).await
    };
    let (done, _agent) = tokio::join!(
        within("the relocation", relocate(&s, "src")),
        within("the source", source)
    );
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["source"]["removed"], true, "{done}");
    assert_eq!(holders().await, active("dst"));
    let noted = db::bus_access::ticketed_at("dst", now).await.unwrap();
    assert!(noted.is_empty(), "{noted:?}");
    usable(&s, "10.44.0.5").await;
    // One order, which went over the bus alone.
    let names = live.came.names();
    assert_eq!(names[0], "dst role.add");
    assert!(names.len() >= 3 && names[1..].iter().all(|name| name == "src role.remove"));
    let orders = live.came.orders.lock().unwrap().clone();
    assert!(
        orders[1..].iter().all(|(_, id)| *id == orders[1].1),
        "{orders:?}"
    );
    assert!(self::orders(&s).is_empty(), "nothing went over NATS");
}

/// The source comes to the target's bus when most of the time for that is over. The Hub asks again soon enough that the source
/// confirms it there and then, and the role does not go back.
#[laravel::test(app = app::<WORKS>)]
async fn a_source_that_comes_late_still_confirms_it_in_the_same_trial(app: Application) {
    let s = state(&app).await;
    let mut live = live(&s, true).await;
    let source = async {
        live.came.stopping.notified().await;
        live.source.stop().await;
        while holders().await != active("dst") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let moved = tokio::time::Instant::now();
        tokio::time::sleep(super::TRIAL * 3 / 4).await;
        let agent = serves(&s, &live.target, "src", false, &live.came).await;
        (agent, moved)
    };
    let (done, (_agent, moved)) = tokio::join!(relocates_slowly(&s), within("the source", source));
    let took = moved.elapsed();
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(took < super::TRIAL, "it took another trial: {took:?}");
    assert_eq!(holders().await, active("dst"));
    let orders = live.came.orders.lock().unwrap().clone();
    let names: Vec<_> = orders.iter().map(|(name, _)| &**name).collect();
    assert_eq!(
        names,
        ["dst role.add", "src role.remove", "src role.remove"]
    );
    assert_eq!(orders[1].1, orders[2].1);
    assert!(self::orders(&s).is_empty(), "nothing went over NATS");
}

/// [`relocate`] from `src` for a move that takes longer than most.
async fn relocates_slowly(s: &TestState) -> Value {
    let (status, reply) = request(s, "dst", "src").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let id = reply["data"]["id"].as_str().unwrap().parse().unwrap();
    let done = operations::wait_settled(s, id, LIMIT * 2).await;
    json!(done.unwrap_or_else(|error| panic!("{error:?}")))
}

/// The agent of `src` comes to the bus on `dst` as soon as the records name that and the Hub is there. Before that the bus does not
/// know the agent's new key and refuses it, and the agent would wait longer after each refusal.
async fn follows(s: &TestState, bus: &LiveBus, came: &Came) -> (Client, Serving) {
    while holders().await != active("dst") {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    usable(s, "10.44.0.5").await;
    serves(s, bus, "src", false, came).await
}

/// How long the Hub took a lost connection for a stopped bus before: it notices one after two seconds in tests.
const LONG_GONE: Duration = Duration::from_millis(5500);

/// The Hub loses its way to the source before the order arrives, and the source and its bus run on. That is no reason to move
/// anything. Once the way is back, the order arrives and the move goes on as ever.
#[laravel::test(app = app::<WORKS>)]
async fn a_lost_network_moves_nothing(app: Application) {
    let s = state(&app).await;
    let mut live = live(&s, true).await;
    // The target is on NATS alone, and its answer comes once the Hub is cut off.
    crate::presence::test_bus(&s, "dst", None).await;
    let agent = s.bus.agent().unwrap().clone();
    agent.hold_kind(action::ROLE_ADD);
    let source = async {
        agent.wait_for_held_receipt().await;
        live.source.reachable(false);
        assert_eq!(
            s.presence.transport("src"),
            Some(Transport::Bus),
            "nobody noticed yet"
        );
        s.bus.release_held();
        let cut = tokio::time::Instant::now();
        while cut.elapsed() < LONG_GONE {
            assert_eq!(holders().await, active("src"), "the network says nothing");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(s.presence.transport("src"), None);
        assert!(live.came.names().is_empty(), "the order did not arrive");
        live.source.reachable(true);
        live.came.stopping.notified().await;
        assert_eq!(holders().await, active("src"));
        live.source.stop().await;
        follows(&s, &live.target, &live.came).await
    };
    let (done, _agent) = tokio::join!(relocates_slowly(&s), within("the source", source));
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["source"]["removed"], true, "{done}");
    assert_eq!(holders().await, active("dst"));
    assert_eq!(
        orders(&s),
        ["dst role.add"],
        "the source got nothing over NATS"
    );
    let orders = live.came.orders.lock().unwrap().clone();
    assert!(
        orders
            .iter()
            .all(|(name, id)| name == "src role.remove" && *id == orders[0].1)
    );
}

/// The bus stops, and not because of the order: its host starts again, say. The source never comes to the target's bus, so it gets
/// the role back, and the order again on its own.
#[laravel::test(app = app::<WORKS>)]
async fn a_bus_that_comes_back_late_gets_its_role_back(app: Application) {
    let s = state(&app).await;
    let mut live = live(&s, true).await;
    let source = async {
        live.came.stopping.notified().await;
        live.source.stop().await;
        while holders().await != active("dst") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Its agent is back on it by itself, and knows nothing of the target.
        live.source.start().await;
        while holders().await != active("src") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        live.came.stopping.notified().await;
        assert_eq!(holders().await, active("src"));
        live.source.stop().await;
        follows(&s, &live.target, &live.came).await
    };
    let (done, agent) = tokio::join!(
        relocates_slowly(&s),
        tokio::time::timeout(LIMIT * 2, source)
    );
    assert!(agent.is_ok(), "the source takes too long");
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(holders().await, active("dst"));
    let orders = live.came.orders.lock().unwrap().clone();
    let sent: Vec<_> = orders
        .iter()
        .filter(|(name, _)| name == "src role.remove")
        .collect();
    assert!(
        sent.len() >= 3 && sent.iter().all(|(_, id)| *id == sent[0].1),
        "{orders:?}"
    );
    assert!(self::orders(&s).is_empty(), "nothing went over NATS");
}

/// The relocation as a Hub that stopped left it: the source got its order over its own bus, which nobody reaches now.
async fn left_behind(s: &TestState) -> db::Operation {
    holds(s, "src").await;
    for node in ["src", "dst"] {
        crate::presence::test_go_offline(s, node, Utc::now()).await;
    }
    let input = json!({"role": "bus", "from": "src", "local_source": false});
    let kind = operations::kinds::ROLE_RELOCATE;
    let op = operations::record("dst", kind, input).await.unwrap();
    for step in [super::super::PREPARING, super::INSTALLED, super::STOPPING] {
        db::put_operation_step(op.id, step, &json!({}), Utc::now())
            .await
            .unwrap();
    }
    db::order_transports::pin(&retires(&op), "src", Some(Transport::Bus))
        .await
        .unwrap();
    s.locks.release(op.id);
    op
}

fn retires(op: &db::Operation) -> String {
    format!("{}.role.remove.retire-source", op.id)
}

/// The former Hub heard the source's bus say that it stops. The next one goes on from there.
#[laravel::test(app = app::<WORKS>)]
async fn a_restarted_hub_finishes_the_move_from_a_bus_that_stopped(app: Application) {
    let s = state(&app).await;
    let op = left_behind(&s).await;
    let _source = LiveBus::down(&s, "10.44.0.2").await;
    let mut target = LiveBus::down(&s, "10.44.0.5").await;
    target.start().await;
    let said = format!("{}.0", super::SHUT);
    db::put_operation_step(op.id, &said, &json!({}), Utc::now())
        .await
        .unwrap();
    laravel::task::spawn(bus_link::follow((*s).clone()));
    operations::resume(&s).await.unwrap();
    let came = Came::default();
    let id = op.id.to_string();
    let (done, _agent) = within("the relocation", async {
        tokio::join!(finished(&s, &id), follows(&s, &target, &came))
    })
    .await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let sent = came.orders.lock().unwrap().clone();
    assert!(!sent.is_empty() && sent.iter().all(|(_, id)| *id == retires(&op)));
    assert!(orders(&s).is_empty());
}

/// Nobody heard that. The source's bus may run, so the next Hub waits for it at first, and finds it.
#[laravel::test(app = app::<WORKS>)]
async fn a_restarted_hub_waits_for_a_bus_that_did_not_say_it_stops(app: Application) {
    let s = state(&app).await;
    let op = left_behind(&s).await;
    let mut source = LiveBus::down(&s, "10.44.0.2").await;
    laravel::task::spawn(bus_link::follow((*s).clone()));
    operations::resume(&s).await.unwrap();
    let began = tokio::time::Instant::now();
    while began.elapsed() < LONG_GONE {
        assert_eq!(holders().await, active("src"));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    source.start().await;
    usable(&s, "10.44.0.2").await;
    let came = Came::default();
    let _agent = serves(&s, &source, "src", false, &came).await;
    let done = within("the relocation", finished(&s, &op.id.to_string())).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(came.orders.lock().unwrap()[0].1, retires(&op));
}

/// The source stopped its bus while no Hub listened. So the next Hub never hears it, and finds the source on the target's bus.
#[laravel::test(app = app::<WORKS>)]
async fn a_restarted_hub_finds_a_source_that_stopped_unheard(app: Application) {
    let s = state(&app).await;
    let op = left_behind(&s).await;
    let _source = LiveBus::down(&s, "10.44.0.2").await;
    let mut target = LiveBus::down(&s, "10.44.0.5").await;
    target.start().await;
    laravel::task::spawn(bus_link::follow((*s).clone()));
    let came = Came::default();
    let (done, _agent) = within("the relocation", async {
        operations::resume(&s).await.unwrap();
        tokio::join!(
            operations::wait_settled(&s, op.id, LIMIT),
            follows(&s, &target, &came)
        )
    })
    .await;
    let done = done.unwrap();
    assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
    assert_eq!(holders().await, active("dst"));
    let sent = came.orders.lock().unwrap().clone();
    assert!(!sent.is_empty() && sent.iter().all(|(_, id)| *id == retires(&op)));
    assert!(orders(&s).is_empty());
}

/// The source stopped its bus, noted that, and lost its way to the target for longer than the Hub looks for it. The target's bus is
/// the only one left. It stays, and the role with it. Once the source is there, the Hub learns from its first order what became of
/// it, and a new request ends well with that.
#[laravel::test(app = app::<WORKS>)]
async fn the_last_bus_stays_until_a_lost_source_is_back(app: Application) {
    let s = state(&app).await;
    let mut live = live(&s, true).await;
    let (done, ()) = tokio::join!(relocates_slowly(&s), async {
        live.came.stopping.notified().await;
        live.source.stop().await;
    });
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "bus.source_unconfirmed", "{done}");
    assert_eq!(holders().await, active("dst"));
    usable(&s, "10.44.0.5").await;
    let gone = |orders: Vec<String>| orders.iter().any(|order| order == "dst role.remove");
    assert!(
        !gone(orders(&s)) && !gone(live.came.names()),
        "the target's bus stays"
    );
    let now = Utc::now();
    let unfinished = async || {
        db::order_transports::unfinished_on("src", now)
            .await
            .unwrap()
    };
    assert_eq!(
        unfinished().await,
        1,
        "nobody knows what became of the order"
    );

    // It is back, and its journal has the first order.
    let _agent = serves(&s, &live.target, "src", false, &live.came).await;
    let again = within("the next relocation", relocate(&s, "src")).await;
    assert_eq!(again["status"], "succeeded", "{again}");
    assert_eq!(again["result"]["source"]["removed"], true, "{again}");
    assert_eq!(holders().await, active("dst"));
    assert_eq!(unfinished().await, 0);
    let came = live.came.orders.lock().unwrap().clone();
    let first = &came
        .iter()
        .find(|(name, _)| name == "src role.remove")
        .unwrap()
        .1;
    assert!(first.starts_with(done["id"].as_str().unwrap()));
    assert!(
        came.iter()
            .all(|(name, id)| name != "src role.remove" || id == first),
        "{came:?}"
    );
    assert!(!gone(orders(&s)) && !gone(live.came.names()));
}

/// A source on NATS cannot say that its bus stopped, nor start it again. Nobody knows whether it runs, so the target's bus stays.
#[laravel::test(app = app::<BROKEN>)]
async fn a_source_that_is_not_back_leaves_the_bus_to_the_target(app: Application) {
    let s = state(&app).await;
    holds(&s, "src").await;
    let done = relocate(&s, "src").await;
    assert_eq!(done["error_code"], "bus.service_failed", "{done}");
    assert!(
        done["error"]
            .as_str()
            .unwrap()
            .contains("bus.source_not_restored"),
        "{done}"
    );
    assert_eq!(holders().await, active("dst"));
    assert_eq!(
        orders(&s),
        ["dst role.add", "src role.remove", "src role.add"]
    );
    // A new request goes on with the source alone.
    let again = relocate(&s, "src").await;
    assert_eq!(again["error_code"], "bus.service_failed", "{again}");
    assert_eq!(holders().await, active("dst"));
    assert_eq!(orders(&s)[3..], ["src role.remove"]);
}

/// Without another bus the node could never answer, nor get another order. So nothing is stopped, and the request says why at
/// once.
#[laravel::test(app = app::<WORKS>)]
async fn a_node_on_nothing_but_its_own_bus_keeps_it(app: Application) {
    let s = state(&app).await;
    let live = live(&s, true).await;
    let path = "/api/v1/nodes/src/roles/bus";
    let (_, reply) = call(&s, Method::DELETE, path, Some(json!({"force": true}))).await;
    let id = reply["data"]["id"].as_str().unwrap();
    let done = within("the removal", finished(&s, id)).await;
    assert_eq!(done["error_code"], "bus.node_not_on_nats", "{done}");
    assert_eq!(holders().await, active("src"));
    assert!(live.came.names().is_empty());
    assert!(orders(&s).is_empty());
}

/// Somebody asks for strict access to the target after its bus runs and before the source stopped its own. The switch comes once the fleet
/// is on the target's.
#[laravel::test(app = app::<WORKS>)]
async fn a_switch_of_the_target_waits_until_the_source_stopped_its_bus(app: Application) {
    let s = state(&app).await;
    holds(&s, "src").await;
    let agent = s.bus.agent().unwrap();
    db::set_nats_key("dst", "synthetic-dst").await.unwrap();
    db::record_seal_key("dst", &agent.seal_key("dst"))
        .await
        .unwrap();
    agent.keep_firewall("dst", fake::Node::default());
    let known = s.node_states.known_roles("dst");
    fake::make_switchable(&s, "dst").await;
    let mut both = s.node_states.known_roles("dst");
    both.known_roles = known.known_roles;
    s.node_states.record_known_roles("dst", both);
    agent.hold_kind(action::ROLE_REMOVE);
    let (status, reply) = request(&s, "dst", "src").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    let switch = fake::ask_for_strict(&s, "dst").await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!switch.began());
    s.bus.release_held();
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
}

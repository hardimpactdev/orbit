//! `bus` relocation against the fake agent: the one row that moves at the cutover, the target's config in its order, a target
//! that does not start or a source that does not stop, either of which leaves the source in charge until a new request moves
//! the bus, the Hub's own agentless node as the source, and the targets refused before anything is recorded.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::bus_role::BusRole;
use orbit_proto::server_binary::BinaryPin;
use orbit_proto::state::KnownRoles;
use orbit_proto::{ActionError, action};
use serde_json::{Value, json};

use crate::api::tests::{SERVING_NODE, TestState, call, finished, state};
use crate::bus::fake::Agent;
use crate::{AppState, db};

const WORKS: u8 = 0;
const NEVER_STARTS: u8 = 1;
const STAYS_ONCE: u8 = 2;
const NO_BUILD: u8 = 3;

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
        let agent = Agent::new_with_node(move |_, kind, _| match kind {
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

async fn fleet(s: &TestState, holder: &str) {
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
    fleet(&s, "src").await;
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
    fleet(&s, "src").await;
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
    fleet(&s, "src").await;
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
    fleet(&s, "src").await;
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

/// The Hub is not root: its host lets it run exactly the command that stops the bus beside it. Refused, it keeps that bus.
#[laravel::test(app = app::<WORKS>)]
async fn the_hub_stops_the_bus_beside_it_with_the_one_command_its_host_allows(app: Application) {
    let s = state(&app).await;
    fleet(&s, SERVING_NODE).await;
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
    fleet(&s, "src").await;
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
    fleet(&s, "src").await;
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

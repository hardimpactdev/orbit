//! `bus` relocation against the fake agent: one `active` holder at every commit, the target's config in its order, a target
//! that does not start and leaves the source in charge, and a source that fails to stop and is retired by a new request.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_bus_client::Client;
use orbit_bus_client::client::Serving;
use orbit_bus_proto::{fleet, order};
use orbit_proto::bus_role::BusRole;
use orbit_proto::node_key::NodeKey;
use orbit_proto::{ActionError, ActionResult, action};
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, state};
use crate::bus::fake::Agent;
use crate::{AppState, db, live_bus::LiveBus};

const WORKS: u8 = 0;
const NEVER_STARTS: u8 = 1;
const STAYS_ONCE: u8 = 2;

fn app<const MODE: u8>() -> Application {
    crate::app::testing_with(|state| {
        let removes = AtomicUsize::new(0);
        let agent = Agent::new_with_node(move |_, kind, _| match kind {
            action::ROLE_ADD if MODE == NEVER_STARTS => Err(ActionError::coded(
                "bus.binary_missing",
                "no build is installed",
            )),
            action::ROLE_REMOVE
                if MODE == STAYS_ONCE && removes.fetch_add(1, Ordering::Relaxed) == 0 =>
            {
                Err(ActionError::coded("bus.stop_failed", "it still runs"))
            }
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(crate::bus::Bus::new().with_agent(agent));
    })
}

async fn online(s: &TestState, name: &str, address: &str, roles: &[&str]) {
    let now = Utc::now();
    db::insert_node(name, name, &[], now).await.unwrap();
    db::record_seal_key(name, &s.bus.agent().unwrap().seal_key(name))
        .await
        .unwrap();
    crate::presence::test_seen(name, "0.1.0", now)
        .await
        .unwrap();
    db::vpn::set_wireguard_ip(name, Some(address.parse().unwrap()))
        .await
        .unwrap();
    for role in roles {
        db::set_role(name, role, "active", now).await.unwrap();
    }
}

async fn fleet(s: &TestState) {
    online(s, "src", "10.44.0.1", &["bus"]).await;
    online(s, "dst", "10.44.0.5", &[]).await;
}

async fn relocate(s: &TestState) -> Value {
    let (status, reply) = call(
        s,
        Method::POST,
        "/api/v1/nodes/dst/roles/bus/relocate",
        Some(json!({"force": true, "from": "src"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    finished(s, reply["data"]["id"].as_str().unwrap()).await
}

async fn holders() -> [Option<String>; 2] {
    let role = async |node| db::get_role(node, "bus").await.unwrap().map(|r| r.status);
    [role("src").await, role("dst").await]
}

fn orders(s: &TestState) -> Vec<String> {
    let runs = s.bus.agent().unwrap().runs();
    runs.iter()
        .map(|run| format!("{} {}", run.node, run.kind))
        .collect()
}

#[laravel::test(app = app::<WORKS>)]
async fn the_target_starts_then_holds_the_role_and_the_source_stops(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let mut moved = s.bus_moved.subscribe();
    let done = relocate(&s).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(orders(&s), ["dst role.add", "src role.remove"]);
    assert_eq!(holders().await, [None, Some("active".into())]);
    assert!(moved.has_changed().unwrap(), "the Hub follows the bus");
    moved.mark_unchanged();
    let endpoint = orbit_hub_core::bus_link::endpoint(&s)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(endpoint.to_string(), "quic://10.44.0.5:4470");

    // The server's key is in the target's order, and in no record.
    let params = &s.bus.agent().unwrap().runs()[0].params;
    let role: BusRole = serde_json::from_value(params["bus"].clone()).unwrap();
    assert_eq!(role.server.listen.to_string(), "10.44.0.5:4470");
    crate::api::tests::assert_operations_hold_none_of(&[&role.server.key.0]).await;
}

#[laravel::test(app = app::<NEVER_STARTS>)]
async fn a_target_that_does_not_start_leaves_the_source_in_charge(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let done = relocate(&s).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "bus.binary_missing");
    assert_eq!(orders(&s), ["dst role.add", "dst role.remove"]);
    assert_eq!(holders().await, [Some("active".into()), None]);
    assert!(!s.bus_moved.subscribe().has_changed().unwrap());
}

#[laravel::test(app = app::<STAYS_ONCE>)]
async fn a_source_that_does_not_stop_is_retired_by_the_next_request(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let done = relocate(&s).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(
        holders().await,
        [Some("failed".into()), Some("active".into())]
    );
    let done = relocate(&s).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        orders(&s),
        ["dst role.add", "src role.remove", "src role.remove"]
    );
    assert_eq!(holders().await, [None, Some("active".into())]);
}

const LIMIT: Duration = Duration::from_secs(15);

/// The agent of `node` on `live`. It carries out every order, and notes those about roles.
async fn agent(
    live: &LiveBus,
    s: &AppState,
    node: &'static str,
    key: &NodeKey,
    taken: &Arc<Mutex<Vec<String>>>,
) -> (Client, Serving) {
    let client = live.node(s, node, key).await;
    let hub = db::hub_key::signing_key().await.unwrap().verifying_key();
    let (taken, address) = (Arc::clone(taken), live.endpoint());
    let subject = fleet::to_node(node, fleet::ORDER);
    let serve = client.serve_calls(&subject, move |request| {
        let now = Utc::now().timestamp();
        let order = order::Order::verify(&request.payload, &hub.to_bytes(), node, now).unwrap();
        if order.kind.starts_with("role.") {
            let note = format!("{node} {} over {address}", order.kind);
            taken.lock().unwrap().push(note);
        }
        async {
            let result = ActionResult::success(uuid::Uuid::nil(), json!({}));
            Ok(serde_json::to_vec(&result).unwrap().into())
        }
    });
    let serving = tokio::time::timeout(LIMIT, serve).await.unwrap().unwrap();
    (client, serving)
}

/// Two real buses. The source reaches the target's bus and is gone again: it counts as online there for a while, and nobody
/// could tell it to stop. Its bus stops only once it is back.
#[laravel::test(app = crate::app::testing)]
async fn a_source_that_only_counts_as_online_is_not_retired(app: Application) {
    let test = state(&app).await;
    let s: AppState = (*test).clone();
    let [from, to] = [LiveBus::alone().await, LiveBus::alone().await];
    let mut keys = Vec::new();
    for (node, address, live) in [("src", "10.44.0.1", &from), ("dst", "10.44.0.5", &to)] {
        s.bus.listens(address, live.endpoint());
        db::insert_node(node, node, &[], Utc::now()).await.unwrap();
        db::access::set_address(node, Some(address)).await.unwrap();
        let key = NodeKey::generate().unwrap();
        db::set_node_key(node, &key.public()).await.unwrap();
        db::record_seal_key(node, "seal").await.unwrap();
        db::record_version(node, "0.1.0").await.unwrap();
        keys.push(key);
    }
    db::set_role("src", "bus", "active", Utc::now())
        .await
        .unwrap();
    let (ready, known) = tokio::sync::oneshot::channel();
    laravel::task::spawn(orbit_hub_core::bus_link::follow(s.clone(), ready));
    tokio::time::timeout(LIMIT, known).await.unwrap().unwrap();
    let taken = Arc::default();
    let _src = agent(&from, &s, "src", &keys[0], &taken).await;
    let _dst = agent(&from, &s, "dst", &keys[1], &taken).await;
    let until = async |what: &str, check: &dyn Fn() -> bool| {
        let held = async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let held = tokio::time::timeout(LIMIT, held).await;
        assert!(held.is_ok(), "never happened: {what}");
    };
    until("both nodes are online", &|| {
        s.presence.is_online("src") && s.presence.is_online("dst")
    })
    .await;

    let (status, reply) = call(
        &test,
        Method::POST,
        "/api/v1/nodes/dst/roles/bus/relocate",
        Some(json!({"force": true, "from": "src"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let operation = reply["data"]["id"].as_str().unwrap();
    // The Hub is on the target's bus once that lets the nodes in.
    let (src, serving) = agent(&to, &s, "src", &keys[0], &taken).await;
    drop(serving);
    src.close().await;
    let _dst_moved = agent(&to, &s, "dst", &keys[1], &taken).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(s.presence.is_online("src") && s.presence.is_online("dst"));
    let bus = s.bus.client().unwrap().inspect().await.unwrap();
    assert_eq!(bus.nodes_online, ["dst", "src"]);
    assert!(!orbit_hub_core::bus_link::met(&s, &["dst", "src"]).await);
    let first = format!("dst role.add over {}", from.endpoint());
    assert_eq!(*taken.lock().unwrap(), [&*first]);
    assert_eq!(
        holders().await,
        [Some("removing".into()), Some("active".into())]
    );

    let _src_moved = agent(&to, &s, "src", &keys[0], &taken).await;
    let done = finished(&test, operation).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let last = format!("src role.remove over {}", to.endpoint());
    assert_eq!(*taken.lock().unwrap(), [first, last]);
    assert_eq!(holders().await, [None, Some("active".into())]);
}

/// The Hub is not root. Its host lets it run exactly what stops the bus beside it.
#[test]
fn the_hubs_host_allows_the_command_that_stops_its_bus() {
    let script = include_str!("../../../../../dev/fanout/orbit-runtime-refresh");
    let command = super::stop_command("orbit-bus.service").join(" ");
    let rule = format!("\"orbit-hub ALL=(root) NOPASSWD: {command}\"");
    assert!(script.contains(&rule), "{rule}");
}

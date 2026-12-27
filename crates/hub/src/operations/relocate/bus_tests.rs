//! `bus` relocation against the fake agent: one `active` holder at every commit, the target's config in its order, a target
//! that does not start and leaves the source in charge, and a source that fails to stop and is retired by a new request.

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::bus_role::BusRole;
use orbit_proto::{ActionError, action};
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, state};
use crate::bus::fake::Agent;
use crate::db;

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

//! `/api/v1/realtime` beside a real message bus: NATS clients read what they always did, and the bus joins it only while it
//! can be used. Live logs and notices for the nodes and apps that are on it.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{BodyDataStream, Bytes};

use axum::http::StatusCode;
use chrono::Utc;
use futures::StreamExt as _;
use laravel::Application;
use laravel::testing::MakesHttpRequests;
use orbit_bus_client::client::{Delivery, Event, Feed, Serving};
use orbit_bus_client::link::STREAM_WINDOW;
use orbit_bus_client::{Client, Credentials};
use orbit_bus_proto::{Refusal, fleet};
use orbit_hub_core::logs::{MAX_FOLLOWS, MAX_NODE_FOLLOWS, RENEW, follow};
use serde_json::{Value, json};

use crate::api::tests::{SERVING_IP, SERVING_NODE, state};
use crate::live_bus::{LiveBus, eventually, identity};
use crate::{AppState, bus_link, db, operations};

const LIMIT: Duration = Duration::from_secs(20);
const LAPTOP: [u8; 4] = [10, 44, 0, 13];
const BUS: &str = "10.44.0.21";

fn with_access_hook() -> Application {
    crate::app::testing_with(|state| *state = crate::app::with_realtime_access_hook(state.clone()))
}

/// As if every other service, NATS among them, had ended the access.
fn with_bus_hook() -> Application {
    crate::app::testing_with(|state| {
        state.access_hooks =
            std::sync::Arc::new(vec![std::sync::Arc::new(bus_link::AccessRemoval)]);
    })
}

/// An agent on NATS takes every order.
fn with_nats_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
        let nats = crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix);
        state.bus = Arc::new(nats.with_agent(agent));
    })
}

async fn show(app: &Application) -> Value {
    let response = app.get("/api/v1/realtime").with_ip(SERVING_IP).await;
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
    let shown: Value = response.json();
    assert_eq!(shown["data"]["subject"], "orbit.events.>");
    assert_eq!(shown["data"]["subjects"]["fleet"], "orbit.events.>");
    shown["data"].clone()
}

/// A grant for `peer`, whose NATS token the callout takes, and its ticket for the bus.
async fn grant(app: &Application, s: &AppState, peer: [u8; 4], node: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    let response = app.post("/api/v1/realtime/auth").with_ip(peer).await;
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
    let body: Value = response.json();
    let grant = body["data"].as_object().unwrap();
    let (token, expires_at) = (&grant["token"], grant["expires_at"].as_i64().unwrap());
    let token = token.as_str().unwrap();
    let peer = std::net::Ipv4Addr::from(peer).into();
    let id = crate::db::node_ids::require(node).await.unwrap();
    assert!(crate::nats_auth::test_realtime_grant(s, token, peer, id, expires_at).await);
    let ticket = grant.get("ticket");
    assert_eq!(grant.len(), 2 + usize::from(ticket.is_some()));
    ticket.map(|ticket| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(ticket.as_str().unwrap())
            .unwrap()
    })
}

/// Removes the grant of `node` to the Hub. Answers where that is not finished: always at NATS, as no server of it runs in
/// these tests.
async fn remove(app: &Application, node: &str) -> Vec<String> {
    let path = format!("/api/v1/nodes/{SERVING_NODE}/access/{node}");
    let removed = app.delete(&path).with_ip(SERVING_IP).await;
    assert_eq!(removed.status(), StatusCode::BAD_GATEWAY);
    let body: Value = removed.json();
    assert_eq!(body["error"]["code"], "node_access.revoke_failed");
    let failures = body["error"]["details"]["failures"].as_array().unwrap();
    let kinds = failures.iter().map(|failure| {
        assert_eq!(failure["code"], "unreachable");
        failure["kind"].as_str().unwrap().to_owned()
    });
    kinds.collect()
}

fn keys(value: &Value) -> Vec<&String> {
    let mut keys: Vec<_> = value.as_object().unwrap().keys().collect();
    keys.sort();
    keys
}

/// `docs/openapi.json` and the fixture Conn shares name what the Hub answers with a bus.
fn documented(bus: &Value) {
    let document: Value =
        serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
    let info = &document["components"]["schemas"]["RealtimeInfo"];
    // Conn reads a Hub from before the bus with the same types.
    assert!(!info["required"].as_array().unwrap().contains(&json!("bus")));
    let schema = &info["properties"]["bus"];
    assert_eq!(schema["type"], json!(["object", "null"]));
    assert_eq!(keys(&schema["properties"]), keys(bus));
    let data = document["paths"]["/api/v1/realtime/auth"]["post"]["responses"]["200"]
        .pointer("/content/application~1json/schema/properties/data")
        .unwrap();
    assert_eq!(data["required"], json!(["token", "expires_at"]));
    let fixture: Value =
        serde_json::from_str(include_str!("../../../../contracts/realtime-auth.json")).unwrap();
    let shared = keys(&fixture["ticket_grant"]["answer"]["data"]);
    assert_eq!(shared, ["expires_at", "ticket", "token"]);
    let properties = keys(&data["properties"]);
    assert!(shared.iter().all(|field| properties.contains(field)));
}

async fn until(s: &AppState, usable: bool) {
    let reached = async {
        while bus_link::usable(s).await.is_some() != usable {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(LIMIT, reached).await.unwrap();
}

async fn holder() {
    let now = Utc::now();
    db::insert_node("holder", "holder", &[], now).await.unwrap();
    db::access::set_address("holder", Some(BUS)).await.unwrap();
    db::set_role("holder", "bus", "active", now).await.unwrap();
}

/// A fleet whose bus is not up, and one whose bus goes down, is served by NATS as one without a bus.
#[laravel::test(app = with_access_hook)]
async fn realtime_names_the_bus_only_while_it_can_be_used(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let serving = SERVING_IP.octets();
    assert_eq!(show(&app).await.get("bus"), Some(&Value::Null));
    assert_eq!(grant(&app, &s, serving, SERVING_NODE).await, None);

    let mut bus = LiveBus::down(&s, BUS).await;
    holder().await;
    laravel::task::spawn(bus_link::follow(s.clone()));
    let began = std::time::Instant::now();
    let health = app.get("/health").with_ip(SERVING_IP).await;
    assert_eq!(health.status(), StatusCode::OK, "{}", health.text());
    assert_eq!(show(&app).await.get("bus"), Some(&Value::Null));
    assert_eq!(grant(&app, &s, serving, SERVING_NODE).await, None);
    assert!(began.elapsed() < Duration::from_secs(1), "it held up");

    for _ in 0..2 {
        bus.start().await;
        until(&s, true).await;
        let root = db::pki::root_certificate().await.unwrap();
        let endpoint = format!("quic://{BUS}:4470");
        let found = json!({"endpoints": [endpoint], "root": root, "subject": "conn.events"});
        assert_eq!(show(&app).await["bus"], found);
        documented(&found);
        let ticket = grant(&app, &s, serving, SERVING_NODE).await.unwrap();
        let client = bus.dial(Credentials::Ticket(ticket));
        tokio::time::timeout(LIMIT, client.connected())
            .await
            .unwrap();

        bus.stop().await;
        until(&s, false).await;
        assert_eq!(show(&app).await.get("bus"), Some(&Value::Null));
        assert_eq!(grant(&app, &s, serving, SERVING_NODE).await, None);
    }
}

/// The bus is up, and nobody can sign a ticket or say who asked: the grant is for NATS alone.
#[laravel::test(app = with_access_hook)]
async fn a_grant_without_a_ticket_still_counts_for_nats(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    db::access::insert_operator_node("laptop", "10.44.0.13", "macos", Utc::now())
        .await
        .unwrap();
    let mut bus = LiveBus::down(&s, BUS).await;
    holder().await;
    bus.start().await;
    laravel::task::spawn(bus_link::follow(s.clone()));
    until(&s, true).await;

    // The route tells the bus of the grant before it answers.
    let path = format!("/api/v1/nodes/{SERVING_NODE}/access/laptop");
    let added = app.put(&path).with_ip(SERVING_IP).await;
    assert_eq!(added.status(), StatusCode::OK, "{}", added.text());
    assert!(grant(&app, &s, LAPTOP, "laptop").await.is_some());

    // A VPN hub that did not confirm its peers may still let a former machine in at this address.
    let settings = |statement: &'static str| async move {
        db::sql(statement).unwrap().statement().await.unwrap();
    };
    settings(
        "INSERT INTO vpn (id, address, listen_port, domain, imported_domains, updated_at)
         VALUES (1, '10.44.0.1/24', 51820, 'orbit', '[]', '2026-01-01T00:00:00Z')",
    )
    .await;
    assert_eq!(grant(&app, &s, LAPTOP, "laptop").await, None);
    settings("DELETE FROM vpn").await;
    assert!(grant(&app, &s, LAPTOP, "laptop").await.is_some());

    // While a change of the node's access runs. The callout takes no token either then, so only the answer counts.
    let changing = s.locks.claim_revoking(["laptop"]).await.unwrap();
    let began = std::time::Instant::now();
    let response = app.post("/api/v1/realtime/auth").with_ip(LAPTOP).await;
    assert!(began.elapsed() < Duration::from_secs(1), "it held up");
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
    assert_eq!(keys(&response.json()["data"]), ["expires_at", "token"]);
    drop(changing);

    // Another machine has the node's identity, and the bus has not heard of it: its ticket would not count.
    db::node_settings::set_wireguard_key("laptop", "another machine's")
        .await
        .unwrap();
    assert_eq!(grant(&app, &s, LAPTOP, "laptop").await, None);
    bus_link::sync(&s).await.unwrap();
    assert!(grant(&app, &s, LAPTOP, "laptop").await.is_some());

    // The Hub's key cannot be read.
    settings("ALTER TABLE hub_signing_key RENAME TO away").await;
    assert_eq!(grant(&app, &s, LAPTOP, "laptop").await, None);
    settings("ALTER TABLE away RENAME TO hub_signing_key").await;

    // The fleet's root is replaced. The bus runs under the former one until its node converges.
    crate::pki::generate(true).await.unwrap();
    assert_eq!(show(&app).await.get("bus"), Some(&Value::Null));
    assert_eq!(grant(&app, &s, LAPTOP, "laptop").await, None);
    bus.converge().await;
    until(&s, true).await;
    let root = db::pki::root_certificate().await.unwrap();
    assert_eq!(show(&app).await["bus"]["root"], json!(root));
    let ticket = grant(&app, &s, LAPTOP, "laptop").await.unwrap();

    // The grant's end cuts the app off, and its ticket counts no more.
    let client = bus.dial(Credentials::Ticket(ticket.clone()));
    tokio::time::timeout(LIMIT, client.connected())
        .await
        .unwrap();
    assert_eq!(remove(&app, "laptop").await, ["nats"], "the bus did");
    let mut status = client.status();
    let cut = status.wait_for(|now| now.connected.is_none());
    tokio::time::timeout(LIMIT, cut).await.unwrap().unwrap();
    let again = bus.dial(Credentials::Ticket(ticket));
    let let_in = tokio::time::timeout(Duration::from_millis(500), again.connected()).await;
    assert!(let_in.is_err());
}

/// The Hub loses the network to a bus that runs on, with an app on it. The bus lets the app stay and its ticket in, so the
/// removal of its grant is not finished before the Hub is back.
#[laravel::test(app = with_access_hook)]
async fn a_grant_removed_away_from_a_running_bus_is_not_done_until_the_bus_knows(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let phone = [10, 44, 0, 14];
    for (node, address) in [("laptop", "10.44.0.13"), ("phone", "10.44.0.14")] {
        db::access::insert_operator_node(node, address, "macos", Utc::now())
            .await
            .unwrap();
        db::access::add_grant(node, SERVING_NODE, Utc::now())
            .await
            .unwrap();
    }
    let mut bus = LiveBus::down(&s, BUS).await;
    holder().await;
    bus.start().await;
    laravel::task::spawn(bus_link::follow(s.clone()));
    until(&s, true).await;
    let ticket = grant(&app, &s, LAPTOP, "laptop").await.unwrap();
    let client = bus.dial(Credentials::Ticket(ticket.clone()));
    tokio::time::timeout(LIMIT, client.connected())
        .await
        .unwrap();

    let old = ticket.clone();
    // The Hub has not noticed yet when the first removal begins, and has at the second.
    bus.reachable(false);
    assert_eq!(remove(&app, "laptop").await, ["nats", "bus"]);
    until(&s, false).await;
    assert_eq!(remove(&app, "laptop").await, ["nats", "bus"]);
    assert!(client.status().borrow().connected.is_some());
    let again = bus.dial(Credentials::Ticket(ticket.clone()));
    tokio::time::timeout(LIMIT, again.connected())
        .await
        .unwrap();
    // NATS serves the fleet meanwhile, and whoever never got a ticket has nothing to lose on the bus.
    let health = app.get("/health").with_ip(SERVING_IP).await;
    assert_eq!(health.status(), StatusCode::OK, "{}", health.text());
    assert_eq!(show(&app).await.get("bus"), Some(&Value::Null));
    assert_eq!(grant(&app, &s, phone, "phone").await, None);
    assert_eq!(remove(&app, "phone").await, ["nats"]);

    bus.reachable(true);
    until(&s, true).await;
    for client in [client, again, bus.dial(Credentials::Ticket(ticket))] {
        let mut status = client.status();
        let cut = status.wait_for(|now| now.connected.is_none());
        tokio::time::timeout(LIMIT, cut).await.unwrap().unwrap();
        let back = tokio::time::timeout(Duration::from_millis(500), client.connected()).await;
        assert!(back.is_err());
    }
    assert_eq!(remove(&app, "laptop").await, ["nats"]);
    // A new grant brings no old ticket back.
    let path = format!("/api/v1/nodes/{SERVING_NODE}/access/laptop");
    let added = app.put(&path).with_ip(SERVING_IP).await;
    assert_eq!(added.status(), StatusCode::OK, "{}", added.text());
    let former = bus.dial(Credentials::Ticket(old));
    let let_in = tokio::time::timeout(Duration::from_millis(500), former.connected()).await;
    assert!(let_in.is_err());
    assert_eq!(remove(&app, "laptop").await, ["nats"]);
    // The bus confirmed that, and keeps it while the Hub is away again.
    bus.reachable(false);
    until(&s, false).await;
    assert_eq!(remove(&app, "laptop").await, ["nats"]);
}

/// The only holder is lost with its machine, or only out of the Hub's reach. Its forced offline removal ends its role, and
/// another node takes over with the whole list. An app that the former bus may still serve is no secret.
#[laravel::test(app = with_bus_hook)]
async fn a_lost_holder_is_removed_and_replaced(app: Application) {
    use orbit_proto::node_key::{Certify, NodeKey};
    let s: AppState = (*state(&app).await).clone();
    db::access::insert_operator_node("laptop", "10.44.0.13", "macos", Utc::now())
        .await
        .unwrap();
    db::access::add_grant("laptop", SERVING_NODE, Utc::now())
        .await
        .unwrap();
    let mut lost = LiveBus::down(&s, BUS).await;
    holder().await;
    lost.start().await;
    laravel::task::spawn(bus_link::follow(s.clone()));
    until(&s, true).await;
    // Its agent has a certificate for its own bus, and its person's app a ticket.
    let key = NodeKey::generate().unwrap();
    db::set_nats_key("holder", &key.public()).await.unwrap();
    let own = rcgen::KeyPair::generate().unwrap().public_key_pem();
    let request = Certify::sign(
        &key,
        &identity("holder").await,
        &own,
        Utc::now().timestamp(),
    );
    let certified = app
        .post("/api/v1/nodes/bus-certificate")
        .with_ip([10, 44, 0, 21])
        .json(serde_json::to_value(&request).unwrap())
        .await;
    assert_eq!(certified.status(), StatusCode::OK, "{}", certified.text());
    let document: Value =
        serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
    let answers = &document["paths"]["/api/v1/nodes/bus-certificate"]["post"]["responses"];
    let documented = answers["200"]
        .pointer("/content/application~1json/schema/properties/data/properties")
        .unwrap();
    assert_eq!(keys(&certified.json()["data"]), keys(documented));
    db::access::add_grant("holder", SERVING_NODE, Utc::now())
        .await
        .unwrap();
    bus_link::sync(&s).await.unwrap();
    assert!(grant(&app, &s, [10, 44, 0, 21], "holder").await.is_some());
    let ticket = grant(&app, &s, LAPTOP, "laptop").await.unwrap();
    let client = lost.dial(Credentials::Ticket(ticket));
    tokio::time::timeout(LIMIT, client.connected())
        .await
        .unwrap();

    lost.reachable(false);
    until(&s, false).await;
    let retire = async || {
        app.delete("/api/v1/nodes/holder")
            .with_ip(SERVING_IP)
            .json(json!({"offline": true, "force": true}))
            .await
    };
    // The lost bus may still have the holder's own app, but not for longer than its ticket.
    let waits = retire().await;
    assert_eq!(waits.status(), StatusCode::BAD_GATEWAY);
    let refused: Value = waits.json();
    assert_eq!(refused["error"]["code"], "node_access.revoke_failed");
    assert!(db::get_node("holder").await.unwrap().is_some());
    db::sql("UPDATE bus_tickets SET until = 0 WHERE node = (SELECT id FROM nodes WHERE name = 'holder')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let removal = retire().await;
    assert_eq!(removal.status(), StatusCode::ACCEPTED, "{}", removal.text());
    let body: Value = removal.json();
    let operation = body["data"]["id"].as_str().unwrap();
    let done = crate::api::tests::finished(&state(&app).await, operation).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(db::get_node("holder").await.unwrap().is_none());

    let mut next = LiveBus::down(&s, "10.44.0.22").await;
    next.start().await;
    let now = Utc::now();
    db::insert_node("next", "next", &[], now).await.unwrap();
    db::access::set_address("next", Some("10.44.0.22"))
        .await
        .unwrap();
    db::set_role("next", "bus", "active", now).await.unwrap();
    until(&s, true).await;
    let endpoints = show(&app).await["bus"]["endpoints"].clone();
    assert_eq!(endpoints, json!(["quic://10.44.0.22:4470"]));
    let ticket = grant(&app, &s, LAPTOP, "laptop").await.unwrap();
    let there = next.dial(Credentials::Ticket(ticket.clone()));
    tokio::time::timeout(LIMIT, there.connected())
        .await
        .unwrap();

    // The former bus takes no ticket that is for the next, so nobody stays on it for long. It still has the app from before.
    let late = lost.dial(Credentials::Ticket(ticket));
    let let_in = tokio::time::timeout(Duration::from_millis(500), late.connected()).await;
    assert!(let_in.is_err());
    assert!(client.status().borrow().connected.is_some());
    assert_eq!(remove(&app, "laptop").await, ["bus"]);
    let mut status = there.status();
    let cut = status.wait_for(|now| now.connected.is_none());
    tokio::time::timeout(LIMIT, cut).await.unwrap().unwrap();
}

/// A device gets another name, and then another one. What was open on the bus under the former name is cut once the request
/// answers, and nothing is renamed while the Hub cannot reach the bus.
#[laravel::test(app = with_bus_hook)]
async fn a_renamed_device_leaves_the_bus_and_comes_back_as_itself(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    db::access::insert_operator_node("laptop", "10.44.0.13", "macos", Utc::now())
        .await
        .unwrap();
    db::access::add_grant("laptop", SERVING_NODE, Utc::now())
        .await
        .unwrap();
    let mut bus = LiveBus::down(&s, BUS).await;
    holder().await;
    bus.start().await;
    laravel::task::spawn(bus_link::follow(s.clone()));
    until(&s, true).await;
    let settings = async |node: &str, body: Value| {
        let path = format!("/api/v1/nodes/{node}");
        app.patch(&path).with_ip(SERVING_IP).json(body).await
    };
    // The connection it had is gone. The device is still itself, so its ticket lets it in again.
    let back = async |client: &orbit_bus_client::Client| {
        let mut status = client.status();
        let again = status.wait_for(|now| now.connected.is_some() && now.reconnect_count > 0);
        tokio::time::timeout(LIMIT, again).await.unwrap().unwrap();
    };
    let on = async |node: &str| {
        let ticket = grant(&app, &s, LAPTOP, node).await.unwrap();
        let client = bus.dial(Credentials::Ticket(ticket));
        tokio::time::timeout(LIMIT, client.connected())
            .await
            .unwrap();
        client
    };
    let first = on("laptop").await;
    let renamed = settings("laptop", json!({"name": "desk"})).await;
    assert_eq!(renamed.status(), StatusCode::OK, "{}", renamed.text());
    back(&first).await;

    // A ticket to its new name counts at once, not only when the Hub looks again.
    let second = on("desk").await;
    bus.reachable(false);
    let refused = settings("desk", json!({"name": "tower"})).await;
    assert_eq!(refused.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(refused.json()["error"]["code"], "node_access.revoke_failed");
    assert!(second.status().borrow().connected.is_some());
    assert!(db::get_node("desk").await.unwrap().is_some());
    bus.reachable(true);
    until(&s, true).await;
    let renamed = settings("desk", json!({"name": "tower"})).await;
    assert_eq!(renamed.status(), StatusCode::OK, "{}", renamed.text());
    back(&second).await;
}

/// A device is replaced by another one of the same name before the fleet has a bus. The Hub connects to the first holder at
/// once, and the new device gets its ticket with no other change.
#[laravel::test(app = with_bus_hook)]
async fn a_device_replaced_before_the_first_bus_gets_its_ticket(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    laravel::task::spawn(bus_link::follow(s.clone()));
    let path = format!("/api/v1/nodes/{SERVING_NODE}/access/laptop");
    for replaced in [false, true] {
        if replaced {
            let removal = app
                .delete("/api/v1/nodes/laptop")
                .with_ip(SERVING_IP)
                .json(json!({"offline": true, "force": true}))
                .await;
            assert_eq!(removal.status(), StatusCode::ACCEPTED, "{}", removal.text());
            let body: Value = removal.json();
            let operation = body["data"]["id"].as_str().unwrap();
            let done = crate::api::tests::finished(&state(&app).await, operation).await;
            assert_eq!(done["status"], "succeeded", "{done}");
        }
        let added = app
            .post("/api/v1/nodes")
            .with_ip(SERVING_IP)
            .json(json!({
                "name": "laptop", "agent": false, "platform": "macos", "wireguard_ip": "10.44.0.13",
            }))
            .await;
        assert_eq!(added.status(), StatusCode::CREATED, "{}", added.text());
        let granted = app.put(&path).with_ip(SERVING_IP).await;
        assert_eq!(granted.status(), StatusCode::OK, "{}", granted.text());
    }
    let mut bus = LiveBus::down(&s, BUS).await;
    bus.start().await;
    holder().await;
    until(&s, true).await;
    let ticket = grant(&app, &s, LAPTOP, "laptop").await.unwrap();
    let client = bus.dial(Credentials::Ticket(ticket));
    tokio::time::timeout(LIMIT, client.connected())
        .await
        .unwrap();
}

/// The certificate of a bus ends while the Hub is on it. An app could not trust the bus any more, so it is told of none until
/// the bus runs with another certificate.
#[laravel::test(app = with_bus_hook)]
async fn realtime_names_no_bus_whose_certificate_ended(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let serving = SERVING_IP.octets();
    let mut bus = LiveBus::down(&s, BUS).await;
    holder().await;
    bus.lasts(chrono::TimeDelta::seconds(8)).await;
    bus.start().await;
    laravel::task::spawn(bus_link::follow(s.clone()));
    until(&s, true).await;
    assert!(show(&app).await["bus"].is_object());
    let ticket = grant(&app, &s, serving, SERVING_NODE).await.unwrap();
    let client = bus.dial(Credentials::Ticket(ticket.clone()));
    tokio::time::timeout(LIMIT, client.connected())
        .await
        .unwrap();

    until(&s, false).await;
    assert!(client.status().borrow().connected.is_some(), "the bus runs");
    assert_eq!(show(&app).await.get("bus"), Some(&Value::Null));
    // TLS takes the certificate through its last second, in which the Hub names the bus no more.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let late = bus.dial(Credentials::Ticket(ticket));
    let let_in = tokio::time::timeout(Duration::from_millis(500), late.connected()).await;
    assert!(let_in.is_err());
    assert_eq!(show(&app).await.get("bus"), Some(&Value::Null));
    assert_eq!(grant(&app, &s, serving, SERVING_NODE).await, None);
    // The Hub is still on it, for what is revoked.
    let told = bus_link::sync(&s).await;
    assert!(matches!(told, Ok(bus_link::Told::Confirmed(_))), "{told:?}");

    bus.converge().await;
    until(&s, true).await;
    assert!(show(&app).await["bus"].is_object());
    let ticket = grant(&app, &s, serving, SERVING_NODE).await.unwrap();
    let client = bus.dial(Credentials::Ticket(ticket));
    tokio::time::timeout(LIMIT, client.connected())
        .await
        .unwrap();
}

/// The agent of a new node at `10.44.0.<n>`, which the bus reaches.
async fn agent(s: &AppState, bus: &LiveBus, node: &str, n: u8) -> Client {
    db::insert_node(node, node, &[], Utc::now()).await.unwrap();
    let address = format!("10.44.0.{n}");
    db::access::set_address(node, Some(&address)).await.unwrap();
    bus.join(s, node).await
}

/// Counts as one of the running logs until it is dropped.
struct Alive(Arc<AtomicUsize>);

impl Alive {
    fn new(running: &Arc<AtomicUsize>) -> Self {
        running.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(running))
    }
}

impl Drop for Alive {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Waits until `logs` logs run at their nodes.
async fn runs(running: &AtomicUsize, logs: usize) {
    eventually(async || running.load(Ordering::SeqCst) == logs).await;
}

/// Serves the logs of `node`: an empty frame, as every log starts, then `first`, and then nothing until the reader leaves. As
/// long as one is served it counts as `running`.
async fn quiet_logs(
    agent: &Client,
    node: &str,
    first: &str,
    running: &Arc<AtomicUsize>,
) -> Serving {
    let (running, first) = (Arc::clone(running), first.to_owned());
    let subject = fleet::to_node(&identity(node).await, fleet::LOG);
    let serving = agent.serve_logs(&subject, move |_, log| {
        let (alive, first) = (Alive::new(&running), first.clone());
        async move {
            let _alive = alive;
            let frame = json!({"event": "log.lines", "data": {"lines": [first]}});
            for part in [String::new(), frame.to_string()] {
                if log.send(part.into()).await.is_err() {
                    return Ok(());
                }
            }
            std::future::pending().await
        }
    });
    serving.await.unwrap()
}

async fn open(s: &AppState, node: &str, source: Value) -> BodyDataStream {
    let log = follow(s, node, source, 5, Vec::new(), "logs_failed").await;
    log.unwrap().into_body().into_data_stream()
}

/// The next frame of `log`; none at its end.
async fn frame(log: &mut BodyDataStream) -> Option<Value> {
    let next = tokio::time::timeout(LIMIT, log.next()).await;
    let line = next.expect("the log says nothing")?.unwrap();
    Some(serde_json::from_slice(&line).unwrap())
}

/// `process:logs` with `follow` opens one live log at the Process's node, and its lines reach the caller redacted. What the
/// node refuses is the answer of the request, without the secrets in it.
#[laravel::test(app = crate::app::testing)]
async fn a_followed_log_streams_from_its_node_on_the_bus(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let bus = LiveBus::serving(&s).await;
    let agent = agent(&s, &bus, "beast", 5).await;
    let id = orbit_hub_test_support::instance_on("beast", "shop", "laravel-app", "active").await;
    let created = app
        .post("/api/v1/processes")
        .with_ip(SERVING_IP)
        .json(
            json!({"target_type": "instance", "target_id": id, "name": "queue", "runtime": "systemd",
            "command": ["php", "artisan", "queue:work"]}),
        )
        .await;
    assert_eq!(created.status(), StatusCode::ACCEPTED, "{}", created.text());
    let created: Value = created.json();
    let process = created["data"]["input"]["process"].as_i64().unwrap();

    let asked: Arc<Mutex<Vec<Value>>> = Arc::default();
    let requests = Arc::clone(&asked);
    let _serving = agent
        .serve_logs(
            &fleet::to_node(&identity("beast").await, fleet::LOG),
            move |request, log| {
                let request: Value = serde_json::from_slice(&request.payload).unwrap();
                let mut requests = requests.lock().unwrap();
                let first = requests.is_empty();
                requests.push(request);
                async move {
                    if !first {
                        let said = "https://u:pw@host failed";
                        return Err(Refusal::new("log.source_failed", said));
                    }
                    let line = "TOKEN=synthetic-private-value";
                    for frame in [
                        String::new(),
                        json!({"event": "log.lines", "data": {"lines": [line]}}).to_string(),
                        json!({"event": "log.ended", "data": {"reason": "source_ended"}})
                            .to_string(),
                    ] {
                        log.send(frame.into()).await.unwrap();
                    }
                    Ok(())
                }
            },
        )
        .await
        .unwrap();
    let path = format!("/api/v1/processes/{process}/logs?follow=true&lines=5");
    let shown = app.get(&path).with_ip(SERVING_IP).await;
    assert_eq!(shown.status(), StatusCode::OK, "{}", shown.text());
    assert_eq!(shown.headers()["content-type"], "application/x-ndjson");
    let text = shown.text();
    assert!(!text.contains("synthetic-private-value"), "{text}");
    let frames = text.lines().map(serde_json::from_str);
    let frames: Vec<Value> = frames.collect::<Result<_, _>>().unwrap();
    assert_eq!(frames.len(), 2, "{text}");
    assert_eq!(frames[1]["event"], "log.ended");

    let refused = app.get(&path).with_ip(SERVING_IP).await;
    assert_eq!(refused.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(refused.json()["error"]["code"], "process.logs_failed");
    assert!(!refused.text().contains("u:pw"), "{}", refused.text());
    let source = json!({
        "type": "process", "process_id": process, "name": "queue",
        "instance_id": id, "production": false,
    });
    let expected = json!({"lines": 5, "source": source});
    assert_eq!(*asked.lock().unwrap(), [expected.clone(), expected]);
}

/// A log opens where its node is, and everything of it goes with its reader, its node or the bus. Nothing of a log on the bus
/// is ever asked for over NATS.
#[laravel::test(app = with_nats_agent)]
async fn a_live_log_ends_with_its_reader_its_node_or_the_bus(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let mut bus = LiveBus::serving(&s).await;
    let old = crate::presence::ConnId::new("test", 1);
    db::insert_node("old", "10.44.0.9", &[], Utc::now())
        .await
        .unwrap();
    let fake = Arc::clone(s.bus.agent().unwrap());
    db::record_seal_key("old", &fake.seal_key("old"))
        .await
        .unwrap();
    crate::presence::test_connect(&s, "old", old, Utc::now()).await;
    let running = Arc::new(AtomicUsize::new(0));
    let (a, b) = (agent(&s, &bus, "a", 5).await, agent(&s, &bus, "b", 6).await);
    let _a = quiet_logs(&a, "a", "from a", &running).await;
    let _b = quiet_logs(&b, "b", "from b", &running).await;

    // Each list of streams that a node got over NATS.
    let over_nats = || {
        let runs = fake.runs().into_iter();
        let applied = runs.filter(|run| run.kind == orbit_proto::action::LOG_STREAMS_APPLY);
        let lists = applied.map(|mut run| (run.node, run.params["streams"].take()));
        lists.collect::<Vec<_>>()
    };
    let old = identity("old").await;
    let nats_log = open(&s, "old", json!({})).await;
    let listed = s.log_streams.list(&old);
    assert_eq!(listed.len(), 1);
    let opened = ("old".to_owned(), json!(listed));
    assert_eq!(over_nats(), std::slice::from_ref(&opened));
    // The Hub forgets the stream first, and then tells the node. That order needs the Hub's one connection to its records, which is
    // taken here, so it is still to come when the stream is gone.
    db::transaction(async |_| {
        drop(nats_log);
        eventually(async || s.log_streams.list(&old).is_empty()).await;
        assert_eq!(over_nats(), std::slice::from_ref(&opened));
        Ok(())
    })
    .await
    .unwrap();
    let closed = ("old".to_owned(), json!([]));
    eventually(async || over_nats().last() == Some(&closed)).await;
    let nats_calls = over_nats();
    assert_eq!(nats_calls, [opened, closed]);

    let mut left = open(&s, "a", json!({})).await;
    let mut stays = open(&s, "b", json!({})).await;
    assert_eq!(
        frame(&mut left).await.unwrap()["data"]["lines"],
        json!(["from a"])
    );
    assert_eq!(
        frame(&mut stays).await.unwrap()["data"]["lines"],
        json!(["from b"])
    );
    runs(&running, 2).await;
    drop(left);
    runs(&running, 1).await;

    // A node that goes ends its logs with a last frame, and nobody else's.
    let mut gone = open(&s, "a", json!({})).await;
    frame(&mut gone).await.unwrap();
    runs(&running, 2).await;
    a.close().await;
    let ended = json!({"event": "log.ended", "data": {"reason": "source_unavailable"}});
    assert_eq!(frame(&mut gone).await.unwrap(), ended);
    assert_eq!(frame(&mut gone).await, None);
    runs(&running, 1).await;
    let more = tokio::time::timeout(Duration::from_millis(300), stays.next()).await;
    assert!(more.is_err(), "the other node's log goes on");

    // The bus stops, and then the network to it goes: every log on it ends, and none keeps its place.
    for stops in [true, false] {
        let mut logs = vec![stays];
        while logs.len() < MAX_NODE_FOLLOWS {
            let mut log = open(&s, "b", json!({})).await;
            frame(&mut log).await.unwrap();
            logs.push(log);
        }
        let full = follow(&s, "b", json!({}), 5, Vec::new(), "logs_failed").await;
        assert_eq!(full.unwrap_err().code, "log.limit");
        if stops {
            bus.stop().await;
        } else {
            bus.reachable(false);
        }
        for log in &mut logs {
            assert_eq!(frame(log).await.unwrap(), ended);
            assert_eq!(frame(log).await, None);
        }
        until(&s, false).await;
        if stops {
            bus.start().await;
        } else {
            bus.reachable(true);
        }
        runs(&running, 0).await;
        let on_bus = Some(crate::presence::Transport::Bus);
        eventually(async || s.presence.transport("b") == on_bus).await;
        // The node's service opens a moment after its connection.
        eventually(async || {
            let log = follow(&s, "b", json!({}), 5, Vec::new(), "logs_failed").await;
            log.is_ok()
        })
        .await;
        runs(&running, 0).await;
        stays = open(&s, "b", json!({})).await;
        frame(&mut stays).await.unwrap();
    }
    assert_eq!(over_nats(), nats_calls);
}

/// How much each log of [`full_logs`] sent, by the number its source has.
type Sent = Arc<[AtomicUsize; MAX_FOLLOWS]>;

/// Serves the logs of `node`, each as fast as it is taken, and answers its calls. A source of null is a quiet log: a short line
/// every 50 ms.
async fn full_logs(
    agent: &Client,
    node: &str,
    running: &Arc<AtomicUsize>,
    sent: &Sent,
) -> [Serving; 2] {
    let (running, sent) = (Arc::clone(running), Arc::clone(sent));
    let subject = fleet::to_node(&identity(node).await, fleet::LOG);
    let logs = agent.serve_logs(&subject, move |request, log| {
        let (alive, sent) = (Alive::new(&running), Arc::clone(&sent));
        async move {
            let _alive = alive;
            let request: Value = serde_json::from_slice(&request.payload).unwrap();
            let number = request["source"].as_u64();
            let number = number.map(|n| usize::try_from(n).unwrap());
            let line = "x".repeat(if number.is_some() { 60_000 } else { 1 });
            let frame = json!({"event": "log.lines", "data": {"lines": [line]}});
            let mut next = Bytes::new();
            loop {
                let size = next.len();
                if log.send(next).await.is_err() {
                    return Ok(());
                }
                match number {
                    Some(n) => drop(sent[n].fetch_add(size, Ordering::SeqCst)),
                    None => tokio::time::sleep(Duration::from_millis(50)).await,
                }
                next = frame.to_string().into();
            }
        }
    });
    let logs = logs.await.unwrap();
    let subject = fleet::to_node(&identity(node).await, fleet::RPC);
    let calls = agent.serve_calls(&subject, async |_| {
        Ok(json!({"ok": {"managers": []}}).to_string().into())
    });
    [logs, calls.await.unwrap()]
}

/// Opens the log `n` of `node` and reads a line now and then until `leave`. That is far less than the log has, so it stands still,
/// and is not lost however long that takes.
fn slow_reader(
    s: &AppState,
    node: &'static str,
    n: usize,
    leave: &Arc<AtomicBool>,
) -> impl Future<Output = BodyDataStream> + use<> {
    let (s, leave) = (s.clone(), Arc::clone(leave));
    let read = laravel::task::spawn(async move {
        let mut log = open(&s, node, json!(n)).await;
        while !leave.load(Ordering::SeqCst) {
            assert!(log.next().await.unwrap().is_ok());
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        log
    });
    async { read.await.unwrap() }
}

/// Waits until the logs `n` have all on their way that fits: to the bus, and from there to the Hub.
async fn full(sent: &Sent, logs: std::ops::Range<usize>) {
    let full = |sent: &AtomicUsize| sent.load(Ordering::SeqCst) >= 2 * STREAM_WINDOW;
    let all = async {
        while !sent[logs.clone()].iter().all(full) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(LIMIT * 3, all).await.unwrap();
}

/// Waits until none of the logs `sent` goes on, as everything on their way is full: more than one window each, so also the one
/// between the node and the bus.
async fn stands_still(sent: &[AtomicUsize]) {
    let now = || -> Vec<_> {
        sent.iter()
            .map(|sent| sent.load(Ordering::SeqCst))
            .collect()
    };
    let mut last = now();
    let still = async {
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let now = now();
            if now == last && now.iter().sum::<usize>() > 0 {
                return;
            }
            last = now;
        }
    };
    tokio::time::timeout(LIMIT, still).await.unwrap();
    let on_the_way: usize = now()
        .iter()
        .map(|sent| sent.saturating_sub(STREAM_WINDOW))
        .sum();
    println!("{} MiB wait between the node and the bus", on_the_way >> 20);
    assert!(
        on_the_way > sent.len().min(8) * STREAM_WINDOW / 2,
        "{:?}",
        now()
    );
}

/// One agent sends as many logs as it may over its one connection, on a bus with the limits of production. Nobody reads all but
/// one. That one goes on, and so do calls, and the room is there again once the readers left.
#[laravel::test(app = crate::app::testing)]
async fn the_logs_of_one_node_leave_room_on_its_connection(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let bus = LiveBus::serving(&s).await;
    let agent = agent(&s, &bus, "busy", 31).await;
    let (running, sent) = (Arc::default(), Sent::default());
    let _served = full_logs(&agent, "busy", &running, &sent).await;
    let stalled = MAX_NODE_FOLLOWS - 1;

    // More at once than there is room for: exactly the room is taken.
    let race = (0..MAX_FOLLOWS).map(|n| follow(&s, "busy", json!(n), 5, Vec::new(), "logs_failed"));
    let race = futures::future::join_all(race).await;
    let (taken, refused): (Vec<_>, Vec<_>) = race.into_iter().partition(Result::is_ok);
    assert_eq!(taken.len(), MAX_NODE_FOLLOWS);
    for refused in refused {
        assert_eq!(refused.unwrap_err().code, "log.limit");
    }
    runs(&running, MAX_NODE_FOLLOWS).await;
    drop(taken);
    runs(&running, 0).await;

    // The second time shows that the first one gave everything back.
    for _ in 0..2 {
        sent.iter().for_each(|sent| sent.store(0, Ordering::SeqCst));
        let mut unread = Vec::new();
        for n in 0..stalled {
            unread.push(open(&s, "busy", json!(n)).await);
        }
        stands_still(&sent[..stalled]).await;
        let mut healthy = open(&s, "busy", Value::Null).await;
        let over = follow(&s, "busy", json!(0), 5, Vec::new(), "logs_failed").await;
        assert_eq!(over.unwrap_err().code, "log.limit");
        for _ in 0..20 {
            let line = frame(&mut healthy).await.unwrap();
            assert_eq!(line["data"]["lines"], json!(["x"]));
            let scan = orbit_proto::rpc::ToolScan {};
            let answer = operations::call(&s, "busy", &scan);
            let answer = tokio::time::timeout(Duration::from_secs(4), answer).await;
            assert!(answer.expect("the call stands still too").is_ok());
        }
        let left = running.load(Ordering::SeqCst);
        assert_eq!(left, MAX_NODE_FOLLOWS, "an unread log ended before that");
        drop(unread);
        runs(&running, 1).await;
        drop(healthy);
        runs(&running, 0).await;
    }
}

/// An agent restarts on the bus alone while its logs on NATS are open: one that is read, one that nobody reads, and an order that
/// nobody answers any more. Both end soon, their list goes nowhere else, and the next log opens on the bus. A node that stays on
/// NATS notices nothing.
#[laravel::test(app = with_nats_agent)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_log_on_nats_ends_when_its_node_moves_to_the_bus(app: Application) {
    const APPLY: &str = orbit_proto::action::LOG_STREAMS_APPLY;
    let nats = crate::bus::test_nats::Nats::start().await;
    let mut s: AppState = (*state(&app).await).clone();
    s.nats = nats.connect().await;
    let bus = LiveBus::serving(&s).await;
    let fake = Arc::clone(s.bus.agent().unwrap());
    for (n, node) in (1..).zip(["moves", "stays"]) {
        db::insert_node(node, node, &[], Utc::now()).await.unwrap();
        let address = format!("10.44.0.{}", 30 + n);
        db::access::set_address(node, Some(&address)).await.unwrap();
        db::record_seal_key(node, &fake.seal_key(node))
            .await
            .unwrap();
        let connection = crate::presence::ConnId::new("test", n);
        crate::presence::test_connect(&s, node, connection, Utc::now()).await;
    }
    let applied = |node: &str| {
        let runs = fake.runs().into_iter();
        runs.filter(|run| run.kind == APPLY && run.node == node)
            .count()
    };
    let agent = nats.connect().await;
    let publish = async |node: &str, stream: &Value, lines: usize| {
        let stream = stream["id"].as_str().unwrap();
        let node = identity(node).await;
        let subject = orbit_proto::subject::log_stream(&s.subject_prefix, &node, stream);
        let frame = json!({"event": "log.lines", "data": {"stream": stream, "lines": ["one"]}});
        for _ in 0..lines {
            let frame = frame.to_string().into();
            agent.publish(subject.clone(), frame).await.unwrap();
        }
        agent.flush().await.unwrap();
    };
    let mut read = open(&s, "moves", json!({})).await;
    let first = s.log_streams.list(&identity("moves").await)[0].clone();
    let mut unread = open(&s, "moves", json!({})).await;
    let mut other = open(&s, "stays", json!({})).await;
    let others = s.log_streams.list(&identity("stays").await)[0].clone();
    s.nats.flush().await.unwrap();
    for stream in s.log_streams.list(&identity("moves").await) {
        // More than waits for a client.
        let lines = if stream == first { 1 } else { 200 };
        publish("moves", &stream, lines).await;
    }
    publish("stays", &others, 1).await;
    for log in [&mut read, &mut other] {
        assert_eq!(frame(log).await.unwrap()["data"]["lines"], json!(["one"]));
    }
    let before = applied("moves");
    eventually(async || applied("moves") > before && applied("stays") > 1).await;
    // The agent goes with an order it took.
    fake.hold_kind(APPLY);
    tokio::time::sleep(RENEW * 2).await;

    crate::presence::test_go_offline(&s, "moves", Utc::now()).await;
    let silent = tokio::time::timeout(Duration::from_millis(300), read.next()).await;
    assert!(silent.is_err(), "it may come back on NATS");
    let moved = bus.join(&s, "moves").await;
    let orders = Arc::new(AtomicUsize::new(0));
    let ordered = Arc::clone(&orders);
    let _orders = moved
        .serve_calls(
            &fleet::to_node(&identity("moves").await, fleet::ORDER),
            move |_| {
                ordered.fetch_add(1, Ordering::SeqCst);
                async { Err(Refusal::new("order.invalid", "no order is expected")) }
            },
        )
        .await
        .unwrap();
    let ended = frame(&mut read).await.unwrap();
    assert_eq!(ended["event"], "log.ended");
    assert_eq!(
        ended["data"],
        json!({"stream": first["id"], "reason": "source_unavailable"})
    );
    assert_eq!(frame(&mut read).await, None);
    assert!(
        s.log_streams.list(&identity("moves").await).is_empty(),
        "no viewer is left"
    );
    let mut lines = 0;
    while let Some(frame) = frame(&mut unread).await {
        lines += usize::from(frame["event"] == "log.lines");
    }
    assert!((64..200).contains(&lines), "{lines}");

    fake.hold(false);
    let left = applied("moves");
    s.bus.release_held();
    let stayed = applied("stays");
    eventually(async || applied("stays") > stayed + 2).await;
    assert_eq!(applied("moves"), left, "nobody renews it");
    assert_eq!(orders.load(Ordering::SeqCst), 0, "its list came to the bus");
    let running = Arc::default();
    let _logs = quiet_logs(&moved, "moves", "on the bus", &running).await;
    let mut next = open(&s, "moves", json!({})).await;
    assert_eq!(
        frame(&mut next).await.unwrap()["data"]["lines"],
        json!(["on the bus"])
    );
    publish("stays", &others, 1).await;
    assert_eq!(
        frame(&mut other).await.unwrap()["data"]["lines"],
        json!(["one"])
    );
    assert_eq!(s.log_streams.list(&identity("stays").await).len(), 1);
}

/// Every live log the Hub may follow stands still. Calls go on meanwhile, and one log more is refused. The logs that nobody
/// reads any more end at their source, and the one that is read goes on.
#[laravel::test(app = crate::app::testing)]
async fn logs_nobody_reads_end_and_hold_nothing_up(app: Application) {
    const NODES: [&str; 3] = ["a", "b", "c"];
    let s: AppState = (*state(&app).await).clone();
    let bus = LiveBus::serving(&s).await;
    let running = Arc::new(AtomicUsize::new(0));
    let sent: Sent = Arc::default();
    let mut agents = Vec::new();
    for (n, node) in (31..).zip(NODES) {
        let agent = agent(&s, &bus, node, n).await;
        let served = full_logs(&agent, node, &running, &sent).await;
        agents.push((agent, served));
    }
    let leave = Arc::new(AtomicBool::new(false));
    let slow = (0..MAX_FOLLOWS).map(|n| slow_reader(&s, NODES[n % 3], n, &leave));
    let slow: Vec<_> = slow.collect();
    full(&sent, 0..MAX_FOLLOWS).await;
    let refused = follow(&s, "a", json!(0), 5, Vec::new(), "logs_failed").await;
    assert_eq!(refused.unwrap_err().code, "log.limit");
    for node in NODES {
        let scan = orbit_proto::rpc::ToolScan {};
        let answer = tokio::time::timeout(LIMIT, operations::call(&s, node, &scan)).await;
        assert!(answer.unwrap().unwrap().managers.is_empty(), "{node}");
    }
    assert_eq!(running.load(Ordering::SeqCst), MAX_FOLLOWS);

    leave.store(true, Ordering::SeqCst);
    let mut logs = futures::future::join_all(slow).await;
    let (read, _unread) = logs.split_first_mut().unwrap();
    let ended = async {
        while running.load(Ordering::SeqCst) > 1 {
            assert!(read.next().await.unwrap().is_ok());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(LIMIT * 3, ended).await.unwrap();
    assert!(read.next().await.unwrap().is_ok(), "the one that is read");
    let room = follow(&s, "b", json!(1), 5, Vec::new(), "logs_failed").await;
    assert!(room.is_ok(), "there is room again");
}

/// The first lines of a quiet log fit into what waits for the client. One that never takes them loses the log all the same,
/// and one that took them keeps it.
#[laravel::test(app = crate::app::testing)]
async fn a_quiet_log_ends_when_nobody_takes_its_first_lines(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let bus = LiveBus::serving(&s).await;
    let agent = agent(&s, &bus, "beast", 5).await;
    let running = Arc::new(AtomicUsize::new(0));
    let _logs = quiet_logs(&agent, "beast", "one", &running).await;
    let mut read = open(&s, "beast", json!({})).await;
    assert!(frame(&mut read).await.is_some());
    let _unread = open(&s, "beast", json!({})).await;
    assert_eq!(running.load(Ordering::SeqCst), 2);
    runs(&running, 1).await;
    let more = tokio::time::timeout(Duration::from_millis(500), read.next()).await;
    assert!(more.is_err(), "the log that was read goes on");
}

/// A node that takes the request for a log and never answers it does not hold up the caller, nor keep a place.
#[laravel::test(app = crate::app::testing)]
async fn a_log_that_never_opens_is_given_up(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let bus = LiveBus::serving(&s).await;
    let agent = agent(&s, &bus, "beast", 5).await;
    let running = Arc::new(AtomicUsize::new(0));
    let started = Arc::clone(&running);
    let _logs = agent
        .serve_logs(
            &fleet::to_node(&identity("beast").await, fleet::LOG),
            move |_, _log| {
                let alive = Alive::new(&started);
                async move {
                    let _alive = alive;
                    std::future::pending().await
                }
            },
        )
        .await
        .unwrap();
    let tries = (0..MAX_NODE_FOLLOWS).map(|_| {
        let silent = follow(&s, "beast", json!({}), 5, Vec::new(), "logs_failed");
        async { silent.await.unwrap_err().code }
    });
    let tries = tokio::time::timeout(LIMIT, futures::future::join_all(tries)).await;
    assert_eq!(tries.unwrap(), ["logs_failed"; MAX_NODE_FOLLOWS]);
    runs(&running, 0).await;
}

/// Waits for the notice `name` on `feed`.
async fn noticed(feed: &mut Feed<Delivery>, node: &str, name: &str) {
    let wanted = format!("node.{}.notice.{name}", identity(node).await);
    let heard = async {
        loop {
            if let Event::Item(Delivery::Message { subject, .. }) = feed.next().await.unwrap()
                && subject == wanted
            {
                return;
            }
        }
    };
    let heard = tokio::time::timeout(LIMIT, heard).await;
    heard.unwrap_or_else(|_| panic!("{node} never heard {name}"));
}

/// A node on the bus hears that who may use the AI router changed, though nobody answers on NATS.
#[laravel::test(app = crate::app::testing)]
async fn a_new_model_credential_is_told_on_the_bus(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let bus = LiveBus::serving(&s).await;
    let agent = agent(&s, &bus, "mac", 5).await;
    db::node_settings::set_platform("mac", "macos")
        .await
        .unwrap();
    let id = orbit_hub_test_support::instance_on("mac", "task", "laravel-app", "active").await;
    db::instances::set_vm_template(id, "mac-base")
        .await
        .unwrap();
    db::instances::restrict_guest(id).await.unwrap();
    let mut notices = agent
        .subscribe(&format!("node.{}.notice.*", identity("mac").await))
        .await
        .unwrap();
    let host = app.resolve::<dyn orbit_extension::Host>().await;
    let fixture = app
        .resolve::<orbit_hub_core::testing::CredentialFixture>()
        .await;
    let request = json!({"request": "fetch", "instance_id": id}).to_string();
    let decision = (fixture.answer)(&*host, "mac", request.as_bytes()).await;
    assert!(matches!(
        decision,
        orbit_ai_forwarder::CredentialDecision::Issued { .. }
    ));
    noticed(&mut notices, "mac", "model-access").await;
}

/// The node with the `websocket` role hears on the bus of every change of the apps, once they are stored on NATS.
#[laravel::test(app = crate::app::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_changed_websocket_apps_are_told_on_the_bus(app: Application) {
    use orbit_hub_websockets::websocket_apps;
    let nats = crate::bus::test_nats::Nats::start().await;
    let mut s: AppState = (*state(&app).await).clone();
    s.nats = nats.connect().await;
    s.bus = Arc::new(crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix));
    let bus = LiveBus::serving(&s).await;
    let agent = agent(&s, &bus, "reverb", 5).await;
    db::set_role("reverb", "websocket", "active", Utc::now())
        .await
        .unwrap();
    let _requests = websocket_apps::start(&s).await.unwrap();
    let mut notices = agent
        .subscribe(&format!("node.{}.notice.*", identity("reverb").await))
        .await
        .unwrap();
    let version = db::websockets::version().await.unwrap();
    let entry = orbit_proto::websocket_apps::App {
        app_id: "chat".into(),
        key: "key".into(),
        secret: "synthetic".into(),
        credential_generation: 1,
    };
    websocket_apps::upsert(&s, &entry, &version).await.unwrap();
    noticed(&mut notices, "reverb", "websocket-apps").await;
    websocket_apps::delete(&s, "chat", &version).await.unwrap();
    noticed(&mut notices, "reverb", "websocket-apps").await;
    websocket_apps::sync(&s).await.unwrap();
    noticed(&mut notices, "reverb", "websocket-apps").await;
}

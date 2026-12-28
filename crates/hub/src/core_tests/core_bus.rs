//! `/api/v1/realtime` beside a real message bus: NATS clients read what they always did, and the bus joins it only while it
//! can be used.

use std::time::Duration;

use axum::http::StatusCode;
use chrono::Utc;
use laravel::Application;
use laravel::testing::MakesHttpRequests;
use orbit_bus_client::Credentials;
use serde_json::{Value, json};

use crate::api::tests::{SERVING_IP, SERVING_NODE, state};
use crate::{AppState, bus_link, db, live_bus::LiveBus};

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
    assert!(crate::nats_auth::test_realtime_grant(s, token, peer, node, expires_at).await);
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
    let request = Certify::sign(&key, "holder", &own, Utc::now().timestamp());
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

/// A device gets another name, and then another machine has its place. Whoever was on the bus as the former one is off once
/// the request answers, also when the Hub loses the bus right then.
#[laravel::test(app = with_bus_hook)]
async fn a_changed_identity_leaves_nobody_on_the_bus(app: Application) {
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
    let out = async |client: &orbit_bus_client::Client| {
        let mut status = client.status();
        let cut = status.wait_for(|now| now.connected.is_none());
        tokio::time::timeout(LIMIT, cut).await.unwrap().unwrap();
        let back = tokio::time::timeout(Duration::from_millis(500), client.connected()).await;
        assert!(back.is_err());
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
    out(&first).await;

    // The new one is let in at once, not only when the Hub looks again.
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
    out(&second).await;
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

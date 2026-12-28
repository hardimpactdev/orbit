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
    let ticket = grant(&app, &s, LAPTOP, "laptop").await.unwrap();

    // The Hub's key cannot be read.
    settings("ALTER TABLE hub_signing_key RENAME TO away").await;
    assert_eq!(grant(&app, &s, LAPTOP, "laptop").await, None);
    settings("ALTER TABLE away RENAME TO hub_signing_key").await;

    // The grant's end cuts the app off, and its ticket counts no more.
    let client = bus.dial(Credentials::Ticket(ticket.clone()));
    tokio::time::timeout(LIMIT, client.connected())
        .await
        .unwrap();
    let removed = app.delete(&path).with_ip(SERVING_IP).await;
    // No NATS server runs in this test, so that one cannot end the node's connections. The bus did.
    let failures = removed.json()["error"]["details"]["failures"].clone();
    let failed: Vec<_> = failures.as_array().unwrap().iter().collect();
    assert_eq!(failed.len(), 1, "{failures}");
    assert_eq!(failed[0]["kind"], "nats");
    let mut status = client.status();
    let cut = status.wait_for(|now| now.connected.is_none());
    tokio::time::timeout(LIMIT, cut).await.unwrap().unwrap();
    let again = bus.dial(Credentials::Ticket(ticket));
    let let_in = tokio::time::timeout(Duration::from_millis(500), again.connected()).await;
    assert!(let_in.is_err());
}

//! `/vpn` handler tests, the vpn role's admission and the pushes other changes start.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{call, state};
use crate::db::{self, vpn as vdb};
use crate::vpn::tests::{key, node, with_hub};

const FIXTURE: &str = include_str!("../../tests/fixtures/vpn-import/body.json");

#[laravel::test(app = crate::app::testing)]
async fn show_answers_orbits_defaults(app: Application) {
    let s = state(&app).await;
    let (status, res) = call(&s, Method::GET, "/api/v1/vpn", None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let d = &res["data"];
    assert_eq!(d["address"], "10.44.0.1/24");
    assert_eq!(d["listen_port"], 51820);
    assert_eq!(d["domain"], "orbit");
    assert_eq!(d["hub"], Value::Null);
    assert_eq!(d["peer_dns_domains"], json!(["orbit"]));
}

#[laravel::test(app = crate::app::testing)]
async fn update_checks_each_field_and_keeps_given_addresses(app: Application) {
    let s = state(&app).await;
    let patch = |body: Value| {
        let s = s.clone();
        async move { call(&s, Method::PATCH, "/api/v1/vpn", Some(body)).await }
    };
    for bad in [
        json!({"address": "10.44.0.0/24"}),
        json!({"listen_port": 0}),
        json!({"endpoint": "no-port"}),
        json!({"domain": "Not A Domain"}),
        json!({"subnet": "10.44.0.0/24"}),
    ] {
        let (status, res) = patch(bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {res}");
    }
    let (status, res) =
        patch(json!({"address": "10.66.0.1/24", "endpoint": "vpn.example.net:51820"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["address"], "10.66.0.1/24");
    assert_eq!(res["data"]["endpoint"], "vpn.example.net:51820");
    // No hub: nothing to push.
    assert!(res.get("meta").is_none());
    node("dev", &[]).await;
    crate::vpn::ensure_address("dev").await.unwrap();
    let (status, res) = patch(json!({"address": "10.77.0.1/24"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "vpn.address_in_use");
    // The old network stays.
    assert_eq!(vdb::settings().await.unwrap().address, "10.66.0.1/24");
}

#[laravel::test(app = crate::app::testing)]
async fn converge_needs_a_hub_and_starts_a_vpn_operation(app: Application) {
    let s = state(&app).await;
    let (status, res) = call(&s, Method::POST, "/api/v1/vpn/converge", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "vpn.hub_missing");
    with_hub("hub").await;
    let (status, res) = call(&s, Method::POST, "/api/v1/vpn/converge", None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "vpn.converge");
    assert_eq!(res["data"]["node"], "hub");
}

#[laravel::test(app = crate::app::testing)]
async fn the_import_maps_the_old_gateway_once(app: Application) {
    let s = state(&app).await;
    // Omega already knows beast (by name); prod-1 and the operator's Mac are hub peers only.
    node("beast", &["app-dev"]).await;
    let body: Value = serde_json::from_str(FIXTURE).unwrap();
    let (status, res) = call(&s, Method::POST, "/api/v1/vpn/import", Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let d = &res["data"];
    assert_eq!(d["hub_node"], "vpn");
    assert_eq!(d["nodes_matched"], json!(["beast"]));
    assert_eq!(d["hub_peers"], 3);
    assert_eq!(d["records"], 3);
    assert_eq!(d["suffixes"], 1);
    assert_eq!(d["overrides"], 2);
    let beast = db::get_node("beast").await.unwrap().unwrap();
    assert_eq!(beast.wireguard_ip.as_deref(), Some("10.44.0.5"));
    assert_eq!(beast.wireguard_public_key, Some(key(5)));
    let peers: Vec<String> = vdb::peers()
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert_eq!(peers, ["gateway", "nicks-mac", "prod-1"]);
    let settings = vdb::settings().await.unwrap();
    assert_eq!(settings.endpoint.as_deref(), Some("vpn.example.net:51820"));
    assert_eq!(settings.imported_domains, ["orbit", "test"]);

    // The zone keeps the old answers and adds the Gateway's own.
    let zone = crate::vpn::current_zone().await.unwrap();
    assert_eq!(zone.suffixes["test"].to_string(), "10.44.0.5");
    assert_eq!(zone.overrides["beast"]["test"].to_string(), "192.168.6.20");
    assert_eq!(zone.records["beast.orbit"].to_string(), "10.44.0.5");
    assert_eq!(zone.requesters[&"10.44.0.6".parse().unwrap()], "prod-1");

    // The vpn node joins later and takes the hub address.
    node("vpn", &[]).await;
    assert_eq!(
        crate::vpn::ensure_address("vpn").await.unwrap().to_string(),
        "10.44.0.1"
    );

    // A repeat replaces what the first import wrote.
    let (status, res) = call(&s, Method::POST, "/api/v1/vpn/import", Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(vdb::peers().await.unwrap().len(), 3);
    // Once the hub took a zone from this Gateway the import is closed.
    vdb::set_converged(Some("digest"), Utc::now())
        .await
        .unwrap();
    let (status, res) = call(&s, Method::POST, "/api/v1/vpn/import", Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "vpn.import_closed");
}

#[laravel::test(app = crate::app::testing)]
async fn the_import_refuses_bad_input_and_conflicts_without_writing(app: Application) {
    let s = state(&app).await;
    let mut body: Value = serde_json::from_str(FIXTURE).unwrap();
    body["hub"]["address"] = json!("10.44.0.0/24");
    let (status, res) = call(&s, Method::POST, "/api/v1/vpn/import", Some(body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "vpn.import_invalid");
    // An Omega node that already has an address the old Gateway gave another node.
    node("omega-only", &[]).await;
    vdb::set_wireguard_ip("omega-only", Some("10.44.0.6".parse().unwrap()))
        .await
        .unwrap();
    let body: Value = serde_json::from_str(FIXTURE).unwrap();
    let (status, res) = call(&s, Method::POST, "/api/v1/vpn/import", Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "vpn.import_conflict");
    assert!(vdb::peers().await.unwrap().is_empty());
    assert!(vdb::imported().await.unwrap().is_empty());
    assert_eq!(vdb::settings().await.unwrap().hub_node, None);
}

#[laravel::test(app = crate::app::testing)]
async fn the_fleet_has_one_vpn_node(app: Application) {
    let s = state(&app).await;
    with_hub("hub").await;
    node("other", &[]).await;
    let (status, res) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/other/roles",
        Some(json!({"role": "vpn"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "role.singleton");
}

#[laravel::test(app = crate::app::testing)]
async fn an_operator_key_change_gives_the_device_an_address_and_pushes_the_hub(app: Application) {
    let s = state(&app).await;
    with_hub("hub").await;
    node("ipad", &[]).await;
    let (status, res) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/ipad",
        Some(json!({"platform": "ipados", "wireguard_public_key": key(4)})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["wireguard_ip"], "10.44.0.2");
    assert_eq!(res["meta"]["vpn_operation"]["kind"], "vpn.converge");
    assert_eq!(res["meta"]["vpn_operation"]["node"], "hub");
    // A key a hub peer holds is refused.
    vdb::insert_peer(
        &vdb::Peer {
            name: "prod-1".into(),
            address: "10.44.0.9".parse().unwrap(),
            public_key: key(9),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (status, res) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/ipad",
        Some(json!({"wireguard_public_key": key(9)})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_taken");
}

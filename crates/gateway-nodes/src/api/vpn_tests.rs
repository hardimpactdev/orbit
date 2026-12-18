use axum::http::{Method, StatusCode};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use laravel::Application;
use orbit_gateway_test_support::seed_private_dns_record;
use orbit_proto::action;
use serde_json::{Value, json};

use crate::{
    api::tests::{call, finished, state},
    bus::{Bus, fake::Agent},
    db::{self, vpn as store},
    vpn::{self, zone::ClusterAnswer},
};

const VPN: &str = "/api/v1/vpn";

const CONVERGE: &str = "/api/v1/vpn/converge";

fn key(byte: u8) -> String {
    STANDARD.encode([byte; 32])
}

async fn node(name: &str, address: &str, role: Option<&str>) {
    db::insert_node(name, name, &[], Utc::now()).await.unwrap();
    store::set_wireguard_ip(name, Some(address.parse().unwrap()))
        .await
        .unwrap();
    if let Some(role) = role {
        db::set_role(name, role, "active", Utc::now())
            .await
            .unwrap();
    }
}

async fn seed_existing_vpn() {
    store::set_settings(
        &store::Settings {
            address: "10.44.0.1/24".into(),
            listen_port: 51820,
            endpoint: Some("vpn.example.net:51820".into()),
            domain: "orbit".into(),
            hub_node: Some("vpn".into()),
            imported_domains: vec!["executor.nckrtl.com".into()],
            zone_digest: None,
            applied_input: None,
            peer_policy: None,
            converged_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    seed_private_dns_record("record", "gateway.orbit", "10.44.0.2", "").await;
    seed_private_dns_record("record", "executor.nckrtl.com", "10.44.0.5", "").await;
    seed_private_dns_record("record", "shop.example.com", "10.44.0.5", "").await;
    seed_private_dns_record("suffix", "test", "10.44.0.5", "").await;
    seed_private_dns_record("record", "shop.example.com", "192.168.6.20", "beast").await;
    seed_private_dns_record("suffix", "test", "192.168.6.20", "beast").await;
}

fn vpn_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new(|kind, _| match kind {
            action::VPN_CONVERGE => Ok(json!({
                "wireguard": {"public_key": key(1)},
                "dns": {"digest": "a".repeat(64)}
            })),
            action::NODE_WIREGUARD_CONVERGE => {
                Ok(json!({"public_key": key(33), "key_created": true}))
            }
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

#[laravel::test(app = vpn_agent)]
async fn applies_stored_private_dns_and_a_peer_rekey(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    node("beast", "10.44.0.5", Some("app-dev")).await;
    for name in ["vpn", "beast"] {
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
    }

    seed_existing_vpn().await;
    db::node_settings::set_wireguard_key("beast", &key(5))
        .await
        .unwrap();
    store::insert_peer(
        &store::Peer {
            name: "prod-1".into(),
            address: "10.44.0.6".parse().unwrap(),
            public_key: key(6),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(
        vpn::converge_node(&s, "beast", vpn::PeerConverge::IfChanged)
            .await
            .unwrap()["skipped"],
        "vpn.inactive"
    );
    let (_, reply) = call(&s, Method::GET, VPN, None).await;
    assert_eq!(reply["data"]["dns"]["requesters"]["10.44.0.6"], "prod-1");
    assert_eq!(
        reply["data"]["dns"]["overrides"]["beast"]["test"],
        "192.168.6.20"
    );

    let (status, reply) = call(&s, Method::POST, CONVERGE, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    let runs = agent.runs();
    assert_eq!(runs[0].kind, action::VPN_CONVERGE);
    assert_eq!(runs[0].params["peers"].as_array().unwrap().len(), 2);
    assert_eq!(runs[0].params["transport_ports"]["wireguard"], 51820);
    assert_eq!(runs[0].params["dns"]["suffixes"]["test"], "10.44.0.5");
    // A stored `gateway.orbit` answer no longer claims the name: only the serving host answers it.
    assert_eq!(
        runs[0].params["dns"]["records"]["gateway.orbit"],
        crate::api::tests::SERVING_IP.to_string()
    );
    assert_eq!(
        runs[0].params["dns"]["records"]["executor.nckrtl.com"],
        "10.44.0.5"
    );

    vpn::converge_node(&s, "beast", vpn::PeerConverge::IfChanged)
        .await
        .unwrap();
    let runs = agent.runs();
    assert_eq!(runs[1].kind, action::NODE_WIREGUARD_CONVERGE);
    assert_eq!(runs[1].params["hub"]["endpoint"], "vpn.example.net:51820");
    assert_eq!(runs[1].params["address"], "10.44.0.5/24");
    assert_eq!(runs[2].kind, action::VPN_CONVERGE);
    let beast = runs[2].params["peers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "beast")
        .unwrap();
    assert_eq!(beast["public_key"], key(33));
    assert_eq!(
        db::get_node("beast")
            .await
            .unwrap()
            .unwrap()
            .wireguard_public_key,
        Some(key(33))
    );
    crate::presence::test_seen("beast", "0.1.0", Utc::now())
        .await
        .unwrap();
    let (status, reply) = call(
        &s,
        Method::PATCH,
        VPN,
        Some(json!({"endpoint": "vpn-next.example.net:51820"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let operations = db::list_operations(
        &db::OperationFilter {
            node: Some("vpn"),
            kind: Some(vpn::KIND),
            status: None,
            before: None,
        },
        1,
    )
    .await
    .unwrap();
    let result = finished(&s, &operations[0].1.id.to_string()).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    let runs = agent.runs();
    assert_eq!(runs.len(), 4, "an endpoint-only change sends no hub order");
    assert_eq!(runs[3].kind, action::NODE_WIREGUARD_CONVERGE);
    assert_eq!(
        runs[3].params["hub"]["endpoint"],
        "vpn-next.example.net:51820"
    );
    assert!(
        runs[3].params["dns"]["domains"]
            .as_array()
            .unwrap()
            .contains(&json!("executor.nckrtl.com"))
    );
}

#[laravel::test(app = vpn_agent)]
async fn cluster_dns_switch_waits_for_the_hub_and_withdraw_restores_the_zone(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    node("beast", "10.44.0.5", None).await;
    db::record_seal_key("vpn", &agent.seal_key("vpn"))
        .await
        .unwrap();
    seed_existing_vpn().await;
    let (_, reply) = call(&s, Method::POST, CONVERGE, None).await;
    assert_eq!(
        finished(&s, reply["data"]["id"].as_str().unwrap()).await["status"],
        "succeeded"
    );

    let id = db::clusters::insert(
        &db::clusters::Fields {
            name: "Lab".into(),
            tld: Some("test".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let answer = ClusterAnswer {
        cluster_id: id,
        tld: Some("test".into()),
        names: vec!["shop.example.com".into()],
        router_address: "10.44.0.6".parse().unwrap(),
        router_lan: Some("192.168.1.1".parse().unwrap()),
        lan_members: vec!["beast".into()],
    };
    vpn::cluster_dns_switch(&s, &answer).await.unwrap();
    let sent = agent.runs();
    assert_eq!(sent[1].params["dns"]["suffixes"]["test"], "10.44.0.6");
    assert_eq!(
        sent[1].params["dns"]["overrides"]["beast"]["test"],
        "192.168.1.1"
    );
    vpn::cluster_dns_withdraw(&s, id).await.unwrap();
    assert_eq!(
        agent.runs()[2].params["dns"]["suffixes"]["test"],
        "10.44.0.5"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn removing_a_managed_private_route_does_not_restore_its_imported_answer(app: Application) {
    let s = state(&app).await;
    node("beast", "10.44.0.5", Some("app-dev")).await;
    seed_existing_vpn().await;
    let id = db::routes::insert(
        &db::routes::NewRoute {
            domain: "shop.example.com".into(),
            publication: "private".into(),
            node: "beast".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://127.0.0.1:8080".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    db::routes::set_status(id, "active", Utc::now())
        .await
        .unwrap();
    db::routes::delete(id).await.unwrap();
    let (_, reply) = call(&s, Method::GET, VPN, None).await;
    let dns = &reply["data"]["dns"];
    assert_eq!(dns["records"]["shop.example.com"], Value::Null);
    assert_eq!(dns["overrides"]["beast"]["shop.example.com"], Value::Null);
    assert_eq!(dns["overrides"]["beast"]["test"], "192.168.6.20");
}

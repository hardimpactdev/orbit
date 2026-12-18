//! Proved-only Cluster DNS: ordinary convergence never publishes a direct answer nobody proved.

use std::collections::BTreeSet;

use chrono::Utc;
use laravel::Application;
use orbit_proto::action;
use serde_json::{Value, json};

use super::zone::{self, ClusterAnswer, DirectAnswer, DirectName};
use crate::{
    api::tests::{call, finished, state},
    bus::{Bus, fake::Agent},
    db::{self, clusters, vpn as store},
};

fn agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new(|kind, params| match kind {
            action::VPN_CONVERGE => Ok(json!({
                "wireguard": {"public_key": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE="},
                "dns": {"digest": crate::vpn::zone::expected_digest(kind, params).unwrap_or_default()}
            })),
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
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
    // Enrollment gives the hub `dns` with `vpn`: its WireGuard address is every peer's private resolver.
    if role == Some("vpn") {
        db::set_role(name, "dns", "active", Utc::now())
            .await
            .unwrap();
    }
}

async fn private_route(domain: &str, node: &str) {
    let id = db::routes::insert(
        &db::routes::NewRoute {
            domain: domain.into(),
            publication: "private".into(),
            node: node.into(),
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
}

/// A converged VPN and an inactive Cluster `Lab` whose member `owner` serves `shop.example.com`.
async fn fleet(s: &crate::api::tests::TestState) -> i64 {
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    node("owner", "10.44.0.5", Some("app-prod")).await;
    node("router", "10.44.0.6", None).await;
    db::record_seal_key("vpn", &agent.seal_key("vpn"))
        .await
        .unwrap();
    store::set_settings(
        &store::Settings {
            address: "10.44.0.1/24".into(),
            listen_port: 51820,
            endpoint: None,
            domain: "orbit".into(),
            hub_node: Some("vpn".into()),
            imported_domains: vec![],
            zone_digest: None,
            applied_input: None,
            peer_policy: None,
            converged_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (_, reply) = call(s, axum::http::Method::POST, "/api/v1/vpn/converge", None).await;
    assert_eq!(
        finished(s, reply["data"]["id"].as_str().unwrap()).await["status"],
        "succeeded"
    );
    let id = clusters::insert(
        &clusters::Fields {
            name: "Lab".into(),
            tld: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    for member in ["owner", "router"] {
        clusters::add_member(id, member, Utc::now()).await.unwrap();
    }
    private_route("shop.example.com", "owner").await;
    id
}

async fn zone(s: &crate::api::tests::TestState) -> Value {
    super::view(s).await.unwrap()["dns"].clone()
}

fn direct(id: i64) -> DirectAnswer {
    DirectAnswer {
        cluster_id: id,
        names: vec![DirectName {
            name: "shop.example.com".into(),
            address: "10.44.0.5".parse().unwrap(),
            lan: Some("192.168.6.5".parse().unwrap()),
        }],
        lan_members: vec!["router".into()],
    }
}

#[laravel::test(app = agent)]
async fn an_active_cluster_without_a_stored_answer_publishes_no_direct_route(app: Application) {
    let s = state(&app).await;
    let id = fleet(&s).await;
    // Inactive: the member serves its Route directly, as a detached Node.
    assert_eq!(zone(&s).await["records"]["shop.example.com"], "10.44.0.5");
    // Active with no Router and no proved answer (a missing, failed or cleared Router): nothing is published.
    clusters::set_state(id, clusters::State::Active, Utc::now())
        .await
        .unwrap();
    assert_eq!(zone(&s).await["records"]["shop.example.com"], Value::Null);
    // A Router assignment that never became an answer publishes nothing either.
    clusters::set_router(
        id,
        Some("router"),
        Some("staging"),
        None,
        clusters::State::Active,
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(zone(&s).await["records"]["shop.example.com"], Value::Null);
}

#[laravel::test(app = agent)]
async fn cluster_dns_direct_replaces_the_router_answer_and_restore_rolls_it_back(app: Application) {
    let s = state(&app).await;
    let id = fleet(&s).await;
    clusters::set_state(id, clusters::State::Active, Utc::now())
        .await
        .unwrap();
    let router = ClusterAnswer {
        cluster_id: id,
        tld: None,
        names: vec!["shop.example.com".into()],
        router_address: "10.44.0.6".parse().unwrap(),
        router_lan: None,
        lan_members: vec![],
    };
    super::cluster_dns_switch(&s, &router).await.unwrap();
    assert_eq!(zone(&s).await["records"]["shop.example.com"], "10.44.0.6");
    let before = super::cluster_dns_stored(id).await.unwrap();

    super::cluster_dns_direct(&s, &direct(id)).await.unwrap();
    let sent = s.bus.agent().unwrap().runs();
    let dns = &sent.last().unwrap().params["dns"];
    assert_eq!(dns["records"]["shop.example.com"], "10.44.0.5");
    assert_eq!(
        dns["overrides"]["router"]["shop.example.com"],
        "192.168.6.5"
    );
    assert!(store::cluster_answers().await.unwrap().is_empty());

    super::cluster_dns_restore(&s, id, &before).await.unwrap();
    assert_eq!(zone(&s).await["records"]["shop.example.com"], "10.44.0.6");
    assert!(store::direct_answers().await.unwrap().is_empty());

    // Switching back to a Router answer and withdrawing both leave nothing behind.
    super::cluster_dns_direct(&s, &direct(id)).await.unwrap();
    super::cluster_dns_switch(&s, &router).await.unwrap();
    assert!(store::direct_answers().await.unwrap().is_empty());
    super::cluster_dns_direct(&s, &direct(id)).await.unwrap();
    super::cluster_dns_withdraw(&s, id).await.unwrap();
    assert!(store::direct_answers().await.unwrap().is_empty());
    assert!(store::cluster_answers().await.unwrap().is_empty());
    assert_eq!(zone(&s).await["records"]["shop.example.com"], Value::Null);
}

#[test]
fn cluster_direct_dns_refuses_invalid_or_doubly_owned_names() {
    let mut answer = direct(1);
    assert!(super::validate_direct_dns(&answer).is_ok());
    answer.names.push(DirectName {
        name: "shop.example.com".into(),
        address: "10.44.0.7".parse().unwrap(),
        lan: None,
    });
    assert_eq!(
        super::validate_direct_dns(&answer).unwrap_err().code(),
        "cluster.direct_owner_ambiguous"
    );
    answer.names.truncate(1);
    answer.names[0].name = "bad name".into();
    assert_eq!(
        super::validate_direct_dns(&answer).unwrap_err().code(),
        "cluster.dns_invalid"
    );
}

#[test]
fn cluster_direct_answers_name_each_owner_and_override_imports() {
    let facts = zone::Facts {
        domain: "orbit".into(),
        nodes: vec![zone::NodeFacts {
            name: "router".into(),
            address: Some("10.44.0.6".parse().unwrap()),
            roles: vec![],
        }],
        imported: vec![zone::Imported {
            kind: "record".into(),
            name: "shop.example.com".into(),
            address: "10.0.0.99".parse().unwrap(),
            requester: String::new(),
        }],
        direct: vec![DirectAnswer {
            cluster_id: 1,
            names: vec![
                DirectName {
                    name: "shop.example.com".into(),
                    address: "10.44.0.5".parse().unwrap(),
                    lan: Some("192.168.6.5".parse().unwrap()),
                },
                DirectName {
                    name: "*.apps.example.com".into(),
                    address: "10.44.0.7".parse().unwrap(),
                    lan: None,
                },
            ],
            lan_members: vec!["router".into()],
        }],
        clustered_nodes: BTreeSet::from(["router".to_owned()]),
        ..zone::Facts::default()
    };
    let z = zone::build(&facts);
    assert_eq!(z.records["shop.example.com"].to_string(), "10.44.0.5");
    assert_eq!(z.suffixes["apps.example.com"].to_string(), "10.44.0.7");
    assert_eq!(
        z.overrides["router"]["shop.example.com"].to_string(),
        "192.168.6.5"
    );
    // A wildcard owner without a LAN address gives LAN members its WireGuard answer.
    assert!(!z.overrides["router"].contains_key("apps.example.com"));
}

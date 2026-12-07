//! The vpn records against an in-memory database. NATS is not running, so the hub and peer actions are proven end to
//! end; these tests pin what the Gateway sends and records.

use std::net::Ipv4Addr;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use laravel::Application;
use serde_json::json;

use super::*;
use crate::api::tests::state;
use crate::db::{self, node_settings as sdb, vpn as vdb};

pub(crate) fn key(byte: u8) -> String {
    STANDARD.encode([byte; 32])
}

pub(crate) async fn node(name: &str, roles: &[&str]) {
    let roles: Vec<String> = roles.iter().map(|r| (*r).to_owned()).collect();
    db::insert_node(name, "203.0.113.7", &roles, Utc::now())
        .await
        .unwrap();
    for r in &roles {
        db::set_role(name, r, "active", Utc::now()).await.unwrap();
    }
}

/// A vpn node `hub` with a recorded key, as after its first `vpn.converge`.
pub(crate) async fn with_hub(hub: &str) {
    node(hub, &["vpn"]).await;
    vdb::set_hub_node(Some(hub), Utc::now()).await.unwrap();
    ensure_address(hub).await.unwrap();
    sdb::set_wireguard_key(hub, &key(1)).await.unwrap();
}

fn ip(s: &str) -> Ipv4Addr {
    s.parse().unwrap()
}

#[laravel::test(app = crate::app::testing)]
async fn nodes_get_the_lowest_free_address_and_the_hub_its_own(_app: Application) {
    node("a", &[]).await;
    node("b", &[]).await;
    assert_eq!(ensure_address("a").await.unwrap(), ip("10.44.0.2"));
    // Asked again, a node keeps its address.
    assert_eq!(ensure_address("a").await.unwrap(), ip("10.44.0.2"));
    assert_eq!(ensure_address("b").await.unwrap(), ip("10.44.0.3"));
    with_hub("hub").await;
    assert_eq!(
        db::get_node("hub")
            .await
            .unwrap()
            .unwrap()
            .wireguard_ip
            .as_deref(),
        Some("10.44.0.1")
    );
    // A node that had a peer address before it became the hub moves to the hub address.
    vdb::set_hub_node(Some("b"), Utc::now()).await.unwrap();
    vdb::set_wireguard_ip("hub", None).await.unwrap();
    assert_eq!(ensure_address("b").await.unwrap(), ip("10.44.0.1"));
}

#[laravel::test(app = crate::app::testing)]
async fn a_node_takes_over_the_hub_peer_with_its_name(_app: Application) {
    vdb::insert_peer(
        &vdb::Peer {
            name: "prod-1".into(),
            address: ip("10.44.0.6"),
            public_key: key(6),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    node("other", &[]).await;
    // The peer's address is taken for everyone else.
    assert_eq!(ensure_address("other").await.unwrap(), ip("10.44.0.2"));
    node("prod-1", &["app-prod"]).await;
    assert_eq!(ensure_address("prod-1").await.unwrap(), ip("10.44.0.6"));
    let n = db::get_node("prod-1").await.unwrap().unwrap();
    // It keeps its key until its agent reports one, so its tunnel stays up.
    assert_eq!(n.wireguard_public_key, Some(key(6)));
    assert!(vdb::peers().await.unwrap().is_empty());
}

#[laravel::test(app = crate::app::testing)]
async fn the_hub_gets_every_peer_and_the_zone(_app: Application) {
    with_hub("hub").await;
    node("dev", &["app-dev", "gateway"]).await;
    ensure_address("dev").await.unwrap();
    sdb::set_wireguard_key("dev", &key(2)).await.unwrap();
    // A node without a key yet is no peer.
    node("fresh", &[]).await;
    ensure_address("fresh").await.unwrap();
    vdb::insert_peer(
        &vdb::Peer {
            name: "prod-1".into(),
            address: ip("10.44.0.9"),
            public_key: key(9),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let h = hub().await.unwrap().unwrap();
    let input = hub_input(&h).await.unwrap();
    assert_eq!(input["address"], "10.44.0.1/24");
    assert_eq!(input["listen_port"], 51820);
    assert_eq!(
        input["peers"],
        json!([
            {"name": "dev", "public_key": key(2), "address": "10.44.0.2"},
            {"name": "prod-1", "public_key": key(9), "address": "10.44.0.9"},
        ])
    );
    assert_eq!(input["dns"]["records"]["gateway.orbit"], "10.44.0.2");
    assert_eq!(input["dns"]["records"]["fresh.orbit"], "10.44.0.3");
    assert_eq!(input["dns"]["records"]["hub.orbit"], "10.44.0.1");
    assert_eq!(input["dns"]["requesters"]["10.44.0.9"], "prod-1");
    // No private key is ever part of it.
    assert!(!input.to_string().contains("private"));
}

#[laravel::test(app = crate::app::testing)]
async fn a_peer_gets_its_address_the_hub_and_split_dns(_app: Application) {
    node("dev", &["app-dev"]).await;
    let dev = db::get_node("dev").await.unwrap().unwrap();
    assert_eq!(peer_input(&dev).await.unwrap(), Err("vpn.hub_missing"));
    node("hub", &["vpn"]).await;
    vdb::set_hub_node(Some("hub"), Utc::now()).await.unwrap();
    // Before the hub reported its key nothing can be sent.
    assert_eq!(peer_input(&dev).await.unwrap(), Err("vpn.hub_key_unknown"));
    sdb::set_wireguard_key("hub", &key(1)).await.unwrap();
    let hub_node = db::get_node("hub").await.unwrap().unwrap();
    assert_eq!(
        peer_input(&hub_node).await.unwrap(),
        Err("wireguard.node_is_hub")
    );
    crate::db::routes::insert(
        &crate::db::routes::NewRoute {
            domain: "shop.example.com".into(),
            publication: "private".into(),
            node: "dev".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://127.0.0.1:8000".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let input = peer_input(&dev).await.unwrap().unwrap();
    assert_eq!(
        input,
        json!({
            "address": "10.44.0.2/24",
            "hub": {"public_key": key(1), "endpoint": "203.0.113.7:51820", "allowed_ips": "10.44.0.0/24"},
            "dns": {"server": "10.44.0.1", "domains": ["orbit", "shop.example.com"]},
        })
    );
    // A recorded endpoint wins over the hub's host.
    vdb::set_settings(
        "10.44.0.1/24",
        51820,
        Some("vpn.example.net:51820"),
        "orbit",
        Utc::now(),
    )
    .await
    .unwrap();
    let input = peer_input(&dev).await.unwrap().unwrap();
    assert_eq!(input["hub"]["endpoint"], "vpn.example.net:51820");
}

#[test]
fn peer_dns_lists_each_domain_once_without_its_children() {
    assert_eq!(
        peer_domains([
            "omega",
            "orbit",
            "Shop.Omega.",
            "test",
            "a.test",
            "example.com",
            "bad_name"
        ])
        .unwrap(),
        ["example.com", "omega", "orbit", "test"]
    );
    let many: Vec<String> = (0..=MAX_DOMAINS).map(|i| format!("d{i}.example")).collect();
    assert!(
        peer_domains(many.iter().map(String::as_str))
            .unwrap_err()
            .starts_with("vpn.peer_dns_policy_invalid")
    );
}

#[laravel::test(app = crate::app::testing)]
async fn without_a_hub_nothing_is_sent(app: Application) {
    let s = state(&app).await;
    assert_eq!(
        publish(&s).await.unwrap(),
        json!({"skipped": "vpn.hub_missing"})
    );
    // A vpn role being removed still names the node, but without the role no hub exists.
    node("hub", &[]).await;
    vdb::set_hub_node(Some("hub"), Utc::now()).await.unwrap();
    assert_eq!(
        publish(&s).await.unwrap(),
        json!({"skipped": "vpn.hub_missing"})
    );
    assert!(request(&s).await.unwrap().is_none());
    let answer = ClusterAnswer {
        cluster_id: 3,
        tld: Some("omega".into()),
        names: vec![],
        router_address: ip("10.44.0.4"),
        router_lan: None,
        lan_members: vec![],
    };
    assert!(
        cluster_dns_switch(&s, answer)
            .await
            .unwrap_err()
            .starts_with("vpn.hub_missing")
    );
    // Nothing was recorded for the refused switch, and a withdraw of nothing changes nothing.
    assert!(vdb::cluster_answers().await.unwrap().is_empty());
    assert_eq!(
        cluster_dns_withdraw(&s, 3).await.unwrap(),
        json!({"changed": false})
    );
}

#[laravel::test(app = crate::app::testing)]
async fn a_cluster_switch_records_the_router_answers_before_it_publishes(app: Application) {
    let s = state(&app).await;
    with_hub("hub").await;
    node("member", &["app-prod"]).await;
    ensure_address("member").await.unwrap();
    let answer = ClusterAnswer {
        cluster_id: 3,
        tld: Some("omega".into()),
        names: vec!["shop.example.com".into()],
        router_address: ip("10.44.0.4"),
        router_lan: Some(ip("192.168.6.21")),
        lan_members: vec!["member".into()],
    };
    assert!(
        cluster_dns_switch(
            &s,
            ClusterAnswer {
                tld: Some("Bad TLD".into()),
                ..answer.clone()
            }
        )
        .await
        .unwrap_err()
        .starts_with("cluster.dns_invalid")
    );
    // NATS is down, so the send fails; the answers are recorded and the next publish carries them.
    assert!(cluster_dns_switch(&s, answer.clone()).await.is_err());
    assert_eq!(vdb::cluster_answers().await.unwrap(), [answer]);
    let zone = current_zone().await.unwrap();
    assert_eq!(zone.suffixes["omega"], ip("10.44.0.4"));
    assert_eq!(zone.overrides["member"]["omega"], ip("192.168.6.21"));
    assert!(cluster_dns_withdraw(&s, 3).await.is_err());
    assert!(vdb::cluster_answers().await.unwrap().is_empty());
}

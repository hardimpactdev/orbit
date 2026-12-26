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
        }],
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
    };
    super::cluster_dns_switch(&s, &router).await.unwrap();
    assert_eq!(zone(&s).await["records"]["shop.example.com"], "10.44.0.6");
    let before = super::cluster_dns_stored(id).await.unwrap();

    super::cluster_dns_direct(&s, &direct(id)).await.unwrap();
    let sent = s.bus.agent().unwrap().runs();
    let dns = &sent.last().unwrap().params["dns"];
    assert_eq!(dns["records"]["shop.example.com"], "10.44.0.5");
    assert!(
        dns["overrides"].as_object().is_none_or(|o| o.is_empty()),
        "{dns}"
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
                },
                DirectName {
                    name: "*.apps.example.com".into(),
                    address: "10.44.0.7".parse().unwrap(),
                },
            ],
        }],
        clustered_nodes: BTreeSet::from(["router".to_owned()]),
        ..zone::Facts::default()
    };
    let z = zone::build(&facts);
    assert_eq!(z.records["shop.example.com"].to_string(), "10.44.0.5");
    assert_eq!(z.suffixes["apps.example.com"].to_string(), "10.44.0.7");
    // Cluster members get the owner's WireGuard address (10.44.x), not a LAN override.
    assert!(z.overrides.is_empty(), "{:?}", z.overrides);
}

#[laravel::test(app = agent)]
async fn cluster_members_receive_reciprocal_lan_peers_including_macos_and_cluster_lan_firewall_rules(
    app: Application,
) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let key = |b: u8| STANDARD.encode([b; 32]);
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();

    node("vpn", "10.44.0.1", Some("vpn")).await;
    node("beast", "10.44.0.10", Some("app-dev")).await;
    node("shark", "10.44.0.11", Some("app-dev")).await;
    // macOS member with known WireGuard public key and lan_ip.
    db::insert_node("nick", "nick", &[], Utc::now())
        .await
        .unwrap();
    db::node_settings::set_platform("nick", "macos")
        .await
        .unwrap();
    db::sql("UPDATE nodes SET agent = 0 WHERE name = 'nick'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    store::set_wireguard_ip("nick", Some("10.44.0.20".parse().unwrap()))
        .await
        .unwrap();
    db::node_settings::set_wireguard_key("nick", &key(20))
        .await
        .unwrap();
    // Node outside the cluster must get neither listen_port nor lan_peers.
    node("solo", "10.44.0.30", Some("app-prod")).await;
    db::node_settings::set_wireguard_key("solo", &key(30))
        .await
        .unwrap();

    db::node_settings::set_wireguard_key("beast", &key(10))
        .await
        .unwrap();
    db::node_settings::set_wireguard_key("shark", &key(11))
        .await
        .unwrap();
    db::node_settings::set_lan_ip("beast", Some("192.168.6.20".parse().unwrap()))
        .await
        .unwrap();
    db::node_settings::set_lan_ip("shark", Some("192.168.6.40".parse().unwrap()))
        .await
        .unwrap();
    db::node_settings::set_lan_ip("nick", Some("192.168.6.50".parse().unwrap()))
        .await
        .unwrap();
    db::node_settings::set_lan_ip("solo", Some("192.168.6.99".parse().unwrap()))
        .await
        .unwrap();
    // Shark uses coexistence Caddy ports 8480/8443.
    let mut shark_settings = db::get_node("shark").await.unwrap().unwrap().settings;
    shark_settings.caddy_http_port = Some(8480);
    shark_settings.caddy_https_port = Some(8443);
    db::node_settings::set_settings("shark", &shark_settings)
        .await
        .unwrap();

    for name in ["vpn", "beast", "shark", "solo"] {
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_seen(name, "0.1.0", Utc::now())
            .await
            .unwrap();
    }

    store::set_settings(
        &store::Settings {
            address: "10.44.0.1/24".into(),
            listen_port: 51820,
            endpoint: Some("vpn.example.net:51820".into()),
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

    let cluster_id = clusters::insert(
        &clusters::Fields {
            name: "Dev".into(),
            tld: Some("test".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    for member in ["beast", "shark", "nick"] {
        clusters::add_member(cluster_id, member, Utc::now())
            .await
            .unwrap();
    }
    clusters::set_router(
        cluster_id,
        Some("beast"),
        Some("active"),
        None,
        clusters::State::Active,
        Utc::now(),
    )
    .await
    .unwrap();

    // Report nick on its LAN so presence gating includes nick in Linux members' lan_peers.
    s.node_states
        .record(lan_state("nick", &["192.168.6.50"]), Utc::now());

    let (_, reply) = call(&s, axum::http::Method::POST, "/api/v1/vpn/converge", None).await;
    let op = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");

    // vpn:show exposes reciprocal lan_peers including the present macOS member.
    let view = super::view(&s).await.unwrap();
    assert_eq!(
        view["lan_peers"]["shark"],
        json!([
            {
                "name": "beast",
                "public_key": key(10),
                "endpoint": "192.168.6.20:51820",
                "allowed_ips": "10.44.0.10/32"
            },
            {
                "name": "nick",
                "public_key": key(20),
                "endpoint": "192.168.6.50:51820",
                "allowed_ips": "10.44.0.20/32"
            }
        ])
    );
    assert_eq!(view["lan_peers"]["nick"].as_array().unwrap().len(), 2);
    assert!(view["lan_peers"].get("solo").is_none());

    // Verify exact node.wireguard_converge payloads sent to Linux nodes (and none to macOS).
    let runs = agent.runs();
    let shark_wg = runs
        .iter()
        .rfind(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        .expect("shark received node.wireguard_converge");
    assert_eq!(shark_wg.params["listen_port"], 51820);
    assert_eq!(shark_wg.params["hub"]["allowed_ips"], "10.44.0.0/24");
    assert_eq!(shark_wg.params["lan_peers"], view["lan_peers"]["shark"]);

    let solo_wg = runs
        .iter()
        .rfind(|r| r.node == "solo" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        .expect("solo received node.wireguard_converge");
    assert!(solo_wg.params.get("listen_port").is_none());
    assert!(solo_wg.params.get("lan_peers").is_none());

    assert!(
        runs.iter().all(|r| r.node != "nick"),
        "Hub must not push config to agentless macOS members"
    );

    // Verify firewall.cluster_lan rules sent to shark: UDP 51820 and TCP 4460 (bulk) from beast + nick, TCP 8480 &
    // 8443 from Router beast.
    let shark_fw = runs
        .iter()
        .rfind(|r| r.node == "shark" && r.kind == action::FIREWALL_CLUSTER_LAN)
        .expect("shark received firewall.cluster_lan");
    assert_eq!(
        shark_fw.params["allows"],
        json!([
            {"source": "192.168.6.20", "protocol": "tcp", "port": 4460},
            {"source": "192.168.6.20", "protocol": "tcp", "port": 8443},
            {"source": "192.168.6.20", "protocol": "tcp", "port": 8480},
            {"source": "192.168.6.20", "protocol": "udp", "port": 51820},
            {"source": "192.168.6.50", "protocol": "tcp", "port": 4460},
            {"source": "192.168.6.50", "protocol": "udp", "port": 51820},
        ])
    );
    // Router beast gets UDP 51820 and TCP 4460 from shark + nick, and no self Caddy TCP rule.
    let beast_fw = runs
        .iter()
        .rfind(|r| r.node == "beast" && r.kind == action::FIREWALL_CLUSTER_LAN)
        .expect("beast received firewall.cluster_lan");
    assert_eq!(
        beast_fw.params["allows"],
        json!([
            {"source": "192.168.6.40", "protocol": "tcp", "port": 4460},
            {"source": "192.168.6.40", "protocol": "udp", "port": 51820},
            {"source": "192.168.6.50", "protocol": "tcp", "port": 4460},
            {"source": "192.168.6.50", "protocol": "udp", "port": 51820},
        ])
    );

    // Clearing nick's lan_ip removes nick from shark's lan_peers and firewall rules.
    db::node_settings::set_lan_ip("nick", None).await.unwrap();
    let before = agent.runs().len();
    super::publish(&s, super::Push::Changed).await.unwrap();
    let after = &agent.runs()[before..];
    let shark_wg_after = after
        .iter()
        .find(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        .expect("shark re-converged after nick cleared lan_ip");
    assert_eq!(
        shark_wg_after.params["lan_peers"].as_array().unwrap().len(),
        1
    );
    assert_eq!(shark_wg_after.params["lan_peers"][0]["name"], "beast");
    let shark_fw_after = after
        .iter()
        .find(|r| r.node == "shark" && r.kind == action::FIREWALL_CLUSTER_LAN)
        .expect("shark firewall updated after nick cleared lan_ip");
    assert!(
        !shark_fw_after.params["allows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["source"] == "192.168.6.50")
    );
}

static CLUSTER_LAN_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static FAIL_CLUSTER_LAN_FIREWALL_ON: std::sync::Mutex<Option<&'static str>> =
    std::sync::Mutex::new(None);

fn cluster_lan_key(node: &str) -> String {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let byte = match node {
        "vpn" => 1u8,
        "a" | "beast" => 10u8,
        "b" | "shark" => 11u8,
        "nick" => 20u8,
        _ => 99u8,
    };
    STANDARD.encode([byte; 32])
}

fn cluster_lan_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new_with_node(|node, kind, params| match kind {
            action::VPN_CONVERGE => Ok(json!({
                "wireguard": {"public_key": cluster_lan_key("vpn")},
                "dns": {"digest": crate::vpn::zone::expected_digest(kind, params).unwrap_or_default()}
            })),
            action::NODE_WIREGUARD_CONVERGE => Ok(json!({
                "public_key": cluster_lan_key(node),
                "key_created": false
            })),
            action::FIREWALL_CLUSTER_LAN => {
                let mut fail = FAIL_CLUSTER_LAN_FIREWALL_ON.lock().unwrap();
                if *fail == Some(node) {
                    fail.take();
                    return Err(orbit_proto::ActionError::coded(
                        "action.unknown",
                        "unknown action: firewall.cluster_lan",
                    ));
                }
                Ok(json!({"changed": true}))
            }
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

async fn seed_two_member_lan_cluster(s: &crate::api::tests::TestState) -> i64 {
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    node("a", "10.44.0.10", Some("app-dev")).await;
    node("b", "10.44.0.11", Some("app-dev")).await;
    for (name, lan) in [("a", "192.168.6.10"), ("b", "192.168.6.11")] {
        db::node_settings::set_wireguard_key(name, &cluster_lan_key(name))
            .await
            .unwrap();
        db::node_settings::set_lan_ip(name, Some(lan.parse().unwrap()))
            .await
            .unwrap();
    }
    for name in ["vpn", "a", "b"] {
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_seen(name, "0.1.0", Utc::now())
            .await
            .unwrap();
    }
    store::set_settings(
        &store::Settings {
            address: "10.44.0.1/24".into(),
            listen_port: 51820,
            endpoint: Some("vpn.example.net:51820".into()),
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
    let cluster_id = clusters::insert(
        &clusters::Fields {
            name: "Pair".into(),
            tld: Some("test".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    for member in ["a", "b"] {
        clusters::add_member(cluster_id, member, Utc::now())
            .await
            .unwrap();
    }
    let (_, reply) = call(s, axum::http::Method::POST, "/api/v1/vpn/converge", None).await;
    let op = finished(s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    cluster_id
}

#[laravel::test(app = cluster_lan_agent)]
async fn removing_cluster_member_sends_empty_cluster_lan_allows_to_remaining_member(
    app: Application,
) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let cluster_id = seed_two_member_lan_cluster(&s).await;

    let initial = agent
        .runs()
        .into_iter()
        .rfind(|r| r.node == "a" && r.kind == action::FIREWALL_CLUSTER_LAN)
        .expect("a received initial firewall.cluster_lan");
    assert_eq!(
        initial.params["allows"],
        json!([
            {"source": "192.168.6.11", "protocol": "tcp", "port": 4460},
            {"source": "192.168.6.11", "protocol": "udp", "port": 51820}
        ])
    );

    clusters::remove_member(cluster_id, "b", Utc::now())
        .await
        .unwrap();
    let before = agent.runs().len();
    super::publish(&s, super::Push::Changed).await.unwrap();
    let after = &agent.runs()[before..];
    let a_fw = after
        .iter()
        .find(|r| r.node == "a" && r.kind == action::FIREWALL_CLUSTER_LAN)
        .expect("a received empty firewall.cluster_lan after b left");
    assert_eq!(a_fw.params["allows"], json!([]));

    // Reconnecting member converging individually also receives the empty list to clear stale rules.
    let before = agent.runs().len();
    super::converge_node(&s, "a", super::PeerConverge::IfChanged)
        .await
        .unwrap();
    let reconnect = &agent.runs()[before..];
    let a_reconnect_fw = reconnect
        .iter()
        .find(|r| r.node == "a" && r.kind == action::FIREWALL_CLUSTER_LAN)
        .expect("converge_node sends empty firewall.cluster_lan to clear stale rules");
    assert_eq!(a_reconnect_fw.params["allows"], json!([]));
}

#[laravel::test(app = cluster_lan_agent)]
async fn clearing_member_lan_ip_sends_empty_cluster_lan_allows_to_peer(app: Application) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let _cluster_id = seed_two_member_lan_cluster(&s).await;

    db::node_settings::set_lan_ip("b", None).await.unwrap();
    let before = agent.runs().len();
    super::publish(&s, super::Push::Changed).await.unwrap();
    let after = &agent.runs()[before..];
    let a_fw = after
        .iter()
        .find(|r| r.node == "a" && r.kind == action::FIREWALL_CLUSTER_LAN)
        .expect("a received empty firewall.cluster_lan after b cleared lan_ip");
    assert_eq!(a_fw.params["allows"], json!([]));
    let b_fw = after
        .iter()
        .find(|r| r.node == "b" && r.kind == action::FIREWALL_CLUSTER_LAN)
        .expect("b received empty firewall.cluster_lan after clearing its own lan_ip");
    assert_eq!(b_fw.params["allows"], json!([]));
}

#[laravel::test(app = cluster_lan_agent)]
async fn failed_cluster_lan_firewall_order_retries_on_unchanged_refresh(app: Application) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let _cluster_id = seed_two_member_lan_cluster(&s).await;
    let old_policy = store::settings().await.unwrap().unwrap().peer_policy;
    assert!(old_policy.is_some());

    // Change b's LAN IP so a new policy digest is computed, while a's old agent rejects firewall.cluster_lan.
    db::node_settings::set_lan_ip("b", Some("192.168.6.22".parse().unwrap()))
        .await
        .unwrap();
    *FAIL_CLUSTER_LAN_FIREWALL_ON.lock().unwrap() = Some("a");

    let before = agent.runs().len();
    let out = super::publish(&s, super::Push::Changed).await.unwrap();
    assert!(
        out["cluster_lan_firewall"]["a"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("firewall.cluster_lan")),
        "{out}"
    );
    assert_eq!(
        store::settings().await.unwrap().unwrap().peer_policy,
        None,
        "failed firewall order must clear the stale peer_policy digest without recording the new one"
    );
    assert!(
        agent.runs()[before..]
            .iter()
            .any(|r| r.node == "a" && r.kind == action::FIREWALL_CLUSTER_LAN)
    );

    // Next unchanged refresh against a now-working agent must send firewall.cluster_lan again and store the digest.
    let before = agent.runs().len();
    super::publish(&s, super::Push::Changed).await.unwrap();
    let runs = agent.runs();
    let retry_fw = runs[before..]
        .iter()
        .find(|r| r.node == "a" && r.kind == action::FIREWALL_CLUSTER_LAN)
        .expect("unchanged refresh must retry failed firewall.cluster_lan");
    assert_eq!(
        retry_fw.params["allows"],
        json!([
            {"source": "192.168.6.22", "protocol": "tcp", "port": 4460},
            {"source": "192.168.6.22", "protocol": "udp", "port": 51820}
        ])
    );
    let new_policy = store::settings().await.unwrap().unwrap().peer_policy;
    assert_ne!(new_policy, old_policy);

    // Once acknowledged, another unchanged refresh skips.
    let before = agent.runs().len();
    super::publish(&s, super::Push::Changed).await.unwrap();
    assert!(
        !agent.runs()[before..]
            .iter()
            .any(|r| r.kind == action::FIREWALL_CLUSTER_LAN)
    );
}

fn lan_state(node: &str, lan_addresses: &[&str]) -> orbit_proto::state::NodeState {
    let mut state: orbit_proto::state::NodeState = serde_json::from_value(json!({
        "node": node,
        "observed_at": Utc::now().to_rfc3339(),
        "roles": {},
        "tools": {},
        "settings": "",
    }))
    .unwrap();
    state.lan_addresses = lan_addresses.iter().map(|ip| ip.parse().unwrap()).collect();
    state
}

static FAIL_MACOS_LAN_PEERS_ON: std::sync::Mutex<Option<&'static str>> =
    std::sync::Mutex::new(None);

static NEXT_SHARK_KEY: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn macos_lan_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new_with_node(|node, kind, params| match kind {
            action::VPN_CONVERGE => Ok(json!({
                "wireguard": {"public_key": cluster_lan_key("vpn")},
                "dns": {"digest": crate::vpn::zone::expected_digest(kind, params).unwrap_or_default()}
            })),
            action::NODE_WIREGUARD_CONVERGE => {
                let replacement = if node == "shark" {
                    NEXT_SHARK_KEY.lock().unwrap().take()
                } else {
                    None
                };
                Ok(json!({
                    "key_created": replacement.is_some(),
                    "public_key": replacement.unwrap_or_else(|| cluster_lan_key(node)),
                }))
            }
            action::FIREWALL_CLUSTER_LAN => Ok(json!({"changed": true})),
            action::NODE_WIREGUARD_LAN_PEERS => {
                let mut fail = FAIL_MACOS_LAN_PEERS_ON.lock().unwrap();
                if *fail == Some(node) {
                    fail.take();
                    return Err(orbit_proto::ActionError::coded(
                        "node.unsupported_platform",
                        "node.wireguard_lan_peers is not supported on this macos agent",
                    ));
                }
                Ok(json!({"changed": true}))
            }
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

async fn wait_for_vpn_converge_settled() {
    for _ in 0..200 {
        let busy = db::sql(
            "SELECT 1 FROM operations WHERE kind = 'vpn.converge' AND status IN ('queued', 'running') LIMIT 1",
        )
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap();
        if busy.is_none() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("queued vpn.converge did not settle");
}

async fn seed_linux_and_macos_lan_cluster(s: &crate::api::tests::TestState) -> i64 {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let key = |b: u8| STANDARD.encode([b; 32]);
    let agent = s.bus.agent().unwrap();

    node("vpn", "10.44.0.1", Some("vpn")).await;
    node("beast", "10.44.0.10", Some("app-dev")).await;
    node("shark", "10.44.0.11", Some("app-dev")).await;
    // Managed online macOS cluster member (`agent = true`).
    node("nick", "10.44.0.20", None).await;
    db::node_settings::set_platform("nick", "macos")
        .await
        .unwrap();

    for (name, byte, lan) in [
        ("beast", 10u8, "192.168.6.20"),
        ("shark", 11u8, "192.168.6.40"),
        ("nick", 20u8, "192.168.6.50"),
    ] {
        db::node_settings::set_wireguard_key(name, &key(byte))
            .await
            .unwrap();
        db::node_settings::set_lan_ip(name, Some(lan.parse().unwrap()))
            .await
            .unwrap();
    }
    for name in ["vpn", "beast", "shark", "nick"] {
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_seen(name, "0.1.0", Utc::now())
            .await
            .unwrap();
    }
    store::set_settings(
        &store::Settings {
            address: "10.44.0.1/24".into(),
            listen_port: 51820,
            endpoint: Some("vpn.example.net:51820".into()),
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

    let cluster_id = clusters::insert(
        &clusters::Fields {
            name: "Dev".into(),
            tld: Some("test".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    for member in ["beast", "shark", "nick"] {
        clusters::add_member(cluster_id, member, Utc::now())
            .await
            .unwrap();
    }
    cluster_id
}

async fn converge_lan_cluster(s: &crate::api::tests::TestState) -> i64 {
    let cluster_id = seed_linux_and_macos_lan_cluster(s).await;
    let (_, reply) = call(s, axum::http::Method::POST, "/api/v1/vpn/converge", None).await;
    let op = finished(s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    cluster_id
}

#[laravel::test(app = macos_lan_agent)]
async fn lan_order_carries_node_lan_ip(app: Application) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    converge_lan_cluster(&s).await;
    let runs = s.bus.agent().unwrap().runs();
    let order = runs
        .iter()
        .find(|r| r.node == "nick" && r.kind == action::NODE_WIREGUARD_LAN_PEERS)
        .unwrap();
    assert_eq!(order.params["lan_ip"], "192.168.6.50");
}

#[laravel::test(app = macos_lan_agent)]
async fn lan_order_omits_lan_ip_when_unset(app: Application) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    converge_lan_cluster(&s).await;
    db::node_settings::set_lan_ip("nick", None).await.unwrap();
    super::converge_node(&s, "nick", super::PeerConverge::IfChanged)
        .await
        .unwrap();
    let runs = s.bus.agent().unwrap().runs();
    let order = runs
        .iter()
        .rfind(|r| r.node == "nick" && r.kind == action::NODE_WIREGUARD_LAN_PEERS)
        .unwrap();
    assert_eq!(order.params, json!({"lan_peers": []}));
}

#[laravel::test(app = macos_lan_agent)]
async fn lan_order_unchanged_peers_for_linux_and_mac(app: Application) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    converge_lan_cluster(&s).await;
    let runs = s.bus.agent().unwrap().runs();
    let linux = runs
        .iter()
        .find(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        .unwrap();
    let mac = runs
        .iter()
        .find(|r| r.node == "nick" && r.kind == action::NODE_WIREGUARD_LAN_PEERS)
        .unwrap();
    assert_eq!(linux.params["listen_port"], 51820);
    assert_eq!(mac.params["listen_port"], 51820);
    assert_eq!(
        linux.params["lan_peers"],
        json!([mac.params["lan_peers"][0]])
    );
    assert_eq!(linux.params["lan_peers"][0]["name"], "beast");
    assert_eq!(mac.params["lan_peers"][1]["name"], "shark");
    assert!(linux.params.get("lan_ip").is_none());
}

async fn disconnect_shark(s: &crate::api::tests::TestState) -> i64 {
    let cluster_id = converge_lan_cluster(s).await;
    let runs = s.bus.agent().unwrap().runs();
    let applied = runs
        .iter()
        .rfind(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        .unwrap();
    assert_eq!(applied.params["lan_peers"][0]["name"], "beast");
    let mut report = lan_state("shark", &[]);
    report.wireguard_peer = Some(orbit_proto::state::WireGuardPeerState {
        input_digest: super::wireguard_peer_input_digest(&applied.params).unwrap(),
        public_key: cluster_lan_key("shark"),
    });
    s.node_states.record(report, Utc::now());
    crate::presence::test_go_offline(s, "shark", Utc::now()).await;
    assert!(!s.presence.is_online("shark"));
    cluster_id
}

async fn reconnect_shark(
    s: &crate::api::tests::TestState,
    expected_hub_key: Option<&str>,
) -> (Option<Value>, Value) {
    let agent = s.bus.agent().unwrap();
    let before = agent.runs().len();
    super::publish(s, super::Push::Changed).await.unwrap();
    assert!(!agent.runs()[before..].iter().any(|r| r.node == "shark"));
    assert!(
        store::settings()
            .await
            .unwrap()
            .unwrap()
            .peer_policy
            .is_some()
    );

    let before = agent.runs().len();
    agent.hold_kind(action::FIREWALL_CLUSTER_LAN);
    assert!(
        crate::presence::test_come_online(s, "shark", Utc::now())
            .await
            .unwrap()
    );
    agent.wait_for_held_receipt().await;
    s.bus.release_held();
    let runs = agent.runs();
    let orders = &runs[before..];
    assert!(orders.iter().all(|r| r.node == "shark" || r.node == "vpn"));
    let mut hub_orders = orders.iter().filter(|r| r.kind == action::VPN_CONVERGE);
    if let Some(key) = expected_hub_key {
        let hub = hub_orders
            .next()
            .expect("hub must authorize Shark's replacement key");
        assert_eq!(hub.node, "vpn");
        let shark = hub.params["peers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "shark")
            .unwrap();
        assert_eq!(shark["public_key"], key);
    }
    assert!(hub_orders.next().is_none(), "unexpected extra hub converge");
    let peer = orders
        .iter()
        .find(|r| r.kind == action::NODE_WIREGUARD_CONVERGE);
    let firewall = orders
        .iter()
        .find(|r| r.kind == action::FIREWALL_CLUSTER_LAN)
        .unwrap();
    assert_eq!(firewall.node, "shark");
    (
        peer.map(|r| {
            assert_eq!(r.node, "shark");
            r.params.clone()
        }),
        firewall.params.clone(),
    )
}

#[laravel::test(app = macos_lan_agent)]
async fn linux_member_reconnect_gets_new_peers_and_cluster_lan_order(app: Application) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    disconnect_shark(&s).await;
    s.node_states
        .record(lan_state("nick", &["192.168.6.50"]), Utc::now());
    let (peer, firewall) = reconnect_shark(&s, None).await;
    assert_eq!(peer.unwrap()["lan_peers"][1]["name"], "nick");
    assert!(!firewall["allows"].as_array().unwrap().is_empty());
}

#[laravel::test(app = macos_lan_agent)]
async fn linux_member_reconnect_authorizes_replacement_key_on_hub(app: Application) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    disconnect_shark(&s).await;
    s.node_states
        .record(lan_state("nick", &["192.168.6.50"]), Utc::now());
    let replacement = cluster_lan_key("replacement");
    *NEXT_SHARK_KEY.lock().unwrap() = Some(replacement.clone());
    let (peer, firewall) = reconnect_shark(&s, Some(&replacement)).await;
    assert_eq!(peer.unwrap()["lan_peers"][1]["name"], "nick");
    assert!(!firewall["allows"].as_array().unwrap().is_empty());
}

#[laravel::test(app = macos_lan_agent)]
async fn linux_member_reconnect_without_changes_sends_no_peer_converge(app: Application) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    disconnect_shark(&s).await;
    let (peer, firewall) = reconnect_shark(&s, None).await;
    assert_eq!(peer, None);
    assert!(!firewall["allows"].as_array().unwrap().is_empty());
}

#[laravel::test(app = macos_lan_agent)]
async fn linux_member_reconnect_after_cluster_removal_clears_allows_and_peers(app: Application) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    let cluster_id = disconnect_shark(&s).await;
    clusters::remove_member(cluster_id, "shark", Utc::now())
        .await
        .unwrap();
    let (peer, firewall) = reconnect_shark(&s, None).await;
    let peer = peer.unwrap();
    assert!(peer.get("listen_port").is_none());
    assert!(peer.get("lan_peers").is_none());
    assert_eq!(firewall["allows"], json!([]));
}

#[laravel::test(app = macos_lan_agent)]
async fn macos_member_receives_lan_peers_and_listen_port_without_touching_hub_peer(
    app: Application,
) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let key = |b: u8| STANDARD.encode([b; 32]);
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let cluster_id = seed_linux_and_macos_lan_cluster(&s).await;

    let (_, reply) = call(&s, axum::http::Method::POST, "/api/v1/vpn/converge", None).await;
    let op = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");

    let runs = agent.runs();
    // macOS member never receives node.wireguard_converge (its hand-imported config owns the hub peer).
    assert!(
        !runs
            .iter()
            .any(|r| r.node == "nick" && r.kind == action::NODE_WIREGUARD_CONVERGE),
        "Hub must not send node.wireguard_converge to macOS member"
    );
    // macOS member receives node.wireguard_lan_peers carrying its LAN address, listen port and peers.
    let nick_lan = runs
        .iter()
        .rfind(|r| r.node == "nick" && r.kind == action::NODE_WIREGUARD_LAN_PEERS)
        .expect("nick received node.wireguard_lan_peers");
    assert_eq!(
        nick_lan.params,
        json!({
            "lan_ip": "192.168.6.50",
            "listen_port": 51820,
            "lan_peers": [
                {
                    "name": "beast",
                    "public_key": key(10),
                    "endpoint": "192.168.6.20:51820",
                    "allowed_ips": "10.44.0.10/32"
                },
                {
                    "name": "shark",
                    "public_key": key(11),
                    "endpoint": "192.168.6.40:51820",
                    "allowed_ips": "10.44.0.11/32"
                }
            ]
        })
    );
    assert!(nick_lan.params.get("hub").is_none());
    assert!(nick_lan.params.get("address").is_none());
    assert!(nick_lan.params.get("dns").is_none());

    // Removing nick from the Cluster pushes an empty lan_peers list without listen_port.
    clusters::remove_member(cluster_id, "nick", Utc::now())
        .await
        .unwrap();
    let before = agent.runs().len();
    super::publish(&s, super::Push::Changed).await.unwrap();
    let after_leave = agent.runs();
    let nick_cleared = after_leave[before..]
        .iter()
        .find(|r| r.node == "nick" && r.kind == action::NODE_WIREGUARD_LAN_PEERS)
        .expect("nick received empty node.wireguard_lan_peers after leaving Cluster");
    assert_eq!(
        nick_cleared.params,
        json!({"lan_ip": "192.168.6.50", "lan_peers": []})
    );
}

#[laravel::test(app = macos_lan_agent)]
async fn old_macos_agent_answering_unsupported_platform_is_retried_on_next_refresh(
    app: Application,
) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let _cluster_id = seed_linux_and_macos_lan_cluster(&s).await;

    // First converge: old macOS agent rejects node.wireguard_lan_peers with node.unsupported_platform.
    *FAIL_MACOS_LAN_PEERS_ON.lock().unwrap() = Some("nick");
    let (_, reply) = call(&s, axum::http::Method::POST, "/api/v1/vpn/converge", None).await;
    let op = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert!(
        op["result"]["macos_lan_peers"]["nick"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("node.wireguard_lan_peers")),
        "{op}"
    );
    assert_eq!(
        store::settings().await.unwrap().unwrap().peer_policy,
        None,
        "node.unsupported_platform on macOS must not advance peer_policy so refresh retries"
    );

    // Next unchanged refresh against an upgraded agent retries and stores peer_policy.
    let before = agent.runs().len();
    super::publish(&s, super::Push::Changed).await.unwrap();
    let after_retry = agent.runs();
    let retry = after_retry[before..]
        .iter()
        .find(|r| r.node == "nick" && r.kind == action::NODE_WIREGUARD_LAN_PEERS)
        .expect("unchanged refresh must retry failed node.wireguard_lan_peers");
    assert_eq!(retry.params["listen_port"], 51820);
    assert_eq!(retry.params["lan_peers"].as_array().unwrap().len(), 2);
    assert!(
        store::settings()
            .await
            .unwrap()
            .unwrap()
            .peer_policy
            .is_some()
    );

    // Once acknowledged, another unchanged refresh skips.
    let before = agent.runs().len();
    super::publish(&s, super::Push::Changed).await.unwrap();
    assert!(
        !agent.runs()[before..]
            .iter()
            .any(|r| r.kind == action::NODE_WIREGUARD_LAN_PEERS)
    );
}

#[laravel::test(app = macos_lan_agent)]
async fn macos_lan_presence_gates_linux_lan_peers_and_pushes_on_state_events(app: Application) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let _cluster_id = seed_linux_and_macos_lan_cluster(&s).await;

    // 1. Before nick reports lan_addresses, nick is excluded from Linux members' lan_peers.
    let (_, reply) = call(&s, axum::http::Method::POST, "/api/v1/vpn/converge", None).await;
    let op = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");

    let view = super::view(&s).await.unwrap();
    let shark_peers = view["lan_peers"]["shark"].as_array().unwrap();
    assert_eq!(shark_peers.len(), 1, "{view}");
    assert_eq!(shark_peers[0]["name"], "beast");
    let shark_wg = agent
        .runs()
        .into_iter()
        .rfind(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        .expect("shark converged");
    assert_eq!(shark_wg.params["lan_peers"].as_array().unwrap().len(), 1);
    assert_eq!(shark_wg.params["lan_peers"][0]["name"], "beast");

    // 2. Reporting an off-LAN address (e.g. hotspot) keeps nick excluded and pushes nothing.
    let before = agent.runs().len();
    crate::presence::test_report(&s, lan_state("nick", &["172.20.10.2"]), Utc::now())
        .await
        .unwrap();
    tokio::task::yield_now().await;
    wait_for_vpn_converge_settled().await;
    assert!(
        agent.runs()[before..].is_empty(),
        "off-LAN address must not trigger a peer push"
    );

    // 3. Reporting nick's home lan_ip triggers an event-driven refresh that adds nick to Linux peers.
    let before = agent.runs().len();
    crate::presence::test_report(&s, lan_state("nick", &["192.168.6.50"]), Utc::now())
        .await
        .unwrap();
    for _ in 0..200 {
        if agent.runs()[before..]
            .iter()
            .any(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    wait_for_vpn_converge_settled().await;
    let runs_after_home = agent.runs();
    let shark_with_nick = runs_after_home[before..]
        .iter()
        .rfind(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        .expect("shark received updated lan_peers when nick reported its lan_ip");
    let names: Vec<&str> = shark_with_nick.params["lan_peers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["beast", "nick"]);

    // 4. Leaving home (lan_addresses no longer includes lan_ip) pushes removal of nick from Linux peers.
    let before = agent.runs().len();
    crate::presence::test_report(&s, lan_state("nick", &["172.20.10.2"]), Utc::now())
        .await
        .unwrap();
    for _ in 0..200 {
        if agent.runs()[before..]
            .iter()
            .any(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    wait_for_vpn_converge_settled().await;
    let runs_after_away = agent.runs();
    let shark_without_nick = runs_after_away[before..]
        .iter()
        .rfind(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        .expect("shark received updated lan_peers when nick left its LAN");
    let names: Vec<&str> = shark_without_nick.params["lan_peers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["beast"]);
}

#[laravel::test(app = macos_lan_agent)]
async fn partial_mac_failure_does_not_skip_withdrawal_when_policy_reverts(app: Application) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let _cluster_id = seed_linux_and_macos_lan_cluster(&s).await;

    // Policy A (nick off-LAN) is converged and acknowledged.
    let (_, reply) = call(&s, axum::http::Method::POST, "/api/v1/vpn/converge", None).await;
    let op = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let policy_a = store::settings().await.unwrap().unwrap().peer_policy;
    assert!(policy_a.is_some(), "policy A must be acknowledged");

    // Policy B (nick present on LAN) is partly applied: Linux accepts nick, old Mac rejects its order.
    *FAIL_MACOS_LAN_PEERS_ON.lock().unwrap() = Some("nick");
    let before_b = agent.runs().len();
    crate::presence::test_report(&s, lan_state("nick", &["192.168.6.50"]), Utc::now())
        .await
        .unwrap();
    for _ in 0..200 {
        if agent.runs()[before_b..]
            .iter()
            .any(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    wait_for_vpn_converge_settled().await;
    let runs_b = agent.runs();
    let shark_b = runs_b[before_b..]
        .iter()
        .rfind(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        .expect("shark received policy B with nick");
    let names_b: Vec<&str> = shark_b.params["lan_peers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names_b, ["beast", "nick"]);
    // Stored digest must have been cleared before fanning out B (not left as policy A).
    assert_eq!(
        store::settings().await.unwrap().unwrap().peer_policy,
        None,
        "partial delivery must leave peer_policy cleared"
    );

    // Policy reverts to A (nick left home): refresh must NOT skip and must withdraw nick from Linux.
    let before_revert = agent.runs().len();
    crate::presence::test_report(&s, lan_state("nick", &["172.20.10.2"]), Utc::now())
        .await
        .unwrap();
    for _ in 0..200 {
        if agent.runs()[before_revert..]
            .iter()
            .any(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    wait_for_vpn_converge_settled().await;
    let runs_revert = agent.runs();
    let shark_revert = runs_revert[before_revert..]
        .iter()
        .rfind(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        .expect("reverting to policy A after partial B must send Linux the withdrawal");
    let names_revert: Vec<&str> = shark_revert.params["lan_peers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names_revert, ["beast"]);
    assert_eq!(
        store::settings().await.unwrap().unwrap().peer_policy,
        policy_a
    );
}

#[laravel::test(app = macos_lan_agent)]
async fn offline_macos_member_receives_clearing_order_on_reconnect(app: Application) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let cluster_id = seed_linux_and_macos_lan_cluster(&s).await;

    // Initial converge succeeds while nick is online and in the Cluster.
    let (_, reply) = call(&s, axum::http::Method::POST, "/api/v1/vpn/converge", None).await;
    let op = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert!(
        agent
            .runs()
            .iter()
            .any(|r| r.node == "nick" && r.kind == action::NODE_WIREGUARD_LAN_PEERS)
    );

    // nick goes offline, then leaves the Cluster while disconnected.
    crate::presence::test_go_offline(&s, "nick", Utc::now()).await;
    assert!(!s.presence.is_online("nick"));
    clusters::remove_member(cluster_id, "nick", Utc::now())
        .await
        .unwrap();
    let before_offline_push = agent.runs().len();
    super::publish(&s, super::Push::Changed).await.unwrap();
    assert!(
        !agent.runs()[before_offline_push..]
            .iter()
            .any(|r| r.node == "nick"),
        "offline nick is skipped during fleet push"
    );
    // Fleet peer_policy digest is now recorded for the post-removal state.
    assert!(
        store::settings()
            .await
            .unwrap()
            .unwrap()
            .peer_policy
            .is_some()
    );

    // nick reconnects with no other change and no explicit converge: Hub sends the clearing order.
    let before_reconnect = agent.runs().len();
    assert!(
        crate::presence::test_come_online(&s, "nick", Utc::now())
            .await
            .unwrap()
    );
    for _ in 0..200 {
        if agent.runs()[before_reconnect..]
            .iter()
            .any(|r| r.node == "nick" && r.kind == action::NODE_WIREGUARD_LAN_PEERS)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let runs_reconnect = agent.runs();
    let cleared = runs_reconnect[before_reconnect..]
        .iter()
        .find(|r| r.node == "nick" && r.kind == action::NODE_WIREGUARD_LAN_PEERS)
        .expect("reconnecting Mac must receive clearing node.wireguard_lan_peers");
    assert_eq!(
        cleared.params,
        json!({"lan_ip": "192.168.6.50", "lan_peers": []})
    );
}

#[laravel::test(app = macos_lan_agent)]
async fn kv_reseed_reconciles_off_lan_departure_missed_during_watch_outage(app: Application) {
    let _serial = CLUSTER_LAN_TEST_LOCK.lock().await;
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let _cluster_id = seed_linux_and_macos_lan_cluster(&s).await;

    // Converge with nick present on LAN so Linux peers hold nick's /32 and peer_policy is stored.
    s.node_states
        .record(lan_state("nick", &["192.168.6.50"]), Utc::now());
    let (_, reply) = call(&s, axum::http::Method::POST, "/api/v1/vpn/converge", None).await;
    let op = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let shark_before = agent
        .runs()
        .into_iter()
        .rfind(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        .expect("shark converged with nick");
    let names_before: Vec<&str> = shark_before.params["lan_peers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names_before, ["beast", "nick"]);

    // During a KV watch outage, nick departs the LAN; reseed ingests the new snapshot with
    // queue_events=false and reconciles desired peer policy once, withdrawing nick from Linux.
    let before_reseed = agent.runs().len();
    crate::presence::test_reseed_node_states(
        &s,
        vec![lan_state("nick", &["172.20.10.2"])],
        Utc::now(),
    )
    .await
    .unwrap();
    for _ in 0..200 {
        if agent.runs()[before_reseed..]
            .iter()
            .any(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    wait_for_vpn_converge_settled().await;
    let runs_reseed = agent.runs();
    let shark_after = runs_reseed[before_reseed..]
        .iter()
        .rfind(|r| r.node == "shark" && r.kind == action::NODE_WIREGUARD_CONVERGE)
        .expect("reseed must withdraw nick from Linux after departure during outage");
    let names_after: Vec<&str> = shark_after.params["lan_peers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names_after, ["beast"]);

    // A subsequent reseed with unchanged state suppresses delivery via digest comparison.
    let before_noop = agent.runs().len();
    crate::presence::test_reseed_node_states(
        &s,
        vec![lan_state("nick", &["172.20.10.2"])],
        Utc::now(),
    )
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    wait_for_vpn_converge_settled().await;
    assert!(
        agent.runs()[before_noop..].is_empty(),
        "unchanged reseed must suppress delivery"
    );
}

use axum::http::{Method, StatusCode};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use laravel::Application;
use orbit_hub_test_support::seed_private_dns_record;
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
    // Enrollment gives the hub `dns` with `vpn`: its WireGuard address is every peer's private resolver.
    if role == Some("vpn") {
        db::set_role(name, "dns", "active", Utc::now())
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
    seed_private_dns_record("record", "hub.orbit", "10.44.0.2", "").await;
    seed_private_dns_record("record", "executor.nckrtl.com", "10.44.0.5", "").await;
    seed_private_dns_record("record", "shop.example.com", "10.44.0.5", "").await;
    seed_private_dns_record("suffix", "test", "10.44.0.5", "").await;
    seed_private_dns_record("record", "shop.example.com", "192.168.6.20", "beast").await;
    seed_private_dns_record("suffix", "test", "192.168.6.20", "beast").await;
}

fn vpn_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new(|kind, params| match kind {
            action::VPN_CONVERGE => Ok(json!({
                "wireguard": {"public_key": key(1)},
                "dns": {"digest": crate::vpn::zone::expected_digest(kind, params).unwrap_or_default()}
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
    // A stored `hub.orbit` answer no longer claims the name: only the serving host answers it.
    assert_eq!(
        runs[0].params["dns"]["records"]["hub.orbit"],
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
    let wg_runs: Vec<_> = runs
        .iter()
        .filter(|r| r.kind != action::FIREWALL_APPLY)
        .collect();
    assert_eq!(
        wg_runs.len(),
        4,
        "an endpoint-only change sends no hub order"
    );
    assert_eq!(wg_runs[3].kind, action::NODE_WIREGUARD_CONVERGE);
    assert_eq!(
        wg_runs[3].params["hub"]["endpoint"],
        "vpn-next.example.net:51820"
    );
    assert!(
        wg_runs[3].params["dns"]["domains"]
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
    };
    vpn::cluster_dns_switch(&s, &answer).await.unwrap();
    let sent = agent.runs();
    assert_eq!(sent[1].params["dns"]["suffixes"]["test"], "10.44.0.6");
    // Cluster members receive the Router's WireGuard address (10.44.0.6), not a LAN override.
    assert!(
        sent[1].params["dns"]["overrides"]
            .get("beast")
            .and_then(|o| o.get("test"))
            .is_none(),
        "{}",
        sent[1].params["dns"]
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

/// Peers answer with their own key. The `dns` node's LAN listener answers `beast` but not `shark`.
fn resolver_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new_with_node(|node, kind, params| match kind {
            action::VPN_CONVERGE => Ok(json!({
                "wireguard": {"public_key": key(1)},
                "dns": {"digest": crate::vpn::zone::expected_digest(kind, params).unwrap_or_default()}
            })),
            action::NODE_WIREGUARD_CONVERGE => {
                let checked = !params["dns"]["check"].is_null();
                if checked && node == "shark" {
                    return Err(orbit_proto::ActionError::from(
                        "dns.private_unresolved: vpn.orbit",
                    ));
                }
                let byte = match node {
                    "beast" => 33,
                    "shark" => 34,
                    _ => 35,
                };
                Ok(json!({
                    "public_key": key(byte),
                    "dns": {"server": params["dns"]["server"], "checked": checked}
                }))
            }
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// A converged VPN whose hub `vpn` also serves `dns` at `10.44.0.1` and on its LAN at `192.168.6.1`, with the online
/// peers `beast` (`10.44.0.5`) and `shark` (`10.44.0.17`).
async fn resolver_fleet(s: &crate::api::tests::TestState) {
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    db::node_settings::set_lan_ip("vpn", Some("192.168.6.1".parse().unwrap()))
        .await
        .unwrap();
    node("beast", "10.44.0.5", None).await;
    node("shark", "10.44.0.17", None).await;
    for name in ["vpn", "beast", "shark"] {
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
    }
    for name in ["beast", "shark"] {
        crate::presence::test_seen(name, "0.1.0", Utc::now())
            .await
            .unwrap();
    }
    seed_existing_vpn().await;
    let (status, reply) = call(s, Method::POST, CONVERGE, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
}

async fn patch_node(
    s: &crate::api::tests::TestState,
    node: &str,
    body: Value,
) -> (StatusCode, Value) {
    call(
        s,
        Method::PATCH,
        &format!("/api/v1/nodes/{node}"),
        Some(body),
    )
    .await
}

/// The orders sent after the first `before`, once there are `count` of them: a restore is sent in the background.
async fn runs_after(agent: &Agent, before: usize, count: usize) -> Vec<crate::bus::fake::Run> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let runs = agent.runs();
            if runs.len() >= before + count {
                break runs[before..].to_vec();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the orders arrive")
}

fn stored_override(node: &db::Node) -> Option<&str> {
    node.dns_server_override.as_deref()
}

#[laravel::test(app = resolver_agent)]
async fn each_peer_gets_its_own_resolver_and_an_override_converges_only_its_node(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    resolver_fleet(&s).await;
    let peers: Vec<_> = agent
        .runs()
        .into_iter()
        .filter(|r| r.kind == action::NODE_WIREGUARD_CONVERGE)
        .collect();
    assert_eq!(peers.len(), 2);
    for run in &peers {
        assert_eq!(run.params["dns"]["server"], "10.44.0.1", "{}", run.node);
        assert!(run.params["dns"].get("check").is_none(), "{}", run.node);
    }
    let policy = store::settings().await.unwrap().unwrap().peer_policy;
    assert!(policy.is_some());

    // An override sends one order, to that node only: the shared policy and the other peer stay as they are.
    let before = agent.runs().len();
    let (status, reply) =
        patch_node(&s, "beast", json!({"dns_server_override": "192.168.6.1"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["dns_server_override"], "192.168.6.1");
    assert_eq!(reply["data"]["dns_server"], "192.168.6.1");
    assert_eq!(reply["meta"]["dns_server_converge"]["dns"]["checked"], true);
    let sent = agent.runs()[before..].to_vec();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].node, "beast");
    assert_eq!(sent[0].kind, action::NODE_WIREGUARD_CONVERGE);
    assert_eq!(sent[0].params["dns"]["server"], "192.168.6.1");
    assert_eq!(sent[0].params["dns"]["check"]["private"], "vpn.orbit");
    assert_eq!(sent[0].params["dns"]["check"]["public"], "example.com");
    assert_eq!(
        store::settings().await.unwrap().unwrap().peer_policy,
        policy
    );
    // The `dns` node keeps the LAN address a node resolves at.
    let (status, reply) = patch_node(&s, "vpn", json!({"lan_ip": "192.168.6.2"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "node.dns_server_override_in_use");
    let (_, shark) = call(&s, Method::GET, "/api/v1/nodes/shark", None).await;
    assert_eq!(shark["data"]["dns_server"], "10.44.0.1");
    assert_eq!(shark["data"]["dns_server_override"], Value::Null);

    // A fleet-wide push keeps each peer's own resolver.
    let (_, reply) = call(&s, Method::POST, CONVERGE, None).await;
    finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    let pushed = agent.runs();
    let last = |node: &str| {
        pushed
            .iter()
            .rfind(|r| r.node == node && r.kind == action::NODE_WIREGUARD_CONVERGE)
            .unwrap()
            .params["dns"]["server"]
            .clone()
    };
    assert_eq!(last("beast"), "192.168.6.1");
    assert_eq!(last("shark"), "10.44.0.1");

    // Omitted preserves the override.
    let (status, reply) = patch_node(&s, "beast", json!({"lan_ip": "192.168.6.40"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["dns_server_override"], "192.168.6.1");

    // `null` clears it back to the `dns` node's WireGuard address.
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "beast", json!({"dns_server_override": null})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["dns_server_override"], Value::Null);
    assert_eq!(reply["data"]["dns_server"], "10.44.0.1");
    let sent = agent.runs()[before..].to_vec();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].node, "beast");
    assert_eq!(sent[0].params["dns"]["server"], "10.44.0.1");
    assert!(sent[0].params["dns"].get("check").is_none());

    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "beast", json!({"dns_server_override": null})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["meta"]["skipped"], "node.unchanged");
    assert_eq!(agent.runs().len(), before);
}

#[laravel::test(app = resolver_agent)]
async fn a_resolver_override_must_be_an_address_the_dns_node_proves_it_serves(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    resolver_fleet(&s).await;
    let before = agent.runs().len();
    for (body, status, code) in [
        (
            "10.44.0.17",
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
        (
            "192.168.6.2",
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
        (
            "8.8.8.8",
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
    ] {
        let (got, reply) = patch_node(&s, "beast", json!({"dns_server_override": body})).await;
        assert_eq!(got, status, "{body}: {reply}");
        assert_eq!(reply["error"]["code"], code, "{body}");
    }
    let (status, reply) = patch_node(&s, "vpn", json!({"dns_server_override": "10.44.0.1"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "node.dns_server_override_unmanaged");
    assert_eq!(agent.runs().len(), before, "a refusal sends nothing");
    assert_eq!(
        stored_override(&db::get_node("beast").await.unwrap().unwrap()),
        None
    );

    // `shark` cannot reach the LAN listener: the change is undone and `shark` gets its previous resolver back.
    let (status, reply) =
        patch_node(&s, "shark", json!({"dns_server_override": "192.168.6.1"})).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    assert_eq!(
        reply["error"]["code"],
        "node.dns_server_override_unreachable"
    );
    assert_eq!(
        stored_override(&db::get_node("shark").await.unwrap().unwrap()),
        None
    );
    let sent = runs_after(agent, before, 2).await;
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent.iter().all(|r| r.node == "shark"));
    assert_eq!(sent[0].params["dns"]["server"], "192.168.6.1");
    assert_eq!(sent[1].params["dns"]["server"], "10.44.0.1");

    // A LAN resolver is proven from the node, so an offline node cannot take one. Its WireGuard address needs no
    // proof: the node gets it when it comes back.
    node("cold", "10.44.0.19", None).await;
    let (status, reply) =
        patch_node(&s, "cold", json!({"dns_server_override": "192.168.6.1"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "node.offline");
    let (status, reply) = patch_node(&s, "cold", json!({"dns_server_override": "10.44.0.1"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(
        reply["meta"]["dns_server_converge"]["error"].is_string(),
        "{reply}"
    );
    assert_eq!(
        stored_override(&db::get_node("cold").await.unwrap().unwrap()),
        Some("10.44.0.1")
    );
    db::record_seal_key("cold", &agent.seal_key("cold"))
        .await
        .unwrap();
    vpn::converge_node(&s, "cold", vpn::PeerConverge::IfChanged)
        .await
        .unwrap();
    let recovered = agent
        .runs()
        .into_iter()
        .rfind(|r| r.node == "cold")
        .unwrap();
    assert_eq!(recovered.params["dns"]["server"], "10.44.0.1");
}

#[laravel::test(app = resolver_agent)]
async fn no_or_several_dns_nodes_refuse_a_resolver_instead_of_using_the_hub(app: Application) {
    let s = state(&app).await;
    resolver_fleet(&s).await;
    db::delete_role("vpn", "dns").await.unwrap();
    let (status, reply) =
        patch_node(&s, "beast", json!({"dns_server_override": "10.44.0.1"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "dns.owner_missing");
    let error = vpn::converge_node(&s, "beast", vpn::PeerConverge::Full)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "dns.owner_missing");
    let (_, beast) = call(&s, Method::GET, "/api/v1/nodes/beast", None).await;
    assert_eq!(beast["data"]["dns_server"], Value::Null);

    for holder in ["vpn", "shark"] {
        db::set_role(holder, "dns", "active", Utc::now())
            .await
            .unwrap();
    }
    let (status, reply) = patch_node(&s, "beast", json!({"dns_server_override": null})).await;
    assert_eq!(status, StatusCode::OK, "null is no change: {reply}");
    let (status, reply) =
        patch_node(&s, "beast", json!({"dns_server_override": "10.44.0.1"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "dns.owner_ambiguous");
    let error = vpn::converge_node(&s, "beast", vpn::PeerConverge::Full)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "dns.owner_ambiguous");
}

#[laravel::test(app = resolver_agent)]
async fn an_unanswered_lan_resolver_is_undone_and_the_restore_follows_the_order_in_flight(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    resolver_fleet(&s).await;
    agent.hold_kind(action::NODE_WIREGUARD_CONVERGE);
    let before = agent.runs().len();

    // The node takes the order but gives no proof in time: the request is refused and nothing unproven stays stored.
    let (status, reply) =
        patch_node(&s, "beast", json!({"dns_server_override": "192.168.6.1"})).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    assert_eq!(
        reply["error"]["code"],
        "node.dns_server_override_unreachable"
    );
    assert_eq!(
        stored_override(&db::get_node("beast").await.unwrap().unwrap()),
        None
    );
    let sent = agent.runs()[before..].to_vec();
    assert_eq!(
        sent.len(),
        1,
        "the restore waits for the order in flight: {sent:?}"
    );
    assert_eq!(sent[0].params["dns"]["server"], "192.168.6.1");

    // Once the node answers that order, it gets its previous resolver after it.
    s.bus.release_held();
    let restore = runs_after(agent, before, 2).await[1].clone();
    assert_eq!(restore.node, "beast");
    assert_eq!(restore.kind, action::NODE_WIREGUARD_CONVERGE);
    assert_eq!(restore.params["dns"]["server"], "10.44.0.1");
    assert!(restore.params["dns"].get("check").is_none());
    assert_eq!(
        stored_override(&db::get_node("beast").await.unwrap().unwrap()),
        None
    );
}

// The independent DNS publisher (`dns.converge`) and the older agent's `vpn.converge` fallback.

/// While set, the hub named `darkhub` (one test's alone) refuses `vpn.converge`, as a hub that cannot take orders.
static DARKHUB_OFFLINE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Every agent answers the digest of the zone it was sent, except `stale`, which answers another one.
fn dns_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new_with_node(|node, kind, params| match kind {
            action::VPN_CONVERGE
                if node == "darkhub"
                    && DARKHUB_OFFLINE.load(std::sync::atomic::Ordering::SeqCst) =>
            {
                Err(orbit_proto::ActionError::coded(
                    "agent.offline",
                    "the hub takes no orders",
                ))
            }
            action::VPN_CONVERGE => {
                let mut out = json!({"wireguard": {"public_key": key(1)}});
                if let Some(digest) = vpn::zone::expected_digest(kind, params) {
                    out["dns"] = json!({"digest": digest});
                }
                Ok(out)
            }
            action::DNS_CONVERGE => {
                let digest = if node == "stale" {
                    "0".repeat(64)
                } else {
                    vpn::zone::expected_digest(kind, params).unwrap()
                };
                Ok(json!({"digest": digest, "served_by": "orbit-dns"}))
            }
            action::NODE_WIREGUARD_CONVERGE => Ok(json!({"public_key": key(33)})),
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// `node`'s agent reports the `dns.converge` capability.
fn upgraded(s: &crate::api::tests::TestState, node: &str) {
    s.node_states.record_known_roles(
        node,
        orbit_proto::state::KnownRoles {
            known_roles: Some(orbit_proto::ROLES.iter().map(|&r| r.to_owned()).collect()),
            capabilities: orbit_proto::CAPABILITIES
                .iter()
                .map(|&c| c.to_owned())
                .collect(),
            apple_signing_team_id: None,
            apple_signing_targets: Vec::new(),
            app_install_targets: Vec::new(),
            ios_delivery_targets: Default::default(),
        },
    );
}

/// The hub `hub` (`10.44.0.1`, holding only `vpn`) and `dns_holder` holding `dns` at `10.44.0.9`.
async fn split_fleet(s: &crate::api::tests::TestState, hub: &str, dns_holder: &str) {
    let agent = s.bus.agent().unwrap();
    db::insert_node(hub, hub, &[], Utc::now()).await.unwrap();
    store::set_wireguard_ip(hub, Some("10.44.0.1".parse().unwrap()))
        .await
        .unwrap();
    db::set_role(hub, "vpn", "active", Utc::now())
        .await
        .unwrap();
    node(dns_holder, "10.44.0.9", Some("dns")).await;
    for name in [hub, dns_holder] {
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
    }
    seed_existing_vpn().await;
    if hub != "vpn" {
        let mut settings = store::settings().await.unwrap().unwrap();
        settings.hub_node = Some(hub.into());
        store::set_settings(&settings, Utc::now()).await.unwrap();
    }
}

async fn converge(s: &crate::api::tests::TestState) -> Value {
    let (status, reply) = call(s, Method::POST, CONVERGE, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    finished(s, reply["data"]["id"].as_str().unwrap()).await
}

#[laravel::test(app = dns_agent)]
async fn an_older_hub_agent_keeps_private_dns_inside_vpn_converge(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    db::record_seal_key("vpn", &agent.seal_key("vpn"))
        .await
        .unwrap();
    seed_existing_vpn().await;
    // No capability reported: an agent from before `dns.converge` during a rolling upgrade.
    let outcome = converge(&s).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    let runs = agent.runs();
    assert!(
        runs.iter().all(|r| r.kind != action::DNS_CONVERGE),
        "{runs:?}"
    );
    let hub = runs
        .iter()
        .find(|r| r.kind == action::VPN_CONVERGE)
        .unwrap();
    assert_eq!(hub.params["dns"]["suffixes"]["test"], "10.44.0.5");
    let settings = store::settings().await.unwrap().unwrap();
    assert_eq!(
        settings.zone_digest,
        vpn::zone::expected_digest(action::VPN_CONVERGE, &hub.params)
    );
    assert_eq!(store::dns_applied().await.unwrap(), None);
}

#[laravel::test(app = dns_agent)]
async fn an_upgraded_hub_gets_the_zone_in_dns_converge_and_a_vpn_converge_without_it(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    db::node_settings::set_lan_ip("vpn", Some("192.168.6.1".parse().unwrap()))
        .await
        .unwrap();
    db::record_seal_key("vpn", &agent.seal_key("vpn"))
        .await
        .unwrap();
    seed_existing_vpn().await;
    upgraded(&s, "vpn");
    let outcome = converge(&s).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    let runs = agent.runs();
    let hub = runs
        .iter()
        .find(|r| r.kind == action::VPN_CONVERGE)
        .unwrap();
    assert!(hub.params.get("dns").is_none(), "{}", hub.params);
    let dns: Vec<_> = runs
        .iter()
        .filter(|r| r.kind == action::DNS_CONVERGE)
        .collect();
    assert_eq!(dns.len(), 1, "{runs:?}");
    assert_eq!(dns[0].node, "vpn");
    assert_eq!(dns[0].params["listen"], "10.44.0.1");
    assert_eq!(dns[0].params["lan"], "192.168.6.1");
    assert_eq!(dns[0].params["zone"]["suffixes"]["test"], "10.44.0.5");
    let applied = store::dns_applied().await.unwrap();
    assert!(applied.is_some());
    assert_eq!(
        store::settings().await.unwrap().unwrap().zone_digest,
        vpn::zone::expected_digest(action::DNS_CONVERGE, &dns[0].params)
    );

    // Nothing changed: an automatic push sends no zone again.
    let before = agent.runs().len();
    vpn::refresh(&s).await;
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
    finished(&s, &operations[0].1.id.to_string()).await;
    assert!(
        agent.runs()[before..]
            .iter()
            .all(|r| r.kind != action::DNS_CONVERGE)
    );
    assert_eq!(store::dns_applied().await.unwrap(), applied);
}

#[laravel::test(app = dns_agent)]
async fn separate_vpn_and_dns_owners_each_get_only_their_own_order(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    split_fleet(&s, "vpn", "resolver").await;
    // Even an older hub never serves the zone when it does not hold `dns`.
    upgraded(&s, "resolver");
    let outcome = converge(&s).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    let runs = agent.runs();
    let hub = runs
        .iter()
        .find(|r| r.kind == action::VPN_CONVERGE)
        .unwrap();
    assert_eq!(hub.node, "vpn");
    assert!(hub.params.get("dns").is_none(), "{}", hub.params);
    // The hub's host asks the `dns` node, like every peer.
    assert_eq!(hub.params["split_dns"]["server"], "10.44.0.9");
    let dns: Vec<_> = runs
        .iter()
        .filter(|r| r.kind == action::DNS_CONVERGE)
        .collect();
    assert_eq!(dns.len(), 1);
    assert_eq!(dns[0].node, "resolver");
    assert_eq!(dns[0].params["listen"], "10.44.0.9");
    assert!(dns[0].params.get("lan").is_none());

    // The holder's `lan_ip` becomes a listen address, and clearing it removes it again.
    let (status, reply) = patch_node(&s, "resolver", json!({"lan_ip": "192.168.6.9"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let lan = runs_after(agent, runs.len(), 1).await;
    let lan: Vec<_> = lan
        .iter()
        .filter(|r| r.kind == action::DNS_CONVERGE)
        .collect();
    assert_eq!(lan[0].params["lan"], "192.168.6.9");
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "resolver", json!({"lan_ip": null})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let cleared = runs_after(agent, before, 1).await;
    let cleared: Vec<_> = cleared
        .iter()
        .filter(|r| r.kind == action::DNS_CONVERGE)
        .collect();
    assert!(
        cleared[0].params.get("lan").is_none(),
        "{}",
        cleared[0].params
    );
}

#[laravel::test(app = dns_agent)]
async fn an_older_dns_holder_that_is_not_the_hub_is_refused_not_given_to_the_hub(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    split_fleet(&s, "vpn", "resolver").await;
    upgraded(&s, "vpn");
    let outcome = converge(&s).await;
    assert_eq!(outcome["status"], "failed", "{outcome}");
    assert_eq!(outcome["error_code"], "dns.agent_unsupported", "{outcome}");
    let runs = agent.runs();
    assert!(
        runs.iter().all(|r| r.kind != action::DNS_CONVERGE),
        "{runs:?}"
    );
    let hub = runs
        .iter()
        .find(|r| r.kind == action::VPN_CONVERGE)
        .unwrap();
    assert!(
        hub.params.get("dns").is_none(),
        "the hub never takes the zone"
    );
}

#[laravel::test(app = dns_agent)]
async fn a_reply_with_another_digest_is_refused_and_nothing_is_recorded(app: Application) {
    let s = state(&app).await;
    split_fleet(&s, "vpn", "stale").await;
    upgraded(&s, "stale");
    upgraded(&s, "vpn");
    let outcome = converge(&s).await;
    assert_eq!(outcome["status"], "failed", "{outcome}");
    assert_eq!(outcome["error_code"], "dns.digest_mismatch", "{outcome}");
    assert_eq!(store::dns_applied().await.unwrap(), None);
}

#[laravel::test(app = dns_agent)]
async fn cluster_dns_reaches_the_dns_holder_while_the_hub_takes_no_orders(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    split_fleet(&s, "darkhub", "resolver").await;
    node("beast", "10.44.0.5", None).await;
    upgraded(&s, "resolver");
    upgraded(&s, "darkhub");
    let outcome = converge(&s).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");

    DARKHUB_OFFLINE.store(true, std::sync::atomic::Ordering::SeqCst);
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
    };
    let before = agent.runs().len();
    let switched = vpn::cluster_dns_switch(&s, &answer).await;
    DARKHUB_OFFLINE.store(false, std::sync::atomic::Ordering::SeqCst);
    switched.unwrap();
    let sent = agent.runs()[before..].to_vec();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].kind, action::DNS_CONVERGE);
    assert_eq!(sent[0].node, "resolver");
    assert_eq!(sent[0].params["zone"]["suffixes"]["test"], "10.44.0.6");
    assert!(
        sent[0].params["zone"]["overrides"]
            .get("beast")
            .and_then(|o| o.get("test"))
            .is_none(),
        "{}",
        sent[0].params["zone"]
    );
    vpn::cluster_dns_withdraw(&s, id).await.unwrap();
    let last = agent.runs().last().cloned().unwrap();
    assert_eq!(last.kind, action::DNS_CONVERGE);
    assert_eq!(last.params["zone"]["suffixes"]["test"], "10.44.0.5");
}

/// The binary's `server_pin` hook, signing a pin for the node it is asked about.
fn pinning_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new(|kind, params| match kind {
            action::ROLE_ADD => Ok(json!({"role": params["role"], "pin": params["dns"]})),
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
        state.hooks.server_pin = Some(|_, server, node| {
            let url = format!("{}-grant-for-{node}", server.binary());
            Box::pin(async move {
                Some(orbit_proto::server_binary::BinaryPin {
                    commit: "c".repeat(40),
                    sha256: "a".repeat(64),
                    url,
                })
            })
        });
    })
}

#[laravel::test(app = pinning_agent)]
async fn a_cold_dns_only_install_carries_the_destinations_own_pin(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    node("resolver", "10.44.0.9", None).await;
    node("beast", "10.44.0.5", None).await;
    for name in ["resolver", "beast"] {
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
    }
    crate::operations::node::install_role(&s, "resolver", "dns")
        .await
        .unwrap();
    crate::operations::node::install_role(&s, "beast", "app-dev")
        .await
        .unwrap();
    let runs = agent.runs();
    assert_eq!(runs[0].params["role"], "dns");
    assert_eq!(runs[0].params["dns"]["url"], "orbit-dns-grant-for-resolver");
    assert!(
        runs[1].params.get("dns").is_none(),
        "only the dns role carries a pin"
    );
}

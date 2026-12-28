//! `dns` relocation against the fake agent: the staged handover with one `active` holder at every commit, the
//! refusals before anything changes (a pinned source listener, at its WireGuard or LAN address, among them), a target
//! that never takes port 53, and failures after the cutover that a new request continues without ever making the
//! source `active` again. The source keeps `vpn` throughout.

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::server_binary::{BinaryPin, Server};
use orbit_proto::{ActionError, action};
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, state};
use crate::bus::fake::{Agent, Run};
use crate::db::{self, vpn as store};

const SRC_KEY: &str = "SSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSA=";
const DST_KEY: &str = "DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDA=";
const PEER_KEY: &str = "PPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPA=";

const OK: u8 = 0;
/// The target's service never takes port 53: its handover answers `no_zone`.
const NO_HANDOVER: u8 = 1;
/// The peer's first resolver convergence fails after the cutover.
const PEER_FAILS_ONCE: u8 = 2;
/// The source's first `role.remove dns` fails midway.
const RETIRE_FAILS_ONCE: u8 = 3;
/// The target's handover answers `serving`: its service already owned port 53.
const ALREADY_SERVING: u8 = 4;

/// The test Hubs whose Hub holds no verified `orbit-dns` build, by the address of their bus. Every other test
/// Hub holds one: a test running in parallel never sees another's missing pin.
static UNPINNED: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

fn hub_id(state: &crate::AppState) -> usize {
    std::sync::Arc::as_ptr(&state.bus) as usize
}

fn set_pinned(state: &crate::AppState, pinned: bool) {
    let id = hub_id(state);
    let mut unpinned = UNPINNED.lock().unwrap();
    unpinned.retain(|other| *other != id);
    if !pinned {
        unpinned.push(id);
    }
}

fn key(node: &str) -> &'static str {
    match node {
        "src" => SRC_KEY,
        "dst" => DST_KEY,
        _ => PEER_KEY,
    }
}

fn agent(mode: u8) -> std::sync::Arc<Agent> {
    let adds = AtomicUsize::new(0);
    let zones = AtomicUsize::new(0);
    let peers = AtomicUsize::new(0);
    let removes = AtomicUsize::new(0);
    Agent::new_with_node(move |node, kind, params| {
        Ok(match kind {
            action::ROLE_ADD if params["role"] == "dns" => {
                let outcome = match adds.fetch_add(1, Ordering::Relaxed) {
                    0 => "no_zone",
                    _ if mode == NO_HANDOVER => "no_zone",
                    _ if mode == ALREADY_SERVING => "serving",
                    _ => "handed_over",
                };
                json!({"role": "dns", "installed": true, "changed": 1,
                    "steps": [{"step": "orbit-dns.service handover", "outcome": outcome}]})
            }
            action::DNS_CONVERGE => {
                // The fallback answers the first zone; the service every later one.
                let served_by = if zones.fetch_add(1, Ordering::Relaxed) == 0 {
                    "agent"
                } else {
                    "orbit-dns"
                };
                let digest = crate::vpn::zone::expected_digest(kind, params).unwrap();
                json!({"digest": digest, "served_by": served_by})
            }
            action::VPN_CONVERGE => {
                let mut out = json!({"wireguard": {"public_key": key(node)}});
                if let Some(digest) = crate::vpn::zone::expected_digest(kind, params) {
                    out["dns"] = json!({"digest": digest});
                }
                out
            }
            action::NODE_WIREGUARD_CONVERGE => {
                if mode == PEER_FAILS_ONCE
                    && node == "peer"
                    && peers.fetch_add(1, Ordering::Relaxed) == 0
                {
                    return Err(ActionError::coded(
                        "wireguard.apply_failed",
                        "resolved down",
                    ));
                }
                json!({"public_key": key(node)})
            }
            action::ROLE_REMOVE
                if mode == RETIRE_FAILS_ONCE && removes.fetch_add(1, Ordering::Relaxed) == 0 =>
            {
                return Err(ActionError::coded(
                    "dns.retire_failed",
                    "orbit-dns still runs after its stop; vpn/dns.json is kept",
                ));
            }
            _ => json!({}),
        })
    })
}

fn app<const MODE: u8>() -> Application {
    crate::app::testing_with(|state| {
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent(MODE)),
        );
        state.hooks.server_pin = Some(|state, server, node| {
            assert_eq!(server, Server::Dns);
            let node = node.to_owned();
            let pinned = !UNPINNED.lock().unwrap().contains(&hub_id(state));
            Box::pin(async move {
                pinned.then(|| BinaryPin {
                    commit: "c".repeat(40),
                    sha256: "a".repeat(64),
                    url: format!("https://hub.test/dns/{node}"),
                })
            })
        });
    })
}

fn upgraded(s: &TestState, node: &str) {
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

async fn online(s: &TestState, name: &str, wireguard: &str, lan: &str, roles: &[&str]) {
    let agent = s.bus.agent().unwrap();
    let now = Utc::now();
    db::insert_node(name, name, &[], now).await.unwrap();
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    crate::presence::test_seen(name, "0.1.0", now)
        .await
        .unwrap();
    store::set_wireguard_ip(name, Some(wireguard.parse().unwrap()))
        .await
        .unwrap();
    db::node_settings::set_lan_ip(name, Some(lan.parse().unwrap()))
        .await
        .unwrap();
    db::node_settings::set_wireguard_key(name, key(name))
        .await
        .unwrap();
    for role in roles {
        db::set_role(name, role, "active", now).await.unwrap();
    }
    upgraded(s, name);
}

/// Any statement that leaves two nodes holding `dns` `active` aborts.
async fn forbid_two_active_dns() {
    for trigger in [
        "CREATE TRIGGER one_active_dns_insert AFTER INSERT ON node_roles
         WHEN (SELECT COUNT(*) FROM node_roles WHERE role = 'dns' AND status = 'active') > 1
         BEGIN SELECT RAISE(ABORT, 'two active dns holders'); END",
        "CREATE TRIGGER one_active_dns_update AFTER UPDATE ON node_roles
         WHEN (SELECT COUNT(*) FROM node_roles WHERE role = 'dns' AND status = 'active') > 1
         BEGIN SELECT RAISE(ABORT, 'two active dns holders'); END",
    ] {
        db::sql(trigger).unwrap().statement().await.unwrap();
    }
}

/// Hub `src` (`vpn` and `dns`, 10.44.0.1 and LAN 192.168.6.1), role-free `dst` (10.44.0.5, LAN 192.168.6.5) and peer
/// `peer` (10.44.0.6), all online with `dns.converge`, on a converged VPN.
async fn fleet(s: &TestState) {
    online(s, "src", "10.44.0.1", "192.168.6.1", &["vpn", "dns"]).await;
    online(s, "dst", "10.44.0.5", "192.168.6.5", &[]).await;
    online(s, "peer", "10.44.0.6", "192.168.6.6", &[]).await;
    let now = Utc::now();
    store::set_settings(
        &store::Settings {
            address: "10.44.0.1/24".into(),
            listen_port: 51820,
            endpoint: Some("vpn.example.test:51820".into()),
            domain: "orbit.test".into(),
            hub_node: Some("src".into()),
            imported_domains: vec![],
            zone_digest: None,
            applied_input: None,
            peer_policy: None,
            converged_at: None,
        },
        now,
    )
    .await
    .unwrap();
    store::set_converged(&"a".repeat(64), "input", now)
        .await
        .unwrap();
    store::set_peer_policy("policy").await.unwrap();
    forbid_two_active_dns().await;
}

async fn relocate(s: &TestState) -> (StatusCode, Value) {
    call(
        s,
        Method::POST,
        "/api/v1/nodes/dst/roles/dns/relocate",
        Some(json!({"force": true, "from": "src"})),
    )
    .await
}

async fn role(node: &str, role: &str) -> Option<String> {
    db::get_role(node, role).await.unwrap().map(|r| r.status)
}

/// The relocation's own orders. The nodes take firewall snapshots too, whenever they are due.
fn without_firewall(mut runs: Vec<Run>) -> Vec<Run> {
    runs.retain(|run| !run.kind.starts_with("firewall."));
    runs
}

fn orders(runs: &[Run]) -> Vec<String> {
    runs.iter()
        .map(|r| format!("{} {}", r.node, r.kind))
        .collect()
}

async fn relocations() -> i64 {
    db::sql("SELECT COUNT(*) FROM operations WHERE kind = 'node.role_relocate'")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap()
}

fn no_vpn_change(runs: &[Run]) {
    assert!(
        runs.iter().all(
            |r| !(r.kind == action::ROLE_REMOVE && r.params["role"] != "dns")
                && !r.kind.starts_with("hub_switch.")
                && !r.kind.starts_with("vpn.hub_")
        ),
        "the VPN was touched: {:?}",
        orders(runs)
    );
}

/// The resolver every peer input names.
fn resolvers(runs: &[Run]) -> Vec<(String, Value)> {
    runs.iter()
        .filter(|r| r.kind == action::NODE_WIREGUARD_CONVERGE)
        .map(|r| (r.node.clone(), r.params["dns"]["server"].clone()))
        .collect()
}

#[laravel::test(app = app::<OK>)]
async fn moves_private_dns_with_one_active_holder_and_keeps_the_vpn(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(
        reply["data"]["input"]["dns"],
        json!({"listen": "10.44.0.5", "lan": "192.168.6.5",
            "source_addresses": ["10.44.0.1", "192.168.6.1"]})
    );
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");

    let agent = s.bus.agent().unwrap();
    let runs = without_firewall(agent.runs());
    let sent = orders(&runs);
    assert_eq!(
        sent[..4],
        [
            "dst role.add",
            "dst dns.converge",
            "dst role.add",
            "dst dns.converge"
        ],
        "{sent:?}"
    );
    assert_eq!(sent.last().map(String::as_str), Some("src role.remove"));
    no_vpn_change(&runs);
    // The target staged and served the whole zone at its own addresses, with its pin.
    assert!(
        runs[0].params["dns"]["url"]
            .as_str()
            .unwrap()
            .ends_with("/dst")
    );
    assert_eq!(runs[1].params["listen"], "10.44.0.5");
    assert_eq!(runs[1].params["lan"], "192.168.6.5");
    assert_eq!(runs[3].params["zone"], runs[1].params["zone"]);
    assert_ne!(runs[0].order, runs[2].order);
    assert_ne!(runs[1].order, runs[3].order);
    // Every managed peer resolves at the target after the cutover.
    let mut peers = resolvers(&runs);
    peers.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        peers,
        [
            ("dst".to_owned(), json!("10.44.0.5")),
            ("peer".to_owned(), json!("10.44.0.5"))
        ]
    );
    let retire = runs.last().unwrap();
    assert_eq!(retire.params["role"], "dns");
    assert_eq!(retire.params["purge"], false);

    assert_eq!(role("dst", "dns").await.as_deref(), Some("active"));
    assert_eq!(role("src", "dns").await, None);
    assert_eq!(role("src", "vpn").await.as_deref(), Some("active"));
    assert_eq!(store::active_hub().await.unwrap().as_deref(), Some("src"));
    let owner = store::active_dns_owner().await.unwrap().unwrap();
    assert_eq!(owner.node, "dst");
    let settings = store::settings().await.unwrap().unwrap();
    assert_eq!(settings.address, "10.44.0.1/24");
    assert_eq!(settings.hub_node.as_deref(), Some("src"));
}

#[laravel::test(app = app::<ALREADY_SERVING>)]
async fn a_target_whose_service_already_serves_counts_as_handed_over(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(role("dst", "dns").await.as_deref(), Some("active"));
}

/// A node pinned to the source's listener, at its WireGuard address or at its `lan_ip`, refuses the move.
#[laravel::test(app = app::<OK>)]
async fn a_pinned_source_listener_refuses_the_move_before_anything_changes(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    for pinned in ["10.44.0.1", "192.168.6.1"] {
        db::node_settings::set_dns_server_override("peer", Some(pinned.parse().unwrap()))
            .await
            .unwrap();
        let (status, reply) = relocate(&s).await;
        assert_eq!(status, StatusCode::CONFLICT, "{pinned}: {reply}");
        assert_eq!(reply["error"]["code"], "dns.override_pinned", "{reply}");
        assert!(reply["error"]["message"].as_str().unwrap().contains("peer"));
    }
    assert_eq!(relocations().await, 0);
    assert!(s.bus.agent().unwrap().runs().is_empty());
    assert_eq!(role("src", "dns").await.as_deref(), Some("active"));
    assert_eq!(role("dst", "dns").await, None);

    // Cleared, the move goes ahead.
    db::node_settings::set_dns_server_override("peer", None)
        .await
        .unwrap();
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
}

#[laravel::test(app = app::<OK>)]
async fn admission_refuses_without_a_pin_a_capable_agent_or_an_online_peer(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;

    set_pinned(&s, false);
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "dns.pin_missing");
    set_pinned(&s, true);

    s.node_states.record_known_roles(
        "dst",
        orbit_proto::state::KnownRoles {
            known_roles: Some(orbit_proto::ROLES.iter().map(|&r| r.to_owned()).collect()),
            capabilities: vec![],
            apple_signing_team_id: None,
            apple_signing_targets: Vec::new(),
            app_install_targets: Vec::new(),
            ios_delivery_targets: Default::default(),
        },
    );
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "dns.agent_unsupported");
    upgraded(&s, "dst");

    // A target outside the VPN subnet.
    store::set_wireguard_ip("dst", Some("10.45.0.5".parse().unwrap()))
        .await
        .unwrap();
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    store::set_wireguard_ip("dst", Some("10.44.0.5".parse().unwrap()))
        .await
        .unwrap();

    // A running VPN relocation overlaps.
    let overlapping = crate::operations::record(
        "peer",
        super::super::KIND,
        json!({"role": "vpn", "from": "src"}),
    )
    .await
    .unwrap();
    assert_eq!(overlapping.status, db::Status::Running);
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "operation.target_busy");

    assert_eq!(relocations().await, 1);
    assert!(s.bus.agent().unwrap().runs().is_empty());
    assert_eq!(role("src", "dns").await.as_deref(), Some("active"));
    assert_eq!(role("dst", "dns").await, None);
}

/// A target that never takes port 53 rolls back: its role goes, and the source stays the one holder.
#[laravel::test(app = app::<NO_HANDOVER>)]
async fn a_target_that_never_serves_rolls_back_and_keeps_the_source(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "dns.handover_incomplete", "{done}");
    let runs = without_firewall(s.bus.agent().unwrap().runs());
    assert_eq!(
        orders(&runs),
        [
            "dst role.add",
            "dst dns.converge",
            "dst role.add",
            "dst role.remove"
        ]
    );
    assert_eq!(runs[3].params["role"], "dns");
    assert!(resolvers(&runs).is_empty());
    assert_eq!(role("src", "dns").await.as_deref(), Some("active"));
    assert_eq!(role("dst", "dns").await, None);
    assert_eq!(
        store::active_dns_owner().await.unwrap().unwrap().node,
        "src"
    );
}

/// A peer that misses its new resolver fails the move after the cutover, before the source retires; a new request
/// converges the resolvers again and then retires it. The source is never `active` again.
#[laravel::test(app = app::<PEER_FAILS_ONCE>)]
async fn a_failed_resolver_convergence_is_continued_and_never_reactivates_the_source(
    app: Application,
) {
    let s = state(&app).await;
    fleet(&s).await;
    let (_, reply) = relocate(&s).await;
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "dns.resolver_unconverged", "{done}");
    let agent = s.bus.agent().unwrap();
    assert!(
        agent.runs().iter().all(|r| r.kind != action::ROLE_REMOVE),
        "the source retired before its peers moved"
    );
    assert_eq!(role("dst", "dns").await.as_deref(), Some("active"));
    assert_eq!(role("src", "dns").await.as_deref(), Some("removing"));
    assert_eq!(
        db::node_removal::refusal_for("src", false)
            .await
            .unwrap()
            .map(|r| r.code),
        Some("node.vpn_removal_forbidden")
    );

    let before = agent.runs().len();
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["input"]["continued"], true);
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let runs = agent.runs()[before..].to_vec();
    assert!(
        runs.iter().all(|r| r.kind != action::ROLE_ADD),
        "{:?}",
        orders(&runs)
    );
    assert_eq!(
        orders(&runs).last().map(String::as_str),
        Some("src role.remove")
    );
    assert_eq!(role("src", "dns").await, None);
    assert_eq!(role("dst", "dns").await.as_deref(), Some("active"));
}

/// A source whose retirement fails midway is left `failed`, never `active`; a new request finishes it.
#[laravel::test(app = app::<RETIRE_FAILS_ONCE>)]
async fn a_failed_source_retirement_leaves_it_failed_and_is_continued(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let (_, reply) = relocate(&s).await;
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(role("src", "dns").await.as_deref(), Some("failed"));
    assert_eq!(role("dst", "dns").await.as_deref(), Some("active"));
    assert_eq!(
        store::active_dns_owner().await.unwrap().unwrap().node,
        "dst"
    );

    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(role("src", "dns").await, None);
    assert_eq!(role("src", "vpn").await.as_deref(), Some("active"));
}

/// Generic role changes still refuse `dns`: only `node:role:relocate` moves it.
#[laravel::test(app = app::<OK>)]
async fn generic_role_add_and_remove_still_refuse_dns(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let protected = json!(["Role [dns] is protected from generic mutation."]);
    let (status, reply) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/dst/roles",
        Some(json!({"role": "dns"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert_eq!(reply["error"]["details"]["role"], protected);
    let (status, reply) = call(&s, Method::DELETE, "/api/v1/nodes/src/roles/dns", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert_eq!(reply["error"]["details"]["role"], protected);
    assert_eq!(role("src", "dns").await.as_deref(), Some("active"));
}

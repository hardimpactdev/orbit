//! `vpn` relocation against the fake agent: the ordered staged hub move with one `active` holder at every commit, the
//! refusals before anything changes (imported peers among them), a participant that cannot stage, a hub without fresh
//! handshakes, and a failed confirmation that a new request continues. No order ever removes a role: the source keeps
//! `dns` and its resolver, and the target its own tunnel.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::{ActionError, action};
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, state};
use crate::bus::fake::{Agent, Run};
use crate::db::{self, vpn as store};

const SRC_KEY: &str = "SSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSA=";
const DST_KEY: &str = "DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDA=";
const PEER_KEY: &str = "PPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPA=";

const OK: u8 = 0;
/// The peer, the third node to stage, refuses its prepare.
const PEER_STAGE_FAILS: u8 = 1;
/// The new hub never reports a handshake.
const NO_HANDSHAKE: u8 = 2;
/// The source's first confirmation fails after the cutover.
const SOURCE_CONFIRM_FAILS: u8 = 3;

fn agent(mode: u8) -> Arc<Agent> {
    let prepares = AtomicUsize::new(0);
    let confirms = AtomicUsize::new(0);
    Agent::new(move |kind, params| {
        Ok(match kind {
            action::HUB_SWITCH_PREPARE => {
                if mode == PEER_STAGE_FAILS && prepares.fetch_add(1, Ordering::Relaxed) == 2 {
                    return Err(ActionError::coded(
                        "wireguard.switch_invalid",
                        "the peer file does not hold exactly one hub",
                    ));
                }
                let key = if params["wireguard_hub"].is_null() {
                    "mover-key"
                } else {
                    DST_KEY
                };
                json!({"phase": "prepared", "replay": false,
                    "nats_url": params["destination"]["nats_url"], "wireguard": {"public_key": key}})
            }
            action::HUB_SWITCH_CONFIRM
                if mode == SOURCE_CONFIRM_FAILS
                    // Order: target, source, peer. The source's is the second.
                    && confirms.fetch_add(1, Ordering::Relaxed) == 1 =>
            {
                return Err(ActionError::coded(
                    "hub_switch.failed",
                    "persist the confirmed NATS broker",
                ));
            }
            action::HUB_SWITCH_EXECUTE | action::HUB_SWITCH_CONFIRM => {
                json!({"phase": "switched", "replay": false})
            }
            action::VPN_HUB_HANDSHAKES if mode == NO_HANDSHAKE => {
                json!({"interface": "orbit", "listen_port": 51820, "peers": []})
            }
            action::VPN_HUB_HANDSHAKES => {
                let at = Utc::now().timestamp();
                json!({"interface": "orbit", "listen_port": 51820, "peers": [
                    {"public_key": SRC_KEY, "last_handshake": at, "rx_bytes": 92, "tx_bytes": 92},
                    {"public_key": PEER_KEY, "last_handshake": at, "rx_bytes": 92, "tx_bytes": 92},
                ]})
            }
            _ => json!({}),
        })
    })
}

fn app<const MODE: u8>() -> Application {
    crate::app::testing_with(|state| {
        state.bus = Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent(MODE)),
        );
    })
}

async fn online(agent: &Agent, name: &str, host: &str, wireguard: &str, key: &str, roles: &[&str]) {
    let now = Utc::now();
    db::insert_node(name, host, &[], now).await.unwrap();
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    crate::presence::test_seen(name, "0.1.0", now)
        .await
        .unwrap();
    store::set_wireguard_ip(name, Some(wireguard.parse().unwrap()))
        .await
        .unwrap();
    db::node_settings::set_wireguard_key(name, key)
        .await
        .unwrap();
    for role in roles {
        db::set_role(name, role, "active", now).await.unwrap();
    }
}

/// Any statement that leaves two nodes holding `vpn` `active` aborts, inside or outside a transaction.
async fn forbid_two_active_hubs() {
    for trigger in [
        "CREATE TRIGGER one_active_vpn_insert AFTER INSERT ON node_roles
         WHEN (SELECT COUNT(*) FROM node_roles WHERE role = 'vpn' AND status = 'active') > 1
         BEGIN SELECT RAISE(ABORT, 'two active vpn holders'); END",
        "CREATE TRIGGER one_active_vpn_update AFTER UPDATE ON node_roles
         WHEN (SELECT COUNT(*) FROM node_roles WHERE role = 'vpn' AND status = 'active') > 1
         BEGIN SELECT RAISE(ABORT, 'two active vpn holders'); END",
    ] {
        db::sql(trigger).unwrap().statement().await.unwrap();
    }
}

/// Hub `src` (10.44.0.1, with `vpn` and `dns`), role-free `dst` (10.44.0.5) and peer `peer` (10.44.0.6), all online on
/// one Technician version, with a converged VPN.
async fn fleet(agent: &Agent) {
    online(
        agent,
        "src",
        "10.0.0.10",
        "10.44.0.1",
        SRC_KEY,
        &["vpn", "dns"],
    )
    .await;
    online(agent, "dst", "10.0.0.11", "10.44.0.5", DST_KEY, &[]).await;
    online(agent, "peer", "10.0.0.12", "10.44.0.6", PEER_KEY, &[]).await;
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
    forbid_two_active_hubs().await;
}

async fn relocate(s: &TestState, target: &str) -> (StatusCode, Value) {
    call(
        s,
        Method::POST,
        &format!("/api/v1/nodes/{target}/roles/vpn/relocate"),
        Some(json!({"force": true, "from": "src"})),
    )
    .await
}

async fn role(node: &str, role: &str) -> Option<String> {
    db::get_role(node, role).await.unwrap().map(|r| r.status)
}

/// `<node> <kind>` of every order, in order.
fn orders(runs: &[Run]) -> Vec<String> {
    runs.iter()
        .map(|r| format!("{} {}", r.node, r.kind))
        .collect()
}

fn none_removes_a_role(runs: &[Run]) {
    assert!(
        runs.iter().all(|r| r.kind != action::ROLE_REMOVE),
        "a role.remove was sent: {:?}",
        orders(runs)
    );
}

async fn relocations() -> i64 {
    db::sql("SELECT COUNT(*) FROM operations WHERE kind = 'node.role_relocate'")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap()
}

#[laravel::test(app = app::<OK>)]
async fn moves_the_hub_with_one_active_holder_and_keeps_dns_and_the_broker(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    fleet(&agent).await;
    let broker = s.broker.agent_url().to_owned();

    let (status, reply) = relocate(&s, "dst").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let plan = &reply["data"]["input"]["vpn"];
    assert_eq!(plan["hub_address"], "10.44.0.5/24");
    assert_eq!(plan["endpoint"], "10.0.0.11:51820");
    assert_eq!(plan["hub_key"], DST_KEY);
    assert_eq!(plan["source"]["address"], "10.44.0.1");
    assert_eq!(plan["peers"][0]["name"], "peer");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");

    let runs = agent.runs();
    assert_eq!(
        orders(&runs),
        [
            "dst hub_switch.prepare",
            "src hub_switch.prepare",
            "peer hub_switch.prepare",
            "src vpn.hub_fence",
            "dst hub_switch.execute",
            "src hub_switch.execute",
            "peer hub_switch.execute",
            "dst hub_switch.execute",
            "src hub_switch.execute",
            "peer hub_switch.execute",
            "dst vpn.hub_handshakes",
            "dst role.add",
            "dst hub_switch.confirm",
            "src hub_switch.confirm",
            "peer hub_switch.confirm",
            "src vpn.hub_retire",
        ]
    );
    none_removes_a_role(&runs);
    // The target stages passively as the hub of the source (at its old hub address) and the peer, on the same broker.
    let target = &runs[0].params;
    assert_eq!(target["destination"], json!({"nats_url": broker}));
    assert_eq!(target["wireguard_hub"]["address"], "10.44.0.5/24");
    assert_eq!(
        target["wireguard_hub"]["peers"],
        json!([
            {"name": "src", "public_key": SRC_KEY, "address": "10.44.0.1"},
            {"name": "peer", "public_key": PEER_KEY, "address": "10.44.0.6"},
        ])
    );
    for mover in &runs[1..3] {
        assert_eq!(
            mover.params["destination"],
            json!({"nats_url": broker, "vpn_hub_endpoint": "10.0.0.11:51820", "vpn_hub_public_key": DST_KEY})
        );
        assert_eq!(mover.params["deadline"], target["deadline"]);
    }

    assert_eq!(role("dst", "vpn").await.as_deref(), Some("active"));
    assert_eq!(role("src", "vpn").await, None);
    assert_eq!(role("src", "dns").await.as_deref(), Some("active"));
    assert_eq!(role("dst", "dns").await, None);
    assert_eq!(store::active_hubs().await.unwrap(), 1);
    assert_eq!(store::active_hub().await.unwrap().as_deref(), Some("dst"));
    let settings = store::settings().await.unwrap().unwrap();
    assert_eq!(settings.address, "10.44.0.5/24");
    assert_eq!(settings.hub_node.as_deref(), Some("dst"));
    assert_eq!(settings.endpoint, None);
    assert_eq!(settings.applied_input, None);
    assert_eq!(settings.peer_policy, None);
    assert!(settings.converged_at.is_some());
    // The source keeps its address, where its `dns` resolver still answers.
    let src = db::get_node("src").await.unwrap().unwrap();
    assert_eq!(src.wireguard_ip.as_deref(), Some("10.44.0.1"));
    assert_eq!(
        store::active_dns_owner()
            .await
            .unwrap()
            .unwrap()
            .wireguard_ip,
        Some(std::net::Ipv4Addr::new(10, 44, 0, 1))
    );
}

/// An operator device (a Mac or a Conn device) with a WireGuard key is a hub peer that runs no Technician: Orbit cannot
/// restage it, so the move is refused until it leaves the hub. One without a key is no hub peer and blocks nothing.
#[laravel::test(app = app::<OK>)]
async fn unmanaged_hub_peers_refuse_the_move_before_anything_changes(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    fleet(&agent).await;
    online(
        &agent,
        "mac",
        "10.0.0.13",
        "10.44.0.77",
        "MMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMA=",
        &[],
    )
    .await;
    db::node_settings::set_platform("mac", "macos")
        .await
        .unwrap();
    let (status, reply) = relocate(&s, "dst").await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "vpn.unmanaged_peers_present");
    assert!(
        reply["error"]["message"].as_str().unwrap().contains("mac"),
        "{reply}"
    );
    assert_eq!(relocations().await, 0);
    assert!(agent.runs().is_empty());
    assert_eq!(role("src", "vpn").await.as_deref(), Some("active"));
    assert_eq!(role("dst", "vpn").await, None);
    assert_eq!(
        store::settings()
            .await
            .unwrap()
            .unwrap()
            .hub_node
            .as_deref(),
        Some("src")
    );

    // Without its WireGuard address the device is no hub peer: the move goes ahead without it.
    store::set_wireguard_ip("mac", None).await.unwrap();
    let (status, reply) = relocate(&s, "dst").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let peers: Vec<&str> = reply["data"]["input"]["vpn"]["peers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(peers, ["peer"]);
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

#[laravel::test(app = app::<OK>)]
async fn imported_peers_refuse_the_move_before_anything_changes(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    fleet(&agent).await;
    store::insert_peer(
        &store::Peer {
            name: "laptop".into(),
            address: "10.44.0.9".parse().unwrap(),
            public_key: "LLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLA=".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (status, reply) = relocate(&s, "dst").await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "vpn.imported_peers_present");
    assert_eq!(relocations().await, 0);
    assert!(agent.runs().is_empty());
    assert_eq!(role("src", "vpn").await.as_deref(), Some("active"));
    assert_eq!(role("dst", "vpn").await, None);
}

#[laravel::test(app = app::<OK>)]
async fn admission_refuses_an_unsafe_move_before_anything_changes(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    fleet(&agent).await;
    let refused = async |code: &str| {
        let (status, reply) = relocate(&s, "dst").await;
        assert_ne!(status, StatusCode::ACCEPTED, "{reply}");
        assert_eq!(reply["error"]["code"], code, "{reply}");
        assert_eq!(relocations().await, 0);
        assert!(agent.runs().is_empty());
        assert_eq!(role("dst", "vpn").await, None);
        assert_eq!(role("src", "vpn").await.as_deref(), Some("active"));
    };

    // A peer on another Technician version.
    crate::presence::test_seen("peer", "0.0.9", Utc::now())
        .await
        .unwrap();
    refused("vpn.technician_incompatible").await;
    crate::presence::test_seen("peer", "0.1.0", Utc::now())
        .await
        .unwrap();

    // The settings name another hub than the one active `vpn` holder.
    let mut settings = store::settings().await.unwrap().unwrap();
    settings.hub_node = Some("peer".into());
    store::set_settings(&settings, Utc::now()).await.unwrap();
    refused("vpn.hub_ambiguous").await;
    settings.hub_node = Some("src".into());
    store::set_settings(&settings, Utc::now()).await.unwrap();

    // Another VPN send runs.
    let held = s
        .locks
        .try_claim([crate::locks::Key::new(
            crate::locks::ResourceKind::VpnSend,
            "hub",
        )])
        .unwrap();
    refused("operation.target_busy").await;
    drop(held);

    // A target outside the VPN subnet.
    store::set_wireguard_ip("dst", Some("10.45.0.5".parse().unwrap()))
        .await
        .unwrap();
    refused("validation.failed").await;
}

#[laravel::test(app = app::<PEER_STAGE_FAILS>)]
async fn a_peer_that_cannot_stage_refuses_before_the_source_is_fenced(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    fleet(&agent).await;
    let (status, reply) = relocate(&s, "dst").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert!(
        done["error"]
            .as_str()
            .unwrap()
            .contains("node peer cannot stage the hub switch"),
        "{done}"
    );
    let runs = agent.runs();
    assert_eq!(
        orders(&runs),
        [
            "dst hub_switch.prepare",
            "src hub_switch.prepare",
            "peer hub_switch.prepare",
            "dst hub_switch.rollback",
            "src hub_switch.rollback",
            "peer hub_switch.rollback",
        ]
    );
    none_removes_a_role(&runs);
    assert_eq!(role("src", "vpn").await.as_deref(), Some("active"));
    assert_eq!(role("src", "dns").await.as_deref(), Some("active"));
    assert_eq!(role("dst", "vpn").await, None);
    let settings = store::settings().await.unwrap().unwrap();
    assert_eq!(settings.hub_node.as_deref(), Some("src"));
    assert_eq!(settings.address, "10.44.0.1/24");
}

#[laravel::test(app = app::<NO_HANDSHAKE>)]
async fn a_hub_without_fresh_handshakes_rolls_back_without_removing_a_role(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    fleet(&agent).await;
    let (_, reply) = relocate(&s, "dst").await;
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "vpn.handshake_missing", "{done}");
    let runs = agent.runs();
    none_removes_a_role(&runs);
    assert!(runs.iter().all(|r| r.kind != action::HUB_SWITCH_CONFIRM));
    let rollbacks: Vec<&str> = runs
        .iter()
        .filter(|r| r.kind == action::HUB_SWITCH_ROLLBACK)
        .map(|r| r.node.as_str())
        .collect();
    assert_eq!(rollbacks, ["dst", "src", "peer"]);
    assert_eq!(role("src", "vpn").await.as_deref(), Some("active"));
    assert_eq!(role("dst", "vpn").await, None);
    assert_eq!(store::active_hubs().await.unwrap(), 1);
}

#[laravel::test(app = app::<SOURCE_CONFIRM_FAILS>)]
async fn a_failed_confirmation_after_the_cutover_is_continued_by_a_new_request(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    fleet(&agent).await;
    let (_, reply) = relocate(&s, "dst").await;
    let first = reply["data"]["id"].as_str().unwrap().to_owned();
    let done = finished(&s, &first).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "vpn.switch_unconfirmed", "{done}");
    // The cutover committed: the target is the one active hub and the source waits `removing`, still protected.
    assert_eq!(role("dst", "vpn").await.as_deref(), Some("active"));
    assert_eq!(role("src", "vpn").await.as_deref(), Some("removing"));
    assert_eq!(store::active_hubs().await.unwrap(), 1);
    assert_eq!(
        db::node_removal::refusal_for("src", false)
            .await
            .unwrap()
            .map(|r| r.code),
        Some("node.vpn_removal_forbidden")
    );

    let before = agent.runs().len();
    let (status, reply) = relocate(&s, "dst").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    // The continuation finishes the switches the first relocation staged.
    assert_eq!(reply["data"]["input"]["vpn"]["switch_operation"], first);
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let runs = agent.runs();
    assert_eq!(
        orders(&runs[before..]),
        [
            "dst role.add",
            "dst hub_switch.confirm",
            "src hub_switch.confirm",
            "peer hub_switch.confirm",
            "src vpn.hub_retire",
        ]
    );
    for confirm in runs[before..]
        .iter()
        .filter(|r| r.kind == action::HUB_SWITCH_CONFIRM)
    {
        assert_eq!(confirm.params["operation_id"], first);
    }
    none_removes_a_role(&runs);
    assert_eq!(role("dst", "vpn").await.as_deref(), Some("active"));
    assert_eq!(role("src", "vpn").await, None);
    assert_eq!(role("src", "dns").await.as_deref(), Some("active"));
}

/// Generic role changes still refuse `vpn`: only `node:role:relocate` moves it.
#[laravel::test(app = app::<OK>)]
async fn generic_role_add_and_remove_still_refuse_vpn(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    fleet(&agent).await;
    let protected = json!(["Role [vpn] is protected from generic mutation."]);
    let (status, reply) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/dst/roles",
        Some(json!({"role": "vpn"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert_eq!(reply["error"]["details"]["role"], protected);
    let (status, reply) = call(
        &s,
        Method::DELETE,
        "/api/v1/nodes/src/roles/vpn",
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert_eq!(reply["error"]["details"]["role"], protected);
    assert!(orbit_proto::IMMUTABLE_ROLES.contains(&"vpn"));
    assert!(!orbit_proto::is_mutable_role("vpn"));
    assert!(agent.runs().is_empty());
    assert_eq!(role("src", "vpn").await.as_deref(), Some("active"));
}

/// Holds `node` as a shared Hub FIFO owner, as a running Instance deploy does, until [`release`] finishes it.
async fn shared_owner(node: &str) -> db::Operation {
    let op = crate::operations::record(
        node,
        crate::operations::kinds::instances::DEPLOY,
        json!({"instance_id": 999, "commit": "0123456789abcdef0123456789abcdef01234567"}),
    )
    .await
    .unwrap();
    assert_eq!(op.status, db::Status::Running);
    op
}

async fn release(mut op: db::Operation) {
    op.status = db::Status::Succeeded;
    op.finished_at = Some(Utc::now());
    db::finish_operation(&op).await.unwrap();
}

/// A relocation admitted while another Operation owns the target waits `queued`. The VPN may change meanwhile: once
/// the relocation owns both nodes it checks its plan again and refuses before any switch is staged, so no peer is left
/// on the retired hub. An unchanged VPN moves as admitted.
#[laravel::test(app = app::<OK>)]
async fn a_queued_relocation_rechecks_its_plan_before_staging(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    fleet(&agent).await;

    let queued = async |change: &str| {
        let owner = shared_owner("dst").await;
        let (status, reply) = relocate(&s, "dst").await;
        assert_eq!(status, StatusCode::ACCEPTED, "{change}: {reply}");
        assert_eq!(reply["data"]["status"], "queued", "{change}: {reply}");
        (owner, reply["data"]["id"].as_str().unwrap().to_owned())
    };
    let refused_without_disruption = async |id: &str, code: &str| {
        let done = finished(&s, id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(done["error_code"], code, "{done}");
        assert!(agent.runs().is_empty(), "{:?}", orders(&agent.runs()));
        assert_eq!(role("src", "vpn").await.as_deref(), Some("active"));
        assert_eq!(role("src", "dns").await.as_deref(), Some("active"));
        assert_eq!(role("dst", "vpn").await, None);
        let settings = store::settings().await.unwrap().unwrap();
        assert_eq!(settings.hub_node.as_deref(), Some("src"));
        assert_eq!(settings.address, "10.44.0.1/24");
    };

    // A managed Node joins the hub while the relocation waits.
    let (owner, id) = queued("a new peer").await;
    online(
        &agent,
        "late",
        "10.0.0.14",
        "10.44.0.8",
        "QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQA=",
        &[],
    )
    .await;
    release(owner).await;
    refused_without_disruption(&id, "vpn.plan_stale").await;
    let done = finished(&s, &id).await;
    assert!(
        done["error"].as_str().unwrap().contains("joined: [late]"),
        "{done}"
    );
    db::sql("DELETE FROM nodes WHERE name = 'late'")
        .unwrap()
        .statement()
        .await
        .unwrap();

    // An imported peer joins the hub while the relocation waits.
    let (owner, id) = queued("an imported peer").await;
    store::insert_peer(
        &store::Peer {
            name: "laptop".into(),
            address: "10.44.0.9".parse().unwrap(),
            public_key: "LLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLA=".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    release(owner).await;
    refused_without_disruption(&id, "vpn.imported_peers_present").await;
    store::delete_peer("laptop").await.unwrap();

    // An operator device takes a WireGuard key while the relocation waits.
    let (owner, id) = queued("an unmanaged peer").await;
    online(
        &agent,
        "mac",
        "10.0.0.13",
        "10.44.0.77",
        "MMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMA=",
        &[],
    )
    .await;
    db::node_settings::set_platform("mac", "macos")
        .await
        .unwrap();
    release(owner).await;
    refused_without_disruption(&id, "vpn.unmanaged_peers_present").await;
    db::sql("DELETE FROM nodes WHERE name = 'mac'")
        .unwrap()
        .statement()
        .await
        .unwrap();

    // Nothing changed while it waited: the relocation moves the hub as admitted.
    let (owner, id) = queued("nothing").await;
    release(owner).await;
    let done = finished(&s, &id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(role("dst", "vpn").await.as_deref(), Some("active"));
    assert_eq!(role("src", "vpn").await, None);
    assert_eq!(store::active_hubs().await.unwrap(), 1);
}

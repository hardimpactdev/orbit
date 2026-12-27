use std::sync::{Arc, LazyLock};

use axum::http::{Method, StatusCode};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use laravel::{Application, testing::MakesHttpRequests};
use orbit_proto::{
    action,
    state::{NodeState, WireGuardPeerState, wireguard_peer_input_digest},
};
use serde_json::{Value, json};

use crate::{
    AppState,
    api::tests::{call, finished, state},
    bootstrap::{self, testing::FakeBootstrap},
    bus::{Bus, fake::Agent},
    db::{self, vpn as store},
    vpn,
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

fn vpn_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new(|kind, params| match kind {
            action::VPN_CONVERGE => Ok(json!({
                "wireguard": {"public_key": key(1)},
                "dns": {"digest": orbit_hub_core::vpn_zone::expected_digest(kind, params).unwrap_or_default()}
            })),
            action::NODE_WIREGUARD_CONVERGE => {
                Ok(json!({"public_key": key(33), "key_created": true}))
            }
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(Bus::new().with_agent(agent));
    })
}

static HUB_REFUSES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn vpn_agent_that_can_refuse() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new(|kind, params| match kind {
            action::VPN_CONVERGE if HUB_REFUSES.load(std::sync::atomic::Ordering::SeqCst) => {
                Err("the hub refuses".into())
            }
            action::VPN_CONVERGE => Ok(json!({
                "wireguard": {"public_key": key(1)},
                "dns": {"digest": orbit_hub_core::vpn_zone::expected_digest(kind, params).unwrap_or_default()}
            })),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new().with_agent(agent));
    })
}

static SSH: LazyLock<Arc<FakeBootstrap>> = LazyLock::new(|| {
    Arc::new(FakeBootstrap {
        wireguard_public_key: Some(key(33)),
        ..FakeBootstrap::default()
    })
});

const AGENT_COMMIT: &str = "1111111111111111111111111111111111111111";
const AGENT_RELEASE: &str = "https://gateway.orbit/api/v1/hub/agent-assets/1111111111111111111111111111111111111111/download";

fn vpn_bootstrap() -> Application {
    crate::app::testing_with(|state| {
        state.node_add_timeout = chrono::TimeDelta::zero();
        state.bootstrap = SSH.clone();
        state.hooks.resolve_bootstrap_agent = Some(|_| {
            Box::pin(async {
                Ok(Some(bootstrap::ResolvedAgent {
                    agent: bootstrap::Agent {
                        path: "unused-by-fake".into(),
                        version: AGENT_COMMIT.into(),
                        size: 42,
                        sha256: "b".repeat(64),
                    },
                    commit: Some(AGENT_COMMIT.into()),
                    tarball_sha256: Some("a".repeat(64)),
                    release_url: Some(AGENT_RELEASE.into()),
                }))
            })
        });
        let agent = Agent::new(|kind, params| match kind {
            action::VPN_CONVERGE => Ok(json!({
                "wireguard": {"public_key": key(1)},
                "dns": {"digest": orbit_hub_core::vpn_zone::expected_digest(kind, params).unwrap_or_default()}
            })),
            action::NODE_WIREGUARD_CONVERGE => Ok(json!({"public_key": key(33)})),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new().with_agent(agent));
    })
}

#[laravel::test(app = vpn_bootstrap)]
async fn enrollment_adds_a_hub_peer_before_check_in_and_revokes_it_on_timeout(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    db::record_seal_key("vpn", &agent.seal_key("vpn"))
        .await
        .unwrap();
    let (status, reply) = call(
        &s,
        Method::PATCH,
        VPN,
        Some(json!({"address": "10.44.0.1/24", "endpoint": "192.0.2.1:51820"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (status, reply) = call(&s, Method::POST, CONVERGE, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");

    let start = || {
        call(
            &s,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({
                "name": "fresh",
                "host": "192.0.2.2",
                "wireguard_ip": "10.44.0.5",
                "ssh_host_fingerprint": "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            })),
        )
    };
    let (status, reply) = start().await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "failed", "{outcome}");
    assert!(outcome["error"].as_str().unwrap().contains("no heartbeat"));
    let failed = db::get_node("fresh").await.unwrap().unwrap();
    assert!(failed.node_key.is_none());
    assert!(failed.wireguard_public_key.is_none());
    assert!(failed.can_reenroll());
    let pushes = db::list_operations(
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
    let rollback = finished(&s, &pushes[0].1.id.to_string()).await;
    assert_eq!(rollback["status"], "succeeded", "{rollback}");
    let runs = agent.runs();
    assert_eq!(runs[1].kind, action::VPN_CONVERGE);
    assert_eq!(runs[1].params["peers"][0]["public_key"], key(33));
    assert_eq!(runs[2].kind, action::VPN_CONVERGE);
    assert_eq!(runs[2].params["peers"], json!([]));

    // Let the retried peer check in once the hub applies the peer list.
    agent.hold_kind(action::VPN_CONVERGE);
    let (status, reply) = start().await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    let peer = &SSH.wireguard_peers.lock().unwrap()[1].clone().unwrap();
    assert_eq!(peer["address"], "10.44.0.5/24");
    assert_eq!(peer["hub"]["endpoint"], "192.0.2.1:51820");
    assert_eq!(peer["hub"]["public_key"], key(1));
    assert_eq!(peer["hub"]["allowed_ips"], "10.44.0.0/24");
    assert_eq!(peer["dns"]["server"], "10.44.0.1");
    let hub = agent.runs().pop().unwrap();
    assert_eq!(hub.node, "vpn");
    assert_eq!(hub.kind, action::VPN_CONVERGE);
    assert_eq!(hub.params["peers"][0]["public_key"], key(33));
    let node = db::get_node("fresh").await.unwrap().unwrap();
    assert!(node.node_key.is_some());
    assert_eq!(node.wireguard_public_key, Some(key(33)));
    assert!(!node.has_checked_in());
    let now = Utc::now();
    let observed: orbit_proto::state::NodeState = serde_json::from_value(json!({
        "node": node.name,
        "observed_at": now,
        "roles": {},
        "tools": {},
        "settings": "s",
        "agent": {
            "version": "0.1.0",
            "started_at": now,
            "runtime_version": AGENT_COMMIT,
            "sha256": "b".repeat(64),
            "seal_key": agent.seal_key("fresh"),
        },
    }))
    .unwrap();
    crate::presence::test_node_state_put(&s, observed, now, true).await;
    s.bus.release_held();

    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    assert_eq!(outcome["result"]["bootstrap"]["agent_commit"], AGENT_COMMIT);
    let tool = db::tools::find("fresh", db::tools::ORBIT_MANAGER, db::tools::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tool.status, "installed");
    assert!(tool.owned);
    assert_eq!(tool.installed_version.as_deref(), Some(AGENT_COMMIT));
    assert_eq!(tool.confirmed_agent_binary(), Some("b".repeat(64).as_str()));
    assert_eq!(tool.release.unwrap().url, AGENT_RELEASE);
}

#[laravel::test(app = vpn_agent)]
async fn fast_node_converge_skips_a_peer_with_matching_applied_input(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    node("beast", "10.44.0.5", None).await;
    for name in ["vpn", "beast"] {
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
    }
    db::node_settings::set_wireguard_key("beast", &key(5))
        .await
        .unwrap();
    let (status, reply) = call(
        &s,
        Method::PATCH,
        VPN,
        Some(json!({"address": "10.44.0.1/24"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (status, reply) = call(&s, Method::POST, CONVERGE, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    vpn::converge_node(&s, "beast", vpn::PeerConverge::IfChanged)
        .await
        .unwrap();
    let runs = agent.runs();
    let peer = runs
        .iter()
        .find(|r| r.kind == action::NODE_WIREGUARD_CONVERGE)
        .unwrap();
    let now = Utc::now();
    crate::presence::test_seen("beast", "0.1.0", now)
        .await
        .unwrap();
    let mut report: NodeState = serde_json::from_value(json!({
        "node": "beast",
        "observed_at": now,
        "roles": {},
        "tools": {"agent": {"orbit-agent": "0.1.0"}},
        "settings": "",
        "role_settings": orbit_proto::RoleSettings::default().digest(),
        "firewall": {
            "mode": "enforce", "detected_mode": "enforce", "in_sync": true,
            "transport_ports": s.firewall_ports.transport()
        }
    }))
    .unwrap();
    report.wireguard_peer = Some(WireGuardPeerState {
        input_digest: wireguard_peer_input_digest(&peer.params).unwrap(),
        public_key: key(33),
    });
    s.node_states.record(report.clone(), now);

    let uri = "/api/v1/nodes/beast/converge";
    let (status, reply) = call(&s, Method::POST, uri, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    assert_eq!(
        outcome["result"]["nodes"]["beast"]["vpn"]["skipped"],
        "vpn.unchanged"
    );
    let non_cluster_lan = |list: &[crate::bus::fake::Run]| {
        list.iter()
            .filter(|r| r.kind != action::FIREWALL_CLUSTER_LAN)
            .count()
    };
    assert_eq!(
        non_cluster_lan(&agent.runs()),
        non_cluster_lan(&runs),
        "a matching node gets no WireGuard orders"
    );

    // An online quiet peer whose matching state is >75 s old still skips with vpn.unchanged.
    let old_at = now - chrono::TimeDelta::minutes(10);
    let mut old_report = report.clone();
    old_report.observed_at = old_at;
    s.node_states.record(old_report, old_at);
    let (status, reply) = call(&s, Method::POST, uri, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    assert_eq!(
        outcome["result"]["nodes"]["beast"]["vpn"]["skipped"],
        "vpn.unchanged"
    );
    assert_eq!(
        non_cluster_lan(&agent.runs()),
        non_cluster_lan(&runs),
        "a quiet online peer past 75 s still gets no WireGuard orders"
    );

    // An offline peer with the same cached state must not skip with vpn.unchanged.
    crate::presence::test_seen("beast", "0.1.0", old_at)
        .await
        .unwrap();
    let (status, reply) = call(&s, Method::POST, uri, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "failed", "{outcome}");
    assert!(
        outcome["error"]
            .as_str()
            .is_some_and(|e| e.contains("node is offline")),
        "{outcome}"
    );
    crate::presence::test_seen("beast", "0.1.0", Utc::now())
        .await
        .unwrap();

    report.wireguard_peer.as_mut().unwrap().input_digest = "0".repeat(64);
    s.node_states.record(report, Utc::now());
    let (status, reply) = call(&s, Method::POST, uri, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    let after_drift = agent.runs();
    assert_eq!(non_cluster_lan(&after_drift), non_cluster_lan(&runs) + 1);
    assert!(
        after_drift
            .iter()
            .skip(runs.len())
            .any(|r| r.kind == action::NODE_WIREGUARD_CONVERGE)
    );
}

#[laravel::test(app = vpn_agent)]
async fn role_writes_refresh_the_hub_dns_after_commit(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    node("a-source", "10.44.0.61", Some("gateway")).await;
    db::set_role("a-source", "websocket", "active", Utc::now())
        .await
        .unwrap();
    // The websocket listener binds the destination's private host address.
    db::insert_node("z-target", "10.44.0.62", &[], Utc::now())
        .await
        .unwrap();
    store::set_wireguard_ip("z-target", Some("10.44.0.62".parse().unwrap()))
        .await
        .unwrap();
    for name in ["vpn", "a-source", "z-target"] {
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
    }
    let (status, reply) = call(
        &s,
        Method::PATCH,
        VPN,
        Some(json!({"address": "10.44.0.1/24"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (status, reply) = call(&s, Method::POST, CONVERGE, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    for name in ["a-source", "z-target"] {
        crate::presence::test_seen(name, "0.1.0", Utc::now())
            .await
            .unwrap();
    }
    let serving = crate::api::tests::SERVING_IP.to_string();
    // The first converge already answers `gateway.orbit` with the roleless serving host, not the `gateway` role.
    let first = agent
        .runs()
        .into_iter()
        .rfind(|r| r.kind == action::VPN_CONVERGE)
        .expect("the explicit converge reaches the hub");
    assert_eq!(
        first.params["dns"]["records"]["gateway.orbit"],
        json!(serving)
    );
    // Hub (`gateway`) does not relocate, so a websocket move covers relocation's DNS refresh. A `gateway` role
    // write derives no DNS: `gateway.orbit` stays with the serving host.
    for (method, path, body, record, answer) in [
        (
            Method::POST,
            "/api/v1/nodes/z-target/roles/websocket/relocate",
            json!({"force": true}),
            "reverb.orbit",
            Some(json!("10.44.0.62")),
        ),
        (
            Method::DELETE,
            "/api/v1/nodes/a-source/roles/hub",
            json!({"force": true}),
            "gateway.orbit",
            None,
        ),
        (
            Method::POST,
            "/api/v1/nodes/z-target/roles",
            json!({"role": "hub"}),
            "gateway.orbit",
            None,
        ),
    ] {
        let before = agent.runs().len();
        let (status, reply) = call(&s, method, path, Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
        assert_eq!(outcome["status"], "succeeded", "{outcome}");
        let pushes = db::list_operations(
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
        let push = finished(&s, &pushes[0].1.id.to_string()).await;
        assert_eq!(push["status"], "succeeded", "{push}");
        let runs = agent.runs();
        let hub = runs[before..]
            .iter()
            .rfind(|r| r.kind == action::VPN_CONVERGE);
        match answer {
            Some(answer) => {
                let hub = hub.expect("a committed role change sends the hub new DNS");
                assert_eq!(hub.params["dns"]["records"][record], answer, "{path}");
            }
            None => assert!(hub.is_none(), "{path}: a gateway role write sends no DNS"),
        }
        let (status, view) = call(&s, Method::GET, VPN, None).await;
        assert_eq!(status, StatusCode::OK, "{view}");
        assert_eq!(
            view["data"]["dns"]["records"]["gateway.orbit"],
            json!(serving),
            "{path}"
        );
    }
}

#[laravel::test(app = vpn_agent)]
async fn serving_node_binds_authority_and_hub_orbit_even_without_hub_role(app: Application) {
    use crate::access;
    use crate::api::tests::{SERVING_IP, SERVING_NODE};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    // `a-gw` sorts before the serving host and holds an active `gateway` role; `b-gw` holds a pending one.
    node("vpn", "10.44.0.1", Some("vpn")).await;
    node("a-gw", "10.44.0.2", Some("gateway")).await;
    node("b-gw", "10.44.0.3", None).await;
    db::set_role("b-gw", "gateway", "pending", Utc::now())
        .await
        .unwrap();
    db::record_seal_key("vpn", &agent.seal_key("vpn"))
        .await
        .unwrap();
    let serving = db::get_node(SERVING_NODE).await.unwrap().unwrap();
    assert!(!serving.agent && serving.roles.is_empty());

    // Authority and grant selection bind to the roleless, agentless serving host alone.
    assert!(
        access::has_control_plane_authority(&s, SERVING_NODE)
            .await
            .unwrap()
    );
    for holder in ["a-gw", "b-gw"] {
        assert!(
            !access::has_control_plane_authority(&s, holder)
                .await
                .unwrap(),
            "{holder}"
        );
        assert!(
            !access::has_hub_authority(&s, holder).await.unwrap(),
            "{holder}"
        );
    }
    assert_eq!(
        access::hub_node(&s).await.unwrap().as_deref(),
        Some(SERVING_NODE)
    );
    db::access::add_grant("b-gw", "a-gw", Utc::now())
        .await
        .unwrap();
    assert!(!access::has_hub_authority(&s, "b-gw").await.unwrap());

    // `gateway.orbit` answers with the serving host, in the view and in the hub's DNS.
    let (status, reply) = call(
        &s,
        Method::PATCH,
        VPN,
        Some(json!({"address": "10.44.0.1/24"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["hub"], "vpn");
    let (status, reply) = call(&s, Method::POST, CONVERGE, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    let hub = agent
        .runs()
        .into_iter()
        .rfind(|r| r.kind == action::VPN_CONVERGE)
        .expect("the explicit converge reaches the hub");
    let view = vpn::view(&s).await.unwrap();
    for dns in [&hub.params["dns"], &view["dns"]] {
        for name in crate::vpn::zone::HUB_NAMES {
            assert_eq!(dns["records"][name], SERVING_IP.to_string(), "{name}");
        }
        assert_eq!(dns["records"]["a-gw.orbit"], "10.44.0.2");
    }

    // Without `ORBIT_SERVING_NODE` nothing holds Hub authority or answers `gateway.orbit`, roles included.
    let mut unset = AppState::clone(&s);
    unset.serving_node = None;
    unset.node_http_address = None;
    assert_eq!(access::hub_node(&unset).await.unwrap(), None);
    assert!(
        !access::has_control_plane_authority(&unset, "a-gw")
            .await
            .unwrap()
    );
    assert!(!access::has_hub_authority(&unset, "a-gw").await.unwrap());
    let view = vpn::view(&unset).await.unwrap();
    for name in crate::vpn::zone::HUB_NAMES {
        assert_eq!(view["dns"]["records"][name], Value::Null, "{name}");
    }
    assert_eq!(view["dns"]["records"]["a-gw.orbit"], "10.44.0.2");

    // An agentless serving host without a node record answers from `ORBIT_SERVING_ADDRESS`.
    let mut agentless = AppState::clone(&s);
    agentless.serving_node = Some("hub-host".into());
    agentless.node_http_address = Some((std::net::Ipv4Addr::new(10, 44, 0, 9), 8080).into());
    assert!(
        access::has_control_plane_authority(&agentless, "hub-host")
            .await
            .unwrap()
    );
    let view = vpn::view(&agentless).await.unwrap();
    assert_eq!(view["dns"]["records"]["gateway.orbit"], "10.44.0.9");
}

#[laravel::test(app = crate::app::testing)]
async fn vpn_tools_use_the_same_access_and_dispatch_as_http(app: Application) {
    let s = state(&app).await;
    assert_eq!(app.get(VPN).await.status(), StatusCode::FORBIDDEN);
    crate::api::tests::record_serving().await;
    let response = s
        .app
        .post("/mcp")
        .with_ip(crate::api::tests::SERVING_IP)
        .json(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/list",
        }))
        .await;
    let reply: Value = serde_json::from_str(&response.text()).unwrap();
    let tools = reply["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"));
    for name in ["vpn-show", "vpn-update", "vpn-converge"] {
        assert!(tools.iter().any(|tool| tool["name"] == name), "{name}");
    }
    assert!(tools.iter().all(|tool| tool["name"] != "vpn-import"));
    let (status, _) = call(&s, Method::POST, "/api/v1/vpn/import", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

fn split_topology_agent() -> Application {
    crate::app::testing_with(|state| {
        state.domain_suffix = "mesh".into();
        let agent = Agent::new(|kind, params| match kind {
            action::VPN_CONVERGE => Ok(json!({
                "wireguard": {"public_key": key(1)},
                "dns": {"digest": orbit_hub_core::vpn_zone::expected_digest(kind, params).unwrap_or_default()}
            })),
            action::NODE_WIREGUARD_CONVERGE => {
                Ok(json!({"public_key": key(33), "key_created": true}))
            }
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new().with_agent(agent));
    })
}

#[laravel::test(app = split_topology_agent)]
async fn split_topology_separates_serving_access_ordinary_and_role_dns_reverb_and_the_message_bus(
    app: Application,
) {
    use crate::access;
    use crate::api::tests::{SERVING_IP, SERVING_NODE};
    use std::net::Ipv4Addr;

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();

    // Fixture:
    // - Serving Hub host (`gateway-host` at 10.44.0.7): agentless, zero ordinary role rows.
    // - Distinct VPN domain (`mesh`): ordinary `<node>.mesh` answers cannot mask `.orbit` role answers.
    // - VPN hub role on `vpn` (10.44.0.1), application Reverb websocket role on `services` (10.44.0.20),
    //   and managed peer `beast` (10.44.0.5) with one requester LAN override.
    node("vpn", "10.44.0.1", Some("vpn")).await;
    node("services", "10.44.0.20", Some("websocket")).await;
    node("beast", "10.44.0.5", Some("app-dev")).await;
    for name in ["vpn", "services", "beast"] {
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
    }
    db::node_settings::set_wireguard_key("beast", &key(5))
        .await
        .unwrap();

    // Serving identity vs access logic: the single agentless serving host has no ordinary role rows
    // and cannot take managed roles, yet still holds control-plane and Hub authority.
    let serving = db::get_node(SERVING_NODE).await.unwrap().unwrap();
    assert!(!serving.agent);
    assert_eq!(serving.wireguard_ip.as_deref(), Some("10.44.0.7"));
    assert!(serving.roles.is_empty());
    let (status, roles_reply) = call(
        &s,
        Method::GET,
        &format!("/api/v1/nodes/{SERVING_NODE}/roles"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{roles_reply}");
    assert_eq!(roles_reply["data"], json!([]));
    let (status, add_role) = call(
        &s,
        Method::POST,
        &format!("/api/v1/nodes/{SERVING_NODE}/roles"),
        Some(json!({"role": "hub"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{add_role}");
    assert_eq!(add_role["error"]["code"], "operation.kind_unavailable");

    assert!(
        access::has_control_plane_authority(&s, SERVING_NODE)
            .await
            .unwrap()
    );
    assert_eq!(
        access::hub_node(&s).await.unwrap().as_deref(),
        Some(SERVING_NODE)
    );
    assert!(access::has_hub_authority(&s, SERVING_NODE).await.unwrap());
    assert!(!access::has_hub_authority(&s, "beast").await.unwrap());

    // Negative control: ungranted peer `beast` is refused on control-plane endpoints, naming `gateway-host`.
    let beast_ip = Ipv4Addr::new(10, 44, 0, 5);
    for path in [VPN, "/api/v1/realtime"] {
        let refused = app.request(Method::GET, path).with_ip(beast_ip).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{path}");
        let body: Value = serde_json::from_str(&refused.text()).unwrap();
        assert_eq!(body["error"]["code"], "node_access.required", "{path}");
        assert_eq!(
            body["error"]["details"]["serving_node"]["name"], SERVING_NODE,
            "{path}"
        );
    }

    // Granting `beast` access to the serving host confers Hub authority without adding any role row.
    let (status, granted) = call(
        &s,
        Method::PUT,
        &format!("/api/v1/nodes/{SERVING_NODE}/access/beast"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{granted}");
    assert!(access::has_hub_authority(&s, "beast").await.unwrap());

    // Configure VPN with hub on `vpn` and distinct domain (`mesh`), plus one requester override for `beast`.
    let (status, reply) = call(
        &s,
        Method::PATCH,
        VPN,
        Some(json!({
            "address": "10.44.0.1/24",
            "endpoint": "198.51.100.10:51820",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["domain"], "mesh");
    assert_eq!(reply["data"]["hub"], "vpn");

    let cluster_id = db::clusters::insert(
        &db::clusters::Fields {
            name: "Lab".into(),
            tld: Some("lab".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    store::set_cluster_answer(
        &vpn::zone::ClusterAnswer {
            cluster_id,
            tld: Some("lab".into()),
            names: vec!["app.internal".into()],
            router_address: "10.44.0.20".parse().unwrap(),
        },
        Utc::now(),
    )
    .await
    .unwrap();

    let (status, reply) = call(&s, Method::POST, CONVERGE, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");

    // Compare ordinary host DNS answers (`<node>.mesh`), role-derived DNS answers (`reverb.orbit`),
    // and requester overrides in both GET /api/v1/vpn and the delivered `vpn.converge` payload.
    let vpn_res = app.request(Method::GET, VPN).with_ip(beast_ip).await;
    assert_eq!(vpn_res.status(), StatusCode::OK);
    let view: Value = serde_json::from_str(&vpn_res.text()).unwrap();
    let hub_runs = agent.runs();
    assert_eq!(hub_runs[0].kind, action::VPN_CONVERGE);
    assert_eq!(hub_runs[0].node, "vpn");

    for dns in [&view["data"]["dns"], &hub_runs[0].params["dns"]] {
        // Ordinary host records under distinct domain `mesh`.
        assert_eq!(dns["records"]["gateway-host.mesh"], SERVING_IP.to_string());
        assert_eq!(dns["records"]["vpn.mesh"], "10.44.0.1");
        assert_eq!(dns["records"]["services.mesh"], "10.44.0.20");
        assert_eq!(dns["records"]["beast.mesh"], "10.44.0.5");
        assert_eq!(dns["records"]["gateway.mesh"], Value::Null);
        assert_eq!(dns["records"]["reverb.mesh"], Value::Null);

        // Role-derived application Reverb record points to `services`, distinct from serving host and VPN hub.
        assert_eq!(dns["records"]["reverb.orbit"], "10.44.0.20");
        // The roleless, agentless serving host alone answers `gateway.orbit`, distinct from the VPN hub.
        for name in crate::vpn::zone::HUB_NAMES {
            assert_eq!(dns["records"][name], SERVING_IP.to_string(), "{name}");
        }

        // Cluster members receive the Router's WireGuard address (10.44.0.20) with no LAN override.
        assert_eq!(dns["requesters"]["10.44.0.7"], SERVING_NODE);
        assert_eq!(dns["requesters"]["10.44.0.1"], "vpn");
        assert_eq!(dns["requesters"]["10.44.0.20"], "services");
        assert_eq!(dns["requesters"]["10.44.0.5"], "beast");
        assert_eq!(dns["suffixes"]["lab"], "10.44.0.20");
        assert_eq!(dns["records"]["app.internal"], "10.44.0.20");
        assert_eq!(dns["overrides"], json!({}));
    }

    // Application Reverb (`websocket` role on `services` / `reverb.orbit`) is distinct from the message bus
    // (`/api/v1/realtime`), which runs beside the Hub here.
    let realtime_res = app
        .request(Method::GET, "/api/v1/realtime")
        .with_ip(beast_ip)
        .await;
    assert_eq!(realtime_res.status(), StatusCode::OK);
    let realtime_body: Value = serde_json::from_str(&realtime_res.text()).unwrap();
    assert_eq!(realtime_body["data"]["endpoints"], json!([]));
    assert_eq!(realtime_body["data"]["subject"], "conn.events");
    assert_eq!(
        realtime_body["data"]["auth_endpoint"],
        "/api/v1/realtime/auth"
    );
    let (status, ws_registry) = call(&s, Method::GET, "/api/v1/websocket-registry", None).await;
    assert_eq!(status, StatusCode::OK, "{ws_registry}");

    // Resolver selection (`dns.server`), transport endpoint (`hub.endpoint`), and private answers are separate:
    // converging peer `beast` delivers hub WireGuard IP as resolver and configured endpoint as transport.
    vpn::converge_node(&s, "beast", vpn::PeerConverge::IfChanged)
        .await
        .unwrap();
    let runs_after_peer = agent.runs();
    let peer_order = runs_after_peer
        .iter()
        .find(|r| r.kind == action::NODE_WIREGUARD_CONVERGE && r.node == "beast")
        .expect("peer converge order for beast");
    assert_eq!(peer_order.params["hub"]["endpoint"], "198.51.100.10:51820");
    assert_eq!(peer_order.params["dns"]["server"], "10.44.0.1");
    assert_eq!(
        peer_order.params["dns"]["domains"],
        json!(["beast", "lab", "mesh", "orbit"])
    );

    // Changing only the hub transport endpoint pushes only peer convergence: resolver and private answers stay intact.
    crate::presence::test_seen("beast", "0.1.0", Utc::now())
        .await
        .unwrap();
    let before_endpoint_patch = agent.runs().len();
    let (status, reply) = call(
        &s,
        Method::PATCH,
        VPN,
        Some(json!({"endpoint": "198.51.100.20:51820"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let pushes = db::list_operations(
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
    let push = finished(&s, &pushes[0].1.id.to_string()).await;
    assert_eq!(push["status"], "succeeded", "{push}");
    let after_endpoint_patch = agent.runs();
    let new_runs = &after_endpoint_patch[before_endpoint_patch..];
    assert!(
        new_runs.iter().all(|r| r.kind != action::VPN_CONVERGE),
        "transport endpoint update must not rewrite hub private DNS answers"
    );
    let updated_peer = new_runs
        .iter()
        .find(|r| r.kind == action::NODE_WIREGUARD_CONVERGE && r.node == "beast")
        .expect("endpoint update pushes new transport endpoint to online peer");
    assert_eq!(
        updated_peer.params["hub"]["endpoint"],
        "198.51.100.20:51820"
    );
    assert_eq!(updated_peer.params["dns"]["server"], "10.44.0.1");
    let (_, after_view) = call(&s, Method::GET, VPN, None).await;
    assert_eq!(after_view["data"]["dns"], view["data"]["dns"]);
}

fn configure_serving_adopt(state: &mut AppState, timeout: chrono::TimeDelta) {
    state.node_add_timeout = timeout;
    let ssh = Arc::new(FakeBootstrap {
        wireguard_public_key: Some(key(77)),
        ..FakeBootstrap::default()
    });
    state.bootstrap = ssh;
    let agent = Agent::new(|kind, params| match kind {
        action::VPN_CONVERGE => Ok(json!({
            "wireguard": {"public_key": key(1)},
            "dns": {"digest": orbit_hub_core::vpn_zone::expected_digest(kind, params).unwrap_or_default()}
        })),
        action::NODE_WIREGUARD_CONVERGE => Ok(json!({"public_key": key(77), "key_created": true})),
        action::NODE_REMOVE => Ok(json!({
            "systemd": true,
            "unit": "orbit-agent.service",
            "stopping": true,
            "remove_firewall": params["remove_firewall"].as_bool().unwrap_or(false),
        })),
        _ => Ok(json!({})),
    });
    state.bus = Arc::new(Bus::new().with_agent(agent));
}

fn serving_adopt_timeout_app() -> Application {
    crate::app::testing_with(|state| configure_serving_adopt(state, chrono::TimeDelta::zero()))
}

fn serving_adopt_app() -> Application {
    crate::app::testing_with(|state| configure_serving_adopt(state, chrono::TimeDelta::seconds(30)))
}

#[laravel::test(app = serving_adopt_timeout_app)]
async fn serving_host_adoption_failure_before_check_in_keeps_wireguard_key_and_stays_agentless(
    app: Application,
) {
    use orbit_hub_core::testing::{SERVING_IP, SERVING_NODE};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    db::record_seal_key("vpn", &agent.seal_key("vpn"))
        .await
        .unwrap();
    let (status, reply) = call(
        &s,
        Method::PATCH,
        VPN,
        Some(json!({"address": "10.44.0.1/24", "endpoint": "192.0.2.1:51820"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (status, reply) = call(&s, Method::POST, CONVERGE, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");

    // Seed the serving host with an existing WireGuard public key, active `bus` role, and a grant.
    let hub_wg_key = key(42);
    db::node_settings::set_wireguard_key(SERVING_NODE, &hub_wg_key)
        .await
        .unwrap();
    db::set_role(SERVING_NODE, "bus", "active", Utc::now())
        .await
        .unwrap();
    db::access::add_grant("vpn", SERVING_NODE, Utc::now())
        .await
        .unwrap();
    let runs_before = agent.runs().len();
    let nodes_before = db::list_nodes(None, 100).await.unwrap().len();

    let (status, reply) = call(
        &s,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({
            "name": SERVING_NODE,
            "host": "127.0.0.1",
            "wireguard_ip": SERVING_IP.to_string(),
            "ssh_host_fingerprint": "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(
        reply["data"]["input"]["harden_ssh"], false,
        "serving host defaults harden_ssh to false"
    );
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "failed", "{outcome}");
    assert!(outcome["error"].as_str().unwrap().contains("no heartbeat"));

    // No VPN work was sent and no second node record was created.
    assert_eq!(agent.runs().len(), runs_before);
    assert_eq!(db::list_nodes(None, 100).await.unwrap().len(), nodes_before);

    // WireGuard public key, address, roles, and grants stay intact; record remains agentless and retryable.
    let after = db::get_node(SERVING_NODE).await.unwrap().unwrap();
    assert!(!after.agent);
    assert!(!after.has_checked_in());
    assert!(after.can_adopt_serving());
    assert!(after.node_key.is_none());
    assert_eq!(after.host, SERVING_IP.to_string());
    assert_eq!(after.wireguard_ip.as_deref(), Some("10.44.0.7"));
    assert_eq!(
        after.wireguard_public_key.as_deref(),
        Some(hub_wg_key.as_str())
    );
    assert!(
        after
            .roles
            .iter()
            .any(|r| r.role == "bus" && r.status == "active"),
        "existing roles stay intact: {:?}",
        after.roles
    );
    assert!(db::tools::list(SERVING_NODE).await.unwrap().is_empty());
    assert!(db::access::has_grant("vpn", SERVING_NODE).await.unwrap());
}

/// Waits for the serving host's bootstrap to store `node_key`, then reports its Agent's connection and first NodeState.
async fn serving_agent_checks_in(s: &crate::api::tests::TestState, agent: &Agent) {
    use orbit_hub_core::testing::SERVING_NODE;

    for _ in 0..100 {
        if db::get_node(SERVING_NODE)
            .await
            .unwrap()
            .unwrap()
            .node_key
            .is_some()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let now = Utc::now();
    let observed: orbit_proto::state::NodeState = serde_json::from_value(json!({
        "node": SERVING_NODE,
        "observed_at": now,
        "roles": {},
        "tools": {},
        "settings": "s",
        "agent": {
            "version": "0.1.0",
            "started_at": now,
            "seal_key": agent.seal_key(SERVING_NODE),
        },
    }))
    .unwrap();
    crate::presence::test_node_state_put(s, observed, now, true).await;
}

/// The serving host keeps its roles when its Agent is removed, and may record the Hub's role under its former name. It
/// adopts an Agent again with the roles the API shows: the one row stays, and another role still conflicts.
#[laravel::test(app = serving_adopt_app)]
async fn serving_host_readopts_with_the_public_name_of_a_role_it_recorded_as_hub(app: Application) {
    use orbit_hub_core::testing::{SERVING_IP, SERVING_NODE};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    db::set_role(SERVING_NODE, "gateway", "active", Utc::now())
        .await
        .unwrap();
    db::activate_adopted_agent(SERVING_NODE).await.unwrap();
    db::return_node_to_agentless(SERVING_NODE).await.unwrap();
    let held = async || {
        db::list_roles(SERVING_NODE)
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.role, r.status))
            .collect::<Vec<_>>()
    };
    let recorded = [("gateway".to_owned(), "active".to_owned())];
    assert_eq!(held().await, recorded);
    let uri = format!("/api/v1/nodes/{SERVING_NODE}/roles");
    let (_, shown) = call(&s, Method::GET, &uri, None).await;
    assert_eq!(shown["data"][0]["role"], "hub", "{shown}");

    let adopt = async |role: &str| {
        let body = json!({
            "name": SERVING_NODE,
            "host": "127.0.0.1",
            "wireguard_ip": SERVING_IP.to_string(),
            "ssh_host_fingerprint": "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "roles": [role],
        });
        call(&s, Method::POST, "/api/v1/nodes", Some(body)).await
    };
    let (status, refused) = adopt("app-dev").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["error"]["code"], "node.role_conflict");
    assert_eq!(
        refused["error"]["message"],
        "Role [app-dev] conflicts with assigned role [hub]."
    );
    assert_eq!(held().await, recorded);

    let (status, reply) = adopt("hub").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["input"]["roles"], json!(["hub"]));
    assert_eq!(held().await, recorded);
    serving_agent_checks_in(&s, agent).await;
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    assert_eq!(held().await, recorded);
    assert!(db::get_node(SERVING_NODE).await.unwrap().unwrap().agent);
}

#[laravel::test(app = serving_adopt_app)]
async fn serving_host_adoption_leaves_wireguard_alone_and_way_back_returns_to_agentless(
    app: Application,
) {
    use orbit_hub_core::testing::{SERVING_IP, SERVING_NODE};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    db::record_seal_key("vpn", &agent.seal_key("vpn"))
        .await
        .unwrap();
    let (status, reply) = call(
        &s,
        Method::PATCH,
        VPN,
        Some(json!({"address": "10.44.0.1/24", "endpoint": "192.0.2.1:51820"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (status, reply) = call(&s, Method::POST, CONVERGE, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");

    let hub_wg_key = key(42);
    db::node_settings::set_wireguard_key(SERVING_NODE, &hub_wg_key)
        .await
        .unwrap();
    db::set_role(SERVING_NODE, "bus", "active", Utc::now())
        .await
        .unwrap();
    db::access::add_grant("vpn", SERVING_NODE, Utc::now())
        .await
        .unwrap();
    let nodes_before = db::list_nodes(None, 100).await.unwrap().len();

    // Way-back refuses an agentless serving host and refuses a non-serving node.
    let (status, reply) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/nodes/{SERVING_NODE}/agent"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "node.executor_unavailable");
    let (status, reply) = call(&s, Method::DELETE, "/api/v1/nodes/vpn/agent", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "node.not_serving_host");

    // Adopt Orbit Agent onto the serving host's existing record.
    let (status, reply) = call(
        &s,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({
            "name": SERVING_NODE,
            "host": "127.0.0.1",
            "wireguard_ip": SERVING_IP.to_string(),
            "ssh_host_fingerprint": "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let op_id = reply["data"]["id"].as_str().unwrap().to_owned();

    serving_agent_checks_in(&s, agent).await;

    let outcome = finished(&s, &op_id).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    assert_eq!(
        outcome["result"]["vpn"],
        json!({"skipped": "vpn.peer_unmanaged"})
    );
    assert_eq!(db::list_nodes(None, 100).await.unwrap().len(), nodes_before);

    let runs = agent.runs();
    let setup = runs
        .iter()
        .find(|r| r.node == SERVING_NODE && r.kind == action::NODE_SETUP)
        .expect("node.setup ran on serving host");
    assert_eq!(setup.params["harden_ssh"], false);
    assert!(
        runs.iter()
            .all(|r| !(r.node == SERVING_NODE && r.kind == action::NODE_WIREGUARD_CONVERGE)),
        "serving host must never receive node.wireguard_converge: {runs:?}"
    );

    let adopted = db::get_node(SERVING_NODE).await.unwrap().unwrap();
    assert!(adopted.agent);
    assert!(adopted.has_checked_in());
    assert_eq!(adopted.host, SERVING_IP.to_string());
    assert_eq!(adopted.wireguard_ip.as_deref(), Some("10.44.0.7"));
    assert_eq!(
        adopted.wireguard_public_key.as_deref(),
        Some(hub_wg_key.as_str())
    );
    assert!(
        adopted
            .roles
            .iter()
            .any(|r| r.role == "bus" && r.status == "active")
    );
    assert!(
        db::tools::find(
            SERVING_NODE,
            db::tools::ORBIT_MANAGER,
            db::tools::AGENT_PACKAGE
        )
        .await
        .unwrap()
        .is_some()
    );

    // Second `node:add` on already-adopted serving host refuses with 409 node.exists.
    let (status, reply) = call(
        &s,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({
            "name": SERVING_NODE,
            "host": "127.0.0.1",
            "wireguard_ip": SERVING_IP.to_string(),
            "ssh_host_fingerprint": "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "node.exists");

    // Converge on the serving host (both direct `vpn::converge_node`, `node:converge`, and `vpn:converge`) sends NO WireGuard work to it.
    let skipped = vpn::converge_node(&s, SERVING_NODE, vpn::PeerConverge::Full)
        .await
        .unwrap();
    assert_eq!(skipped, json!({"skipped": "vpn.peer_unmanaged"}));
    let (status, reply) = call(
        &s,
        Method::POST,
        &format!("/api/v1/nodes/{SERVING_NODE}/converge"),
        Some(json!({"full": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let conv = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(conv["status"], "succeeded", "{conv}");
    assert_eq!(
        conv["result"]["nodes"][SERVING_NODE]["vpn"],
        json!({"skipped": "vpn.peer_unmanaged"})
    );
    let (status, reply) = call(&s, Method::POST, CONVERGE, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let vpn_conv = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(vpn_conv["status"], "succeeded", "{vpn_conv}");
    assert!(
        agent
            .runs()
            .iter()
            .all(|r| !(r.node == SERVING_NODE && r.kind == action::NODE_WIREGUARD_CONVERGE)),
        "no converge path may send WireGuard work to the serving host"
    );

    // `dns_server_override` is refused on the serving host because its WireGuard is unmanaged.
    let (status, reply) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/nodes/{SERVING_NODE}"),
        Some(json!({"dns_server_override": "10.44.0.1"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "node.dns_server_override_unmanaged");

    // `node:remove` still refuses the serving host.
    let (status, reply) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/nodes/{SERVING_NODE}"),
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "node.serving_host");

    // Way back: `DELETE /api/v1/nodes/{serving}/agent` contacts Orbit Agent with `remove_firewall: true` and returns the record to agentless.
    let (status, reply) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/nodes/{SERVING_NODE}/agent"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["kind"], "node.agent_remove");
    let remove_outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(remove_outcome["status"], "succeeded", "{remove_outcome}");
    assert_eq!(remove_outcome["result"]["agent"]["remove_firewall"], true);
    let remove_run = agent
        .runs()
        .into_iter()
        .find(|r| r.node == SERVING_NODE && r.kind == action::NODE_REMOVE)
        .expect("node.remove order sent to serving host");
    assert_eq!(remove_run.params, json!({"remove_firewall": true}));

    let reverted = db::get_node(SERVING_NODE).await.unwrap().unwrap();
    assert!(!reverted.agent);
    assert!(!reverted.has_checked_in());
    assert!(reverted.node_key.is_none());
    assert!(reverted.seal_key.is_none());
    assert!(reverted.version.is_none());
    assert_eq!(reverted.host, SERVING_IP.to_string());
    assert_eq!(reverted.wireguard_ip.as_deref(), Some("10.44.0.7"));
    assert_eq!(
        reverted.wireguard_public_key.as_deref(),
        Some(hub_wg_key.as_str())
    );
    assert!(
        reverted
            .roles
            .iter()
            .any(|r| r.role == "bus" && r.status == "active"),
        "roles stay after returning to agentless"
    );
    assert!(db::tools::list(SERVING_NODE).await.unwrap().is_empty());
    assert!(db::access::has_grant("vpn", SERVING_NODE).await.unwrap());
    assert!(reverted.can_adopt_serving());
}

#[laravel::test(app = serving_adopt_timeout_app)]
async fn harden_ssh_defaults_false_only_for_serving_host_and_remains_overridable(app: Application) {
    use orbit_hub_core::testing::{SERVING_IP, SERVING_NODE};

    let s = state(&app).await;
    let fp = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    // 1. Ordinary node omitting `harden_ssh` -> true.
    let (status, reply) = call(
        &s,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({
            "name": "worker-default",
            "host": "192.0.2.10",
            "wireguard_ip": "10.44.0.20",
            "ssh_host_fingerprint": fp,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["input"]["harden_ssh"], true);
    finished(&s, reply["data"]["id"].as_str().unwrap()).await;

    // 2. Ordinary node with explicit `harden_ssh: false` -> false.
    let (status, reply) = call(
        &s,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({
            "name": "worker-false",
            "host": "192.0.2.11",
            "wireguard_ip": "10.44.0.21",
            "ssh_host_fingerprint": fp,
            "harden_ssh": false,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["input"]["harden_ssh"], false);
    finished(&s, reply["data"]["id"].as_str().unwrap()).await;

    // 3. Serving host omitting `harden_ssh` -> false.
    let (status, reply) = call(
        &s,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({
            "name": SERVING_NODE,
            "host": "127.0.0.1",
            "wireguard_ip": SERVING_IP.to_string(),
            "ssh_host_fingerprint": fp,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["input"]["harden_ssh"], false);
    finished(&s, reply["data"]["id"].as_str().unwrap()).await;

    // 4. Serving host with explicit `harden_ssh: true` -> true.
    let (status, reply) = call(
        &s,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({
            "name": SERVING_NODE,
            "host": "127.0.0.1",
            "wireguard_ip": SERVING_IP.to_string(),
            "ssh_host_fingerprint": fp,
            "harden_ssh": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["input"]["harden_ssh"], true);
    finished(&s, reply["data"]["id"].as_str().unwrap()).await;
}

/// A new WireGuard key counts for a ticket only once the VPN hub took it. Before that the machine with the former key still
/// comes from the node's address, whether the hub is slow or refuses.
#[laravel::test(app = vpn_agent_that_can_refuse)]
async fn a_former_peer_gets_no_ticket_while_the_hub_has_not_taken_the_new_key(app: Application) {
    use crate::api::tests::SERVING_NODE;

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    db::record_seal_key("vpn", &agent.seal_key("vpn"))
        .await
        .unwrap();
    db::access::insert_operator_node("laptop", "10.44.0.13", "macos", Utc::now())
        .await
        .unwrap();
    db::access::add_grant("laptop", SERVING_NODE, Utc::now())
        .await
        .unwrap();
    db::node_settings::set_wireguard_key("laptop", &key(50))
        .await
        .unwrap();
    let ask = async || {
        let ask = app.post("/api/v1/realtime/auth");
        ask.with_ip([10, 44, 0, 13]).await.status()
    };
    assert_eq!(ask().await, StatusCode::OK, "no VPN is configured");

    let address = json!({"address": "10.44.0.1/24", "endpoint": "192.0.2.1:51820"});
    let (status, reply) = call(&s, Method::PATCH, VPN, Some(address)).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let converge = async || {
        let (_, reply) = call(&s, Method::POST, CONVERGE, None).await;
        finished(&s, reply["data"]["id"].as_str().unwrap()).await
    };
    // The hub may have taken the peers of the first converge although the Hub heard no success.
    HUB_REFUSES.store(true, std::sync::atomic::Ordering::SeqCst);
    let outcome = converge().await;
    assert_eq!(outcome["status"], "failed", "{outcome}");
    HUB_REFUSES.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(ask().await, StatusCode::SERVICE_UNAVAILABLE);
    let outcome = converge().await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    let rotate = async |next: u8| {
        let body = json!({"wireguard_public_key": key(next)});
        let (status, reply) = call(&s, Method::PATCH, "/api/v1/nodes/laptop", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
    };
    assert_eq!(ask().await, StatusCode::OK);

    agent.hold_kind(action::VPN_CONVERGE);
    rotate(51).await;
    assert_eq!(ask().await, StatusCode::SERVICE_UNAVAILABLE);
    agent.hold(false);
    s.bus.release_held();
    let taken = async {
        while ask().await != StatusCode::OK {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    let limit = std::time::Duration::from_secs(10);
    tokio::time::timeout(limit, taken).await.unwrap();

    HUB_REFUSES.store(true, std::sync::atomic::Ordering::SeqCst);
    rotate(52).await;
    assert_eq!(ask().await, StatusCode::SERVICE_UNAVAILABLE);
    HUB_REFUSES.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(ask().await, StatusCode::OK, "asking gives the hub the key");
}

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

static SSH: LazyLock<Arc<FakeBootstrap>> = LazyLock::new(|| {
    Arc::new(FakeBootstrap {
        wireguard_public_key: Some(key(33)),
        ..FakeBootstrap::default()
    })
});

const AGENT_COMMIT: &str = "1111111111111111111111111111111111111111";
const AGENT_RELEASE: &str = "https://gateway.orbit/api/v1/gateway/agent-assets/1111111111111111111111111111111111111111/download";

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
        let agent = Agent::new(|kind, _| match kind {
            action::VPN_CONVERGE => Ok(json!({
                "wireguard": {"public_key": key(1)},
                "dns": {"digest": "a".repeat(64)}
            })),
            action::NODE_WIREGUARD_CONVERGE => Ok(json!({"public_key": key(33)})),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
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
    assert!(failed.nats_key.is_none());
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
    assert!(node.nats_key.is_some());
    assert_eq!(node.wireguard_public_key, Some(key(33)));
    assert!(!node.has_checked_in());
    let now = Utc::now();
    let heartbeat = orbit_proto::Heartbeat {
        node: node.name,
        version: "0.1.0".into(),
        started_at: now,
        sent_at: now,
        runtime_version: Some(AGENT_COMMIT.into()),
        sha256: Some("b".repeat(64)),
        install: None,
        seal_key: agent.seal_key("fresh"),
    };
    crate::presence::take_put(
        &s,
        "fresh",
        &serde_json::to_vec(&heartbeat).unwrap(),
        now,
        now,
    )
    .await;
    s.bus.release_held();

    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    assert_eq!(outcome["result"]["bootstrap"]["agent_commit"], AGENT_COMMIT);
    let tool = db::tools::find("fresh", "agent", "orbit-agent")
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
    assert_eq!(
        agent.runs().len(),
        runs.len(),
        "a matching node gets no orders"
    );

    report.wireguard_peer.as_mut().unwrap().input_digest = "0".repeat(64);
    s.node_states.record(report, Utc::now());
    let (status, reply) = call(&s, Method::POST, uri, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let outcome = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(outcome["status"], "succeeded", "{outcome}");
    let after_drift = agent.runs();
    assert_eq!(after_drift.len(), runs.len() + 1);
    assert_eq!(
        after_drift.last().unwrap().kind,
        action::NODE_WIREGUARD_CONVERGE
    );
}

#[laravel::test(app = vpn_agent)]
async fn role_writes_refresh_the_hub_dns_after_commit(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    node("a-source", "10.44.0.61", Some("gateway")).await;
    node("z-target", "10.44.0.62", None).await;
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
    for (method, path, body, answer) in [
        (
            Method::POST,
            "/api/v1/nodes/z-target/roles/gateway/relocate",
            json!({"force": true}),
            json!("10.44.0.62"),
        ),
        (
            Method::DELETE,
            "/api/v1/nodes/z-target/roles/gateway",
            json!({"force": true}),
            Value::Null,
        ),
        (
            Method::POST,
            "/api/v1/nodes/z-target/roles",
            json!({"role": "gateway"}),
            json!("10.44.0.62"),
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
            .rfind(|r| r.kind == action::VPN_CONVERGE)
            .expect("a committed role change sends the hub new DNS");
        assert_eq!(hub.params["dns"]["records"]["gateway.orbit"], answer);
    }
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

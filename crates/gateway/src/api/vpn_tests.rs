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
    bus::{Bus, fake::Agent},
    db::{self, vpn as store},
    vpn::{self, zone::ClusterAnswer},
};

const VPN: &str = "/api/v1/vpn";
const IMPORT: &str = "/api/v1/vpn/import";
const CONVERGE: &str = "/api/v1/vpn/converge";

fn snapshot() -> Value {
    serde_json::from_str(include_str!("../../tests/fixtures/vpn-import/body.json")).unwrap()
}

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

#[laravel::test(app = vpn_agent)]
async fn imports_then_applies_the_complete_zone_and_a_rekey(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    node("beast", "10.44.0.5", Some("app-dev")).await;
    for name in ["vpn", "beast"] {
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
    }

    let (status, report) = call(&s, Method::POST, IMPORT, Some(snapshot())).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["data"]["nodes_matched"], json!(["beast", "vpn"]));
    assert_eq!(report["data"]["hub_peers"], 3);
    assert_eq!(report["data"]["dns_overrides"], 2);
    assert!(
        agent.runs().is_empty(),
        "import stages without contacting agents"
    );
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
    assert_eq!(runs[0].params["peers"].as_array().unwrap().len(), 4);
    assert_eq!(runs[0].params["transport_ports"]["wireguard"], 51820);
    assert_eq!(runs[0].params["dns"]["suffixes"]["test"], "10.44.0.5");
    assert_eq!(
        runs[0].params["dns"]["records"]["gateway.orbit"],
        "10.44.0.2"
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

    let (status, reply) = call(&s, Method::POST, IMPORT, Some(snapshot())).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reply["error"]["code"], "vpn.import_closed");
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
    let (status, reply) = call(&s, Method::POST, IMPORT, Some(snapshot())).await;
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
    let (status, reply) = call(&s, Method::POST, IMPORT, Some(snapshot())).await;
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
async fn import_rolls_back_settings_peers_and_dns_on_an_address_conflict(app: Application) {
    let s = state(&app).await;
    node("reserved", "10.44.0.6", None).await;
    let (status, reply) = call(&s, Method::POST, IMPORT, Some(snapshot())).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "vpn.import_conflict");
    assert!(store::settings().await.unwrap().is_none());
    assert!(store::peers().await.unwrap().is_empty());
    assert!(store::imported().await.unwrap().is_empty());
}

#[laravel::test(app = vpn_agent)]
async fn cluster_dns_switch_waits_for_the_hub_and_withdraw_restores_the_zone(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    node("vpn", "10.44.0.1", Some("vpn")).await;
    db::record_seal_key("vpn", &agent.seal_key("vpn"))
        .await
        .unwrap();
    let (status, _) = call(&s, Method::POST, IMPORT, Some(snapshot())).await;
    assert_eq!(status, StatusCode::OK);
    let (_, reply) = call(&s, Method::POST, CONVERGE, None).await;
    assert_eq!(
        finished(&s, reply["data"]["id"].as_str().unwrap()).await["status"],
        "succeeded"
    );

    let id = db::clusters::insert(
        &db::clusters::Fields {
            name: "Lab".into(),
            tld: Some("test".into()),
            old_orbit_upstream: None,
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
    for name in ["vpn-show", "vpn-update", "vpn-converge", "vpn-import"] {
        assert!(tools.iter().any(|tool| tool["name"] == name), "{name}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn removing_a_managed_private_route_does_not_restore_its_imported_answer(app: Application) {
    let s = state(&app).await;
    node("beast", "10.44.0.5", Some("app-dev")).await;
    let (status, report) = call(&s, Method::POST, IMPORT, Some(snapshot())).await;
    assert_eq!(status, StatusCode::OK, "{report}");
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

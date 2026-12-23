use axum::http::{Method, StatusCode};
use laravel::Application;
use orbit_proto::action;
use serde_json::json;

use crate::db::routes;
use crate::{
    api::tests::{call, finished, state},
    bus::{Bus, fake::Agent},
    db,
};
use chrono::Utc;
use serde_json::Value;

fn route_agent() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, params| {
            Ok(match kind {
                action::ROLE_REMOVE => json!({"kept_for": ["websocket"]}),
                action::NODE_CONVERGE if params["roles"] == json!(["app-dev"]) => {
                    json!({"roles":{"app-dev":{"status":"converged","mailpit_ready":params["mailpit_target"]["address"]=="10.44.0.9"}}})
                }
                action::NODE_CONVERGE => json!({"roles": {"mail-dev": {"status": "converged"}}}),
                _ => json!({}),
            })
        });
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

#[laravel::test(app = route_agent)]
async fn mail_dev_owns_a_private_route_through_add_converge_and_remove(app: Application) {
    let s = state(&app).await;
    db::insert_node("dev", "10.44.0.5", &[], Utc::now())
        .await
        .unwrap();
    db::vpn::set_wireguard_ip("dev", Some("10.44.0.5".parse().unwrap()))
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    crate::presence::test_seen("dev", "0.1.0", Utc::now())
        .await
        .unwrap();
    let domain = format!("mailpit.{}", s.domain_suffix);
    db::insert_node("previous", "10.44.0.8", &[], Utc::now())
        .await
        .unwrap();
    db::set_role("previous", "mail-dev", "active", Utc::now())
        .await
        .unwrap();
    seed_ready_route(&s, "previous").await;
    db::delete_role("previous", "mail-dev").await.unwrap();
    orbit_gateway_test_support::seed_private_dns_record("record", &domain, "10.44.0.8", "").await;
    let (status, body) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/dev/roles",
        Some(json!({
            "role": "mail-dev",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(routes::mailpit_on("previous").await.unwrap().is_none());
    let route = routes::mailpit_on("dev").await.unwrap().unwrap();
    assert_eq!(route.status, "active");
    assert_eq!(
        agent
            .runs()
            .iter()
            .find(|r| r.kind == action::ROLE_ADD)
            .unwrap()
            .params["mailpit_bind"],
        json!({"address":"10.44.0.5","port":1025})
    );
    assert_eq!(route.domain, domain);
    assert!(db::vpn::imported().await.unwrap().is_empty());
    assert!(
        db::node_removal::role_refusal("dev", "mail-dev")
            .await
            .unwrap()
            .is_none()
    );
    let (status, body) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/routes/{}", route.id),
        Some(json!({
            "domain": "other.orbit",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "route.target_conflict");

    let mut stale = route.clone();
    stale.upstream = Some("http://127.0.0.1:8125".into());
    routes::activate_mailpit(&stale, Utc::now()).await.unwrap();
    let (status, body) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/dev/converge",
        Some(json!({
            "roles": ["mail-dev"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let updated = routes::mailpit_on("dev").await.unwrap().unwrap();
    assert_eq!(updated.id, route.id);
    assert_eq!(updated.upstream.as_deref(), Some("http://127.0.0.1:8025"));

    db::set_role("dev", "websocket", "active", Utc::now())
        .await
        .unwrap();
    let (status, body) = call(
        &s,
        Method::DELETE,
        "/api/v1/nodes/dev/roles/mail-dev",
        Some(json!({
            "force": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(routes::mailpit_on("dev").await.unwrap().is_none());
    let sent: Vec<Value> = agent
        .runs()
        .into_iter()
        .filter(|run| run.kind == action::ROUTE_CADDY_CONVERGE)
        .map(|run| run.params["sites"].clone())
        .collect();
    let site = |port| {
        json!([{
            "id": route.id,
            "domain": route.domain,
            "client_network": crate::access::WireGuardNetwork::configured().cidr(),
            "publication": "private",
            "upstream": format!("http://127.0.0.1:{port}"),
        }])
    };
    assert_eq!(sent, [site(8025), site(8025), json!([])]);
}

pub(in crate::api) async fn seed_ready_route(state: &crate::AppState, node: &str) {
    let node = crate::db::get_node(node).await.unwrap().unwrap();
    let port = orbit_proto::role_settings::DEFAULT_MAILPIT_UI_PORT;
    let id = routes::insert_mailpit(
        &routes::NewRoute {
            domain: if node
                .roles
                .iter()
                .any(|r| r.role == "mail-dev" && r.status == "active")
            {
                format!("mailpit.{}", state.domain_suffix)
            } else {
                format!("mailpit.{}.{}", node.name, state.domain_suffix)
            },
            publication: "private".into(),
            node: node.name,
            instance_id: None,
            web_root: None,
            upstream: Some(format!("http://127.0.0.1:{port}")),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    routes::set_status(id, "active", Utc::now()).await.unwrap();
}

#[laravel::test(app = route_agent)]
async fn cutover_waits_for_the_agent_and_follows_the_active_holder(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let now = Utc::now();
    for (node, ip) in [
        ("dev", "10.44.0.3"),
        ("first", "10.44.0.8"),
        ("next", "10.44.0.9"),
    ] {
        db::insert_node_with_settings(
            node,
            "host.example",
            &[],
            &Default::default(),
            Some(ip),
            now,
        )
        .await
        .unwrap();
    }
    db::set_role("dev", "app-dev", "active", now).await.unwrap();
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    crate::presence::test_seen("dev", "0.1.0", now)
        .await
        .unwrap();
    seed_ready_route(&s, "dev").await;
    let (status, body) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/dev/roles",
        Some(json!({"role":"mail-dev"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation.failed");
    assert!(
        body["error"]["details"]["role"]
            .to_string()
            .contains("Converge app-dev")
    );
    assert!(db::get_role("dev", "mail-dev").await.unwrap().is_none());
    assert!(agent.runs().is_empty());
    assert_eq!(
        routes::mailpit_on("dev").await.unwrap().unwrap().domain,
        format!("mailpit.dev.{}", s.domain_suffix)
    );
    for (holder, ready) in [(None, false), (Some("first"), false), (Some("next"), true)] {
        if let Some(node) = holder {
            db::set_role(node, "mail-dev", "active", now).await.unwrap();
        }
        if ready {
            // A create on a Node missing a runtime must leave cutover to the
            // node operation that can withdraw the Route after acknowledgement.
            let report = serde_json::from_value(json!({
                "node":"dev", "observed_at":now, "roles":{}, "tools":{},
                "settings":"", "runtimes":"stale"
            }))
            .unwrap();
            s.node_states.record_receipt(report, now);
            let result = crate::operations::converge::converge_runtimes(&s, "dev", None)
                .await
                .unwrap();
            assert_eq!(result["runtimes"], "converged");
            let run = agent
                .runs()
                .into_iter()
                .rev()
                .find(|r| r.kind == action::NODE_CONVERGE)
                .unwrap();
            assert!(run.params.get("mailpit_target").is_none());
            assert!(routes::mailpit_on("dev").await.unwrap().is_some());
        }
        let (status, body) = call(
            &s,
            Method::POST,
            "/api/v1/nodes/dev/converge",
            Some(json!({"roles":["app-dev"],"full":true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(routes::mailpit_on("dev").await.unwrap().is_none(), ready);
        if let Some(node) = holder {
            db::delete_role(node, "mail-dev").await.unwrap();
        }
    }
    assert!(db::mailpit_target().await.unwrap().is_none());
    let sent = agent.runs();
    let targets: Vec<_> = sent
        .iter()
        .filter(|r| r.kind == action::NODE_CONVERGE)
        .map(|r| r.params["mailpit_target"].clone())
        .collect();
    assert_eq!(
        targets,
        [
            Value::Null,
            json!({"address":"10.44.0.8","port":1025}),
            Value::Null, // runtime preparation
            json!({"address":"10.44.0.9","port":1025})
        ]
    );
    assert_eq!(
        sent.iter()
            .filter(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
            .count(),
        1
    );
}

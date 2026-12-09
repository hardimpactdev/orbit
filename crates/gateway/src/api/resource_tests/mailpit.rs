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
        let agent = Agent::new(|kind, _| {
            Ok(match kind {
                action::ROLE_REMOVE => json!({"kept_for": ["websocket"]}),
                action::NODE_CONVERGE => json!({"roles": {"app-dev": {"status": "converged"}}}),
                _ => json!({}),
            })
        });
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

#[laravel::test(app = route_agent)]
async fn app_dev_owns_a_private_route_through_add_converge_and_remove(app: Application) {
    let s = state(&app).await;
    db::insert_node("dev", "10.44.0.5", &[], Utc::now())
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    crate::presence::test_seen("dev", "0.1.0", Utc::now())
        .await
        .unwrap();
    let domain = format!("mailpit.dev.{}", s.domain_suffix);
    db::vpn::replace_imported(&[crate::vpn::zone::Imported {
        kind: "record".into(),
        name: domain.clone(),
        address: "10.44.0.8".parse().unwrap(),
        requester: String::new(),
    }])
    .await
    .unwrap();
    let (status, body) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/dev/roles",
        Some(json!({
            "role": "app-dev",
            "settings": {"mailpit_ui_port": 8125},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let route = routes::mailpit_on("dev").await.unwrap().unwrap();
    assert_eq!(route.status, "active");
    assert_eq!(route.domain, domain);
    assert!(db::vpn::imported().await.unwrap().is_empty());
    assert!(
        db::node_removal::role_refusal("dev", "app-dev")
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

    let (status, body) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/dev/settings",
        Some(json!({"mailpit_ui_port": 8225})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/dev/converge",
        Some(json!({
            "roles": ["app-dev"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let updated = routes::mailpit_on("dev").await.unwrap().unwrap();
    assert_eq!(updated.id, route.id);
    assert_eq!(updated.upstream.as_deref(), Some("http://127.0.0.1:8225"));

    db::set_role("dev", "websocket", "active", Utc::now())
        .await
        .unwrap();
    let (status, body) = call(
        &s,
        Method::DELETE,
        "/api/v1/nodes/dev/roles/app-dev",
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
            "publication": "private",
            "upstream": format!("http://127.0.0.1:{port}"),
        }])
    };
    assert_eq!(sent, [site(8125), site(8225), json!([])]);
}

pub(in crate::api) async fn seed_ready_route(state: &crate::AppState, node: &str) {
    let node = crate::db::get_node(node).await.unwrap().unwrap();
    let port = node
        .settings
        .mailpit_ui_port
        .unwrap_or(orbit_proto::role_settings::DEFAULT_MAILPIT_UI_PORT);
    let id = routes::insert_mailpit(
        &routes::NewRoute {
            domain: format!("mailpit.{}.{}", node.name, state.domain_suffix),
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

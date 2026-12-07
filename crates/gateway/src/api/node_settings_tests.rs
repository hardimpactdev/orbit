//! `node:update` and `node:role:relocate` handler tests. NATS is not running, so a relocate's role actions fail as for
//! an offline node; the agent paths are proven end to end.

use axum::http::{Method, StatusCode};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, state};
use crate::db::{self, firewall as fdb};

async fn node(name: &str, roles: &[&str]) {
    let roles: Vec<String> = roles.iter().map(|r| (*r).to_owned()).collect();
    db::insert_node(name, "10.0.0.5", &roles, Utc::now())
        .await
        .unwrap();
    for r in &roles {
        db::set_role(name, r, "active", Utc::now()).await.unwrap();
    }
}

async fn patch(state: &TestState, node: &str, body: Value) -> (StatusCode, Value) {
    call(
        state,
        Method::PATCH,
        &format!("/api/v1/nodes/{node}"),
        Some(body),
    )
    .await
}

fn key(byte: u8) -> String {
    STANDARD.encode([byte; 32])
}

#[laravel::test(app = crate::app::testing)]
async fn an_operator_device_takes_a_platform_a_key_and_a_new_name(app: Application) {
    let state = state(&app).await;
    node("ipad", &[]).await;
    fdb::insert(
        &fdb::NewRule {
            node: "ipad",
            action: "allow",
            port: "8443",
            protocol: "tcp",
            source: "any",
            label: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (status, res) = patch(
        &state,
        "ipad",
        json!({"platform": "ipados", "wireguard_public_key": key(1), "name": "nicks-ipad"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["name"], "nicks-ipad");
    assert_eq!(res["data"]["platform"], "ipados");
    assert_eq!(res["data"]["wireguard_public_key"], key(1));
    // Every record keyed by the name follows it.
    assert!(db::get_node("ipad").await.unwrap().is_none());
    assert_eq!(fdb::list(Some("nicks-ipad")).await.unwrap().len(), 1);
    assert_eq!(db::tools::list("nicks-ipad").await.unwrap().len(), 1);
    let (status, _) = call(&state, Method::GET, "/api/v1/nodes/ipad", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A repeat of the same values writes nothing and says so.
    let (status, res) = patch(
        &state,
        "nicks-ipad",
        json!({"name": "nicks-ipad", "platform": "ipados", "wireguard_public_key": key(1)}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["skipped"], "node.unchanged");
    let (_, res) = patch(&state, "nicks-ipad", json!({"platform": "macos"})).await;
    assert!(res.get("meta").is_none(), "{res}");
}

#[laravel::test(app = crate::app::testing)]
async fn only_an_unmanaged_node_takes_a_platform(app: Application) {
    let state = state(&app).await;
    node("web", &["app-dev"]).await;
    node("n1", &[]).await;
    db::test_heartbeat("n1", Utc::now()).await.unwrap();
    for name in ["web", "n1"] {
        let (status, res) = patch(&state, name, json!({"platform": "macos"})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{name}: {res}");
        assert_eq!(res["error"]["code"], "node.platform_managed");
    }
    // Its own platform again is no change, so it is not refused.
    let (status, res) = patch(&state, "web", json!({"platform": "linux"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["skipped"], "node.unchanged");
}

#[laravel::test(app = crate::app::testing)]
async fn update_validates_its_fields(app: Application) {
    let state = state(&app).await;
    node("n1", &[]).await;
    node("n2", &[]).await;
    for body in [
        json!({}),
        json!({"lan_ip": "10.0.0.1"}),
        json!({"name": "bad name"}),
        json!({"name": 5}),
        json!({"name": "n2"}),
        json!({"platform": "windows"}),
        json!({"platform": "macos", "wireguard_public_key": "abc"}),
        json!({"platform": "macos", "wireguard_public_key": STANDARD.encode([1u8; 31])}),
    ] {
        let (status, res) = patch(&state, "n1", body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
    }
    let (status, _) = patch(&state, "zz", json!({"platform": "linux"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[laravel::test(app = crate::app::testing)]
async fn a_managed_node_keeps_its_name_and_its_own_key(app: Application) {
    let state = state(&app).await;
    node("n1", &[]).await;
    db::test_heartbeat("n1", Utc::now()).await.unwrap();
    let (status, res) = patch(&state, "n1", json!({"name": "n9"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.rename_managed");
    let (status, res) = patch(&state, "n1", json!({"wireguard_public_key": key(2)})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_managed");
    assert!(db::get_node("n1").await.unwrap().is_some());
}

#[laravel::test(app = crate::app::testing)]
async fn a_wireguard_key_is_unique_and_never_the_hubs(app: Application) {
    let state = state(&app).await;
    node("hub", &["vpn"]).await;
    node("mac", &[]).await;
    node("ipad", &[]).await;
    db::node_settings::set_wireguard_key("hub", &key(9))
        .await
        .unwrap();
    let (status, res) = patch(
        &state,
        "mac",
        json!({"platform": "macos", "wireguard_public_key": key(9)}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_hub");
    let (status, res) = patch(
        &state,
        "mac",
        json!({"platform": "macos", "wireguard_public_key": key(3)}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = patch(
        &state,
        "ipad",
        json!({"platform": "ipados", "wireguard_public_key": key(3)}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_taken");
    // Nothing of a refused request is written.
    assert_eq!(
        db::get_node("ipad").await.unwrap().unwrap().platform,
        "linux"
    );
    db::node_settings::set_platform("hub", "macos")
        .await
        .unwrap();
    let (status, res) = patch(&state, "hub", json!({"wireguard_public_key": key(4)})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_hub");
}

async fn relocate(state: &TestState, node: &str, role: &str, body: Value) -> (StatusCode, Value) {
    call(
        state,
        Method::POST,
        &format!("/api/v1/nodes/{node}/roles/{role}/relocate"),
        Some(body),
    )
    .await
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_follows_orbits_rules(app: Application) {
    let state = state(&app).await;
    node("a", &["websocket", "database"]).await;
    node("b", &[]).await;
    node("c", &["websocket"]).await;
    for (node, role, body, code) in [
        ("b", "websocket", json!({}), "validation_failed"),
        (
            "b",
            "websocket",
            json!({"force": "yes"}),
            "validation_failed",
        ),
        (
            "b",
            "websocket",
            json!({"force": true, "extra": 1}),
            "validation_failed",
        ),
        ("b", "database", json!({"force": true}), "validation_failed"),
        ("b", "metrics", json!({"force": true}), "validation_failed"),
        ("b", "gateway", json!({"force": true}), "validation_failed"),
        // Two nodes hold websocket: name the source.
        (
            "b",
            "websocket",
            json!({"force": true}),
            "validation_failed",
        ),
        (
            "b",
            "websocket",
            json!({"force": true, "from": "b"}),
            "validation_failed",
        ),
        (
            "a",
            "websocket",
            json!({"force": true, "from": "a"}),
            "validation_failed",
        ),
        (
            "c",
            "websocket",
            json!({"force": true, "from": "a"}),
            "role.exists",
        ),
    ] {
        let (status, res) = relocate(&state, node, role, body.clone()).await;
        assert_eq!(res["error"]["code"], code, "{node} {role} {body}: {res}");
        assert_ne!(status, StatusCode::ACCEPTED);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_keeps_the_role_on_the_source_until_the_target_has_it(app: Application) {
    let state = state(&app).await;
    node("a", &["gateway"]).await;
    node("b", &[]).await;
    let (status, res) = relocate(&state, "b", "gateway", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "node.role_relocate");
    assert_eq!(
        res["data"]["input"],
        json!({"role": "gateway", "from": "a"})
    );
    let op = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    // b is offline, so it never took the role: a still holds it, active.
    assert_eq!(op["status"], "failed");
    assert_eq!(
        db::get_role("a", "gateway").await.unwrap().unwrap().status,
        "active"
    );
    assert_eq!(
        db::get_role("b", "gateway").await.unwrap().unwrap().status,
        "failed"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn node_update_answers_operation_target_busy_when_locked_or_running(app: Application) {
    let state = state(&app).await;
    node("ipad", &[]).await;

    // 1. Node lock held -> 409 operation.target_busy.
    let held = state.node_locks.claim(&["ipad".into()]).unwrap();
    let (status, res) = patch(&state, "ipad", json!({"name": "ipad-2"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "operation.target_busy");
    drop(held);

    // 2. Running Operation on the node -> 409 operation.target_busy.
    let op = db::Operation {
        id: uuid::Uuid::new_v4(),
        node: "ipad".into(),
        kind: "node.converge".into(),
        input: json!({}),
        status: db::Status::Running,
        result: None,
        error: None,
        created_at: Utc::now(),
        finished_at: None,
    };
    db::insert_operation(&op).await.unwrap();
    let (status, res) = patch(&state, "ipad", json!({"name": "ipad-2"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "operation.target_busy");
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_refuses_conflicting_roles_and_public_route_targets(app: Application) {
    let state = state(&app).await;
    node("edge-src", &["ingress"]).await;
    node("gw", &["gateway"]).await;
    node("dev", &["app-dev"]).await;
    node("dbn", &["database"]).await;
    node("prod", &["app-prod"]).await;
    let now = Utc::now();
    db::caddy::record_adopted(
        "edge-src",
        &json!({
            "unit": "caddy.service", "caddyfile": "/etc/caddy/Caddyfile", "sha256": "ab",
            "backup": "20261207T100000Z", "backup_path": "/var/lib/orbit/b",
            "sites": [{"name": "s1", "hosts": ["a.example"], "upstreams": ["http://10.0.0.6:8095"],
                "text": "a.example {\n reverse_proxy http://10.0.0.6:8095\n}\n"}],
            "certificates": [],
        }),
        &json!({"storage": "/var/lib/caddy", "https_port": 443, "preamble": "", "sha256": "cd"}),
        now,
    )
    .await
    .unwrap();

    // Never move ingress to the Gateway node, app-dev, or database.
    for target in ["gw", "dev", "dbn"] {
        let (status, res) = relocate(&state, target, "ingress", json!({"force": true})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{target}: {res}");
        assert_eq!(
            res["error"]["code"], "node.role_conflict",
            "{target}: {res}"
        );
    }
    // Never move gateway to app-dev, app-prod, database, or ingress.
    for target in ["dev", "prod", "dbn", "edge-src"] {
        let (status, res) = relocate(&state, target, "gateway", json!({"force": true})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{target}: {res}");
        assert_eq!(
            res["error"]["code"], "node.role_conflict",
            "{target}: {res}"
        );
    }
    // Never move ingress to a node running a target of a public Route.
    db::routes::insert(
        &db::routes::NewRoute {
            domain: "shop.example".into(),
            publication: "public".into(),
            node: "prod".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://127.0.0.1:8080".into()),
        },
        now,
    )
    .await
    .unwrap();
    let (status, res) = relocate(&state, "prod", "ingress", json!({"force": true})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "validation_failed", "{res}");
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_allows_retrying_a_failed_target_role(app: Application) {
    let state = state(&app).await;
    node("a", &["websocket"]).await;
    node("b", &[]).await;
    db::set_role("b", "websocket", "failed", Utc::now())
        .await
        .unwrap();

    // Implicit source ignores the failed target and admits the retry.
    let (status, res) = relocate(&state, "b", "websocket", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(
        res["data"]["input"],
        json!({"role": "websocket", "from": "a"})
    );
    let op = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "failed");
    assert_eq!(
        db::get_role("b", "websocket")
            .await
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );
}

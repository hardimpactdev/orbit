use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::{
    api::tests::{TestState, call, call_raw, state},
    db,
    locks::{Key, ResourceKind},
};

const CLUSTERS: &str = "/api/v1/clusters";

const NODE_A: &str = "/api/v1/clusters/1/nodes/a";

async fn node(name: &str, lan_ip: Option<&str>) {
    db::insert_node(name, "10.0.0.5", &[], Utc::now())
        .await
        .unwrap();
    db::sql("UPDATE nodes SET lan_ip = ?2 WHERE name = ?1")
        .unwrap()
        .bind(name)
        .bind(lan_ip)
        .statement()
        .await
        .unwrap();
}

async fn create(s: &TestState, body: Value) -> Value {
    let (status, response) = call(s, Method::POST, CLUSTERS, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    response["data"].clone()
}

async fn refuse(
    s: &TestState,
    method: Method,
    path: &str,
    body: Option<Value>,
    expected: StatusCode,
    code: &str,
) {
    let (status, response) = call(s, method, path, body).await;
    assert_eq!(status, expected, "{path}: {response}");
    assert_eq!(response["error"]["code"], code, "{path}: {response}");
}

#[laravel::test(app = crate::app::testing)]
async fn cluster_crud_validates_and_preserves_a_partial_update(app: Application) {
    let s = state(&app).await;
    for body in [
        json!({}),
        json!({"name": ""}),
        json!({"name": "x".repeat(256)}),
        json!({"name": "lab", "tld": "a.b"}),
        json!({"name": "lab", "tld": "-x"}),
        json!({"name": "lab", "tld": "orbit"}),
        json!({"name": "lab", "tld": 3}),
        json!({"name": "lab", "old_orbit_upstream": "192.168.6.20:443"}),
        json!({"name": "lab", "tld": "test", "old_orbit_upstream": "http://user:password@x:443"}),
        json!({"name": "lab", "state": "active"}),
    ] {
        refuse(
            &s,
            Method::POST,
            CLUSTERS,
            Some(body),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        )
        .await;
    }
    let (status, _) = call_raw(
        &s,
        Method::POST,
        CLUSTERS,
        r#"{"name":"lab","name":"edge"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let lab = create(
        &s,
        json!({"name": " Lab ", "tld": " TEST ", "old_orbit_upstream": "192.168.6.20:443"}),
    )
    .await;
    assert_eq!(lab["name"], "Lab");
    assert_eq!(lab["state"], "inactive");
    assert_eq!(
        lab["old_orbit"],
        json!({"domain": "*.old.test", "upstream": "192.168.6.20:443"})
    );
    assert_eq!(lab["nodes"], json!([]));
    let edge = create(&s, json!({"name": "Edge", "tld": ""})).await;
    assert_eq!(edge["tld"], Value::Null);
    for body in [
        json!({"name": "Lab"}),
        json!({"name": "Other", "tld": "test"}),
    ] {
        refuse(
            &s,
            Method::POST,
            CLUSTERS,
            Some(body),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        )
        .await;
    }
    let path = "/api/v1/clusters/1";
    refuse(
        &s,
        Method::PATCH,
        path,
        Some(json!({})),
        StatusCode::UNPROCESSABLE_ENTITY,
        "cluster.update_required",
    )
    .await;
    refuse(
        &s,
        Method::PATCH,
        path,
        Some(json!({"tld": null})),
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
    )
    .await;
    refuse(
        &s,
        Method::PATCH,
        path,
        Some(json!({"name": "Edge"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
    )
    .await;

    let (status, renamed) = call(&s, Method::PATCH, path, Some(json!({"name": "Lab 2"}))).await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["data"]["old_orbit"], lab["old_orbit"]);
    let (status, unchanged) = call(&s, Method::PATCH, path, Some(json!({"name": "Lab 2"}))).await;
    assert_eq!(status, StatusCode::OK, "{unchanged}");
    assert_eq!(unchanged["meta"]["skipped"], "cluster.update_unchanged");
    assert_eq!(unchanged["data"], renamed["data"]);

    let (status, list) = call(&s, Method::GET, CLUSTERS, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["data"], json!([edge, renamed["data"]]));
    let (status, shown) = call(&s, Method::GET, path, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(shown, renamed);
    for missing in ["0", "bogus", "99"] {
        refuse(
            &s,
            Method::GET,
            &format!("{CLUSTERS}/{missing}"),
            None,
            StatusCode::NOT_FOUND,
            "not_found",
        )
        .await;
    }

    let (status, deleted) = call(&s, Method::DELETE, path, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleted, renamed);
    refuse(
        &s,
        Method::GET,
        path,
        None,
        StatusCode::NOT_FOUND,
        "not_found",
    )
    .await;
}

#[laravel::test(app = crate::app::testing)]
async fn cluster_membership_uses_node_and_cluster_claims_and_checks_both_records(app: Application) {
    let s = state(&app).await;
    let now = Utc::now();
    for name in ["a", "b"] {
        node(name, Some("192.168.6.20")).await;
    }
    create(&s, json!({"name": "Lab"})).await;
    create(&s, json!({"name": "Edge"})).await;
    let cluster_key = Key::new(ResourceKind::Cluster, "1");
    let node_key = Key::new(ResourceKind::Node, "a");
    for (key, code) in [
        (cluster_key, "cluster.router_busy"),
        (node_key, "node.busy"),
    ] {
        let _held = s.locks.try_claim([key]).unwrap();
        refuse(&s, Method::PUT, NODE_A, None, StatusCode::CONFLICT, code).await;
    }
    assert!(
        db::node_removal::claim("a", false, now)
            .await
            .unwrap()
            .is_none()
    );
    refuse(
        &s,
        Method::PUT,
        NODE_A,
        None,
        StatusCode::CONFLICT,
        "node.removing",
    )
    .await;
    db::node_removal::release("a").await.unwrap();

    let (status, added) = call(&s, Method::PUT, NODE_A, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(added["data"]["nodes"], json!(["a"]));
    assert_eq!(call(&s, Method::PUT, NODE_A, None).await, (status, added));
    assert_eq!(
        db::node_removal::refusal_for("a", true)
            .await
            .unwrap()
            .unwrap()
            .code,
        "node.has_cluster"
    );

    for (method, path, body, status, code) in [
        (
            Method::PUT,
            "/api/v1/clusters/1/nodes/b",
            None,
            StatusCode::CONFLICT,
            "cluster.lan_ip_conflict",
        ),
        (
            Method::PUT,
            "/api/v1/clusters/2/nodes/a",
            None,
            StatusCode::CONFLICT,
            "cluster.membership_conflict",
        ),
        (
            Method::PUT,
            "/api/v1/clusters/1/nodes/missing",
            None,
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            Method::DELETE,
            "/api/v1/clusters/1",
            None,
            StatusCode::CONFLICT,
            "cluster.not_empty",
        ),
        (
            Method::DELETE,
            NODE_A,
            Some(json!({"force": false})),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
        (
            Method::DELETE,
            "/api/v1/clusters/1/nodes/b",
            Some(json!({"force": true})),
            StatusCode::CONFLICT,
            "cluster.membership_missing",
        ),
    ] {
        refuse(&s, method, path, body, status, code).await;
    }
    db::sql("UPDATE clusters SET router = 'a', router_status = 'active' WHERE id = 1")
        .unwrap()
        .statement()
        .await
        .unwrap();
    refuse(
        &s,
        Method::DELETE,
        NODE_A,
        Some(json!({"force": true})),
        StatusCode::CONFLICT,
        "cluster.router_detach_forbidden",
    )
    .await;
    db::sql("UPDATE clusters SET router = NULL, router_status = NULL WHERE id = 1")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let (status, removed) = call(&s, Method::DELETE, NODE_A, Some(json!({"force": true}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(removed["data"]["nodes"], json!([]));
    assert!(
        db::node_removal::refusal_for("a", true)
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = crate::app::testing)]
async fn cluster_activation_guards_tlds_and_pending_or_active_private_routes(app: Application) {
    let s = state(&app).await;
    node("a", None).await;
    node("b", None).await;
    create(&s, json!({"name": "Lab", "tld": "test"})).await;
    create(&s, json!({"name": "Edge"})).await;
    refuse(
        &s,
        Method::POST,
        "/api/v1/clusters/1/activate",
        None,
        StatusCode::CONFLICT,
        "cluster.router_required",
    )
    .await;
    assert_eq!(call(&s, Method::PUT, NODE_A, None).await.0, StatusCode::OK);
    assert_eq!(
        call(
            &s,
            Method::PATCH,
            "/api/v1/clusters/1",
            Some(json!({"tld": null}))
        )
        .await
        .0,
        StatusCode::OK
    );

    for (node_name, publication, status) in [
        ("a", "public", "active"),
        ("b", "private", "pending"),
        ("a", "private", "active"),
    ] {
        db::sql(
            "INSERT INTO routes (node, domain, publication, status, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        )
        .unwrap()
        .bind(node_name)
        .bind(format!("{node_name}.{publication}.test"))
        .bind(publication)
        .bind(status)
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    }
    refuse(
        &s,
        Method::POST,
        "/api/v1/clusters/1/activate",
        None,
        StatusCode::CONFLICT,
        "route.router_required",
    )
    .await;
    db::sql("UPDATE routes SET status = 'failed' WHERE node = 'a' AND publication = 'private'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let activate = "/api/v1/clusters/1/activate";
    let (status, active) = call(&s, Method::POST, activate, None).await;
    assert_eq!(status, StatusCode::OK, "{active}");
    assert_eq!(active["data"]["state"], "active");
    let (_, skipped) = call(&s, Method::POST, activate, None).await;
    assert_eq!(skipped["meta"]["skipped"], "cluster.state_unchanged");
    assert_eq!(active["data"], skipped["data"]);

    refuse(
        &s,
        Method::PATCH,
        "/api/v1/clusters/1",
        Some(json!({"tld": "dev"})),
        StatusCode::CONFLICT,
        "cluster.router_required",
    )
    .await;
    refuse(
        &s,
        Method::PUT,
        "/api/v1/clusters/1/nodes/b",
        None,
        StatusCode::CONFLICT,
        "route.router_required",
    )
    .await;
    assert_eq!(active["data"]["nodes"], json!(["a"]));
    let deactivate = "/api/v1/clusters/1/deactivate";
    let (status, inactive) = call(&s, Method::POST, deactivate, None).await;
    assert_eq!(status, StatusCode::OK, "{inactive}");
    assert_eq!(inactive["data"]["state"], "inactive");
    let (_, skipped) = call(&s, Method::POST, deactivate, None).await;
    assert_eq!(skipped["meta"]["skipped"], "cluster.state_unchanged");
}

#[laravel::test(app = crate::app::testing)]
async fn lan_addresses_are_set_through_node_update_and_unique_within_a_cluster(app: Application) {
    let s = state(&app).await;
    for name in ["a", "b"] {
        node(name, None).await;
        let (status, reply) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/nodes/{name}"),
            Some(json!({"lan_ip": "192.168.6.20"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["data"]["lan_ip"], "192.168.6.20");
    }
    create(&s, json!({"name": "Lab"})).await;
    assert_eq!(call(&s, Method::PUT, NODE_A, None).await.0, StatusCode::OK);
    let b = "/api/v1/clusters/1/nodes/b";
    refuse(
        &s,
        Method::PUT,
        b,
        None,
        StatusCode::CONFLICT,
        "cluster.lan_ip_conflict",
    )
    .await;
    assert_eq!(
        call(
            &s,
            Method::PATCH,
            "/api/v1/nodes/b",
            Some(json!({"lan_ip": null}))
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(call(&s, Method::PUT, b, None).await.0, StatusCode::OK);
    refuse(
        &s,
        Method::PATCH,
        "/api/v1/nodes/b",
        Some(json!({"lan_ip": "192.168.6.20"})),
        StatusCode::CONFLICT,
        "cluster.lan_ip_conflict",
    )
    .await;
    refuse(
        &s,
        Method::PATCH,
        "/api/v1/nodes/b",
        Some(json!({"lan_ip": "192.168.6.20/24"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
    )
    .await;
}

use std::future::ready;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::{
    api::tests::{GatewayRequests, TestState, call, call_raw, state},
    db::{self, clusters},
    locks::{Key, ResourceKind},
    realtime::{self, ClusterChange},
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

async fn keyed(
    s: &TestState,
    method: Method,
    path: &str,
    key: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = s.app.request(method, path).header("idempotency-key", key);
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request.await;
    (
        response.status(),
        serde_json::from_str(&response.text()).unwrap(),
    )
}

#[laravel::test(app = crate::app::testing)]
async fn cluster_keyed_retries_replay_the_committed_response_after_deletion(app: Application) {
    let s = state(&app).await;
    let body = json!({"name": "Lab"});
    let one = keyed(&s, Method::POST, CLUSTERS, "create", Some(body.clone()));
    let two = keyed(&s, Method::POST, CLUSTERS, "create", Some(body.clone()));
    let (created, replay) = tokio::join!(one, two);
    assert_eq!(created.0, StatusCode::CREATED, "{created:?}");
    assert_eq!(created, replay);
    assert_eq!(clusters::list().await.unwrap().len(), 1);
    let (status, conflict) = keyed(
        &s,
        Method::POST,
        CLUSTERS,
        "create",
        Some(json!({"name": "Other"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["error"]["code"], "cluster.idempotency_conflict");

    let path = "/api/v1/clusters/1";
    let deleted = keyed(&s, Method::DELETE, path, "delete", None).await;
    assert_eq!(deleted.0, StatusCode::OK);
    assert_eq!(
        keyed(&s, Method::DELETE, path, "delete", None).await,
        deleted
    );
    assert_eq!(
        keyed(&s, Method::POST, CLUSTERS, "create", Some(body)).await,
        created
    );
    assert!(clusters::list().await.unwrap().is_empty());

    assert_eq!(
        keyed(&s, Method::POST, CLUSTERS, "invalid-first", Some(json!({})))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let next = keyed(
        &s,
        Method::POST,
        CLUSTERS,
        "invalid-first",
        Some(json!({"name": "New"})),
    )
    .await;
    assert_eq!(next.0, StatusCode::CREATED);
    assert_ne!(next.1["data"]["id"], deleted.1["data"]["id"]);
}

#[laravel::test(app = crate::app::testing)]
async fn cluster_events_publish_committed_snapshots_and_audit_records_targets(app: Application) {
    let s = state(&app).await;
    node("a", None).await;
    realtime::drain(&s, |_, _| ready(true)).await;

    let rolled_back: db::Result<()> = db::transaction(async |_| {
        let id = clusters::insert(
            &clusters::Fields {
                name: "rollback".into(),
                ..Default::default()
            },
            Utc::now(),
        )
        .await?;
        realtime::cluster_changed(&clusters::get(id).await?.unwrap(), ClusterChange::Created)
            .await?;
        assert_eq!(realtime::drain(&s, |_, _| ready(true)).await, 0);
        Err(laravel::Error::msg("test rollback"))
    })
    .await;
    assert!(rolled_back.is_err());
    assert_eq!(realtime::drain(&s, |_, _| ready(true)).await, 0);

    let created = create(
        &s,
        json!({"name": "Lab", "tld": "test", "old_orbit_upstream": "192.168.6.20:443"}),
    )
    .await;
    let (status, added) = call(&s, Method::PUT, NODE_A, None).await;
    assert_eq!(status, StatusCode::OK);
    call(&s, Method::PUT, NODE_A, None).await;
    let (status, removed) = call(&s, Method::DELETE, NODE_A, Some(json!({"force": true}))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&s, Method::DELETE, "/api/v1/clusters/1", None).await;
    assert_eq!(status, StatusCode::OK);

    let mut events = Vec::new();
    realtime::drain(&s, |subject, bytes| {
        if subject.starts_with("orbit.events.cluster.") {
            let event: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(event["id"], created["id"]);
            assert_eq!(
                subject,
                format!("orbit.events.{}", event["type"].as_str().unwrap())
            );
            events.push((
                event["type"].as_str().unwrap().to_owned(),
                event["data"].clone(),
            ));
        }
        ready(true)
    })
    .await;
    assert_eq!(
        events,
        [
            ("cluster.created".into(), created),
            ("cluster.updated".into(), added["data"].clone()),
            ("cluster.updated".into(), removed["data"].clone()),
            ("cluster.deleted".into(), json!({"id": 1, "name": "Lab"})),
        ],
    );

    let (status, activities) = call(
        &s,
        Method::GET,
        "/api/v1/activities?target_type=cluster&target_id=1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{activities}");
    let rows = activities["data"].as_array().unwrap();
    let row = |command: &str| rows.iter().find(|row| row["command"] == command).unwrap();
    assert_eq!(row("cluster:create")["status"], "succeeded");
    assert_eq!(row("cluster:node:add")["target_node"], "a");
    for (command, input) in [
        ("cluster:create", json!({"name": "Lab", "tld": "test"})),
        ("cluster:node:remove", json!({"force": true})),
    ] {
        let id = row(command)["id"].as_i64().unwrap();
        let (status, activity) =
            call(&s, Method::GET, &format!("/api/v1/activities/{id}"), None).await;
        assert_eq!(status, StatusCode::OK, "{activity}");
        assert_eq!(activity["data"]["properties"]["input"], input);
    }
    assert_eq!(row("cluster:destroy")["status"], "succeeded");
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn cluster_tools_dispatch_through_gateway_access_and_openapi(app: Application) {
    let s = state(&app).await;
    let unknown = laravel::testing::MakesHttpRequests::get(&app, CLUSTERS).await;
    assert_eq!(unknown.status(), StatusCode::FORBIDDEN);
    let spec: Value = serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
    let paths = spec["paths"].as_object().unwrap();
    let cluster_paths: Vec<_> = paths
        .iter()
        .filter(|(path, _)| path.starts_with(CLUSTERS))
        .collect();
    assert_eq!(
        cluster_paths
            .iter()
            .map(|(_, item)| item.as_object().unwrap().len())
            .sum::<usize>(),
        9
    );
    for endpoint in crate::api::idempotency::CLUSTER_ENDPOINTS {
        let operation = cluster_paths
            .iter()
            .find_map(|(path, item)| {
                (crate::api::tests::path_shape(path) == endpoint.path)
                    .then(|| &item[endpoint.method.to_lowercase()])
                    .filter(|op| op.is_object())
            })
            .unwrap();
        assert!(
            operation["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["$ref"] == "#/components/parameters/IdempotencyKey")
        );
        assert!(operation["responses"].get("202").is_none());
    }

    let response = s
        .app
        .post("/mcp")
        .header("idempotency-key", "from-mcp")
        .json(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "cluster-create", "arguments": {"name": "MCP Lab"}}
        }))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let reply: Value = serde_json::from_str(&response.text()).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let body: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["data"]["name"], "MCP Lab");
    let (status, replay) = keyed(
        &s,
        Method::POST,
        CLUSTERS,
        "from-mcp",
        Some(json!({"name": "MCP Lab"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(replay, body);
}

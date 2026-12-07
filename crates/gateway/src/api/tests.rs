//! Handler tests against an in-memory database. NATS is not running, so node contact
//! is only tested through the offline paths; the local run covers the agent paths.

use std::ops::Deref;
use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode};
use chrono::{TimeDelta, Utc};
use laravel::Application;
use laravel::config::Env;
use laravel::crypt::{Cipher, Encrypter};
use laravel::testing::MakesHttpRequests;
use serde_json::{Value, json};

use crate::{AppState, db};

/// The Gateway's state with the laravel application that serves it.
#[derive(Clone)]
pub(crate) struct TestState {
    pub app: Application,
    state: AppState,
}

impl Deref for TestState {
    type Target = AppState;

    fn deref(&self) -> &AppState {
        &self.state
    }
}

pub(crate) async fn state() -> TestState {
    state_with(|_| {}).await
}

/// A test state after `change` adjusts the Gateway's settings.
pub(crate) async fn state_with(change: impl FnOnce(&mut AppState)) -> TestState {
    // No server listens here; the client keeps retrying in the background.
    let nats = async_nats::ConnectOptions::new()
        .retry_on_initial_connect()
        .connect("nats://127.0.0.1:1")
        .await
        .unwrap();
    let mut state = AppState {
        db: Arc::new(Mutex::new(db::open(":memory:").unwrap())),
        nats,
        subject_prefix: orbit_proto::DEFAULT_SUBJECT_PREFIX.into(),
        token: "t".into(),
        started_at: Utc::now(),
        node_add_timeout: TimeDelta::seconds(600),
        domain_suffix: "orbit".into(),
    };
    change(&mut state);
    let env = Env::from_iter([("APP_KEY", Encrypter::generate_key(Cipher::Aes256Cbc))]);
    let app = crate::app::configure("127.0.0.1:8080", env)
        .with_services({
            let state = state.clone();
            move |services| {
                services.instance(state);
            }
        })
        .create();
    TestState { app, state }
}

pub(crate) async fn call(
    state: &TestState,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = state.app.request(method, uri).token("t");
    if let Some(body) = body {
        req = req.json(body);
    }
    let res = req.await;
    (
        res.status(),
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
    )
}

fn heartbeat(state: &AppState, node: &str) {
    db::record_heartbeat(&state.db.lock().unwrap(), node, "0.1.0", Utc::now()).unwrap();
}

/// Polls operation:show until the Operation leaves `running`.
async fn finished(state: &TestState, id: &str) -> Value {
    for _ in 0..100 {
        let (_, body) = call(
            state,
            Method::GET,
            &format!("/api/v1/operations/{id}"),
            None,
        )
        .await;
        if body["data"]["status"] != "running" {
            return body["data"].clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("operation {id} still running");
}

#[tokio::test]
async fn unknown_paths_and_methods_answer_with_the_envelope() {
    let state = state().await;
    let (status, body) = call(&state, Method::GET, "/api/v1/nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
    let (status, body) = call(&state, Method::PUT, "/api/v1/nodes", None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(body["error"]["code"], "method_not_allowed");
}

#[tokio::test]
async fn requires_token() {
    let state = state().await;
    let res = state.app.get("/api/v1/gateway/status").await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn gateway_status_counts_nodes() {
    let state = state().await;
    call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "a", "host": "h"})),
    )
    .await;
    call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "b", "host": "h"})),
    )
    .await;
    heartbeat(&state, "a");
    let (status, body) = call(&state, Method::GET, "/api/v1/gateway/status", None).await;
    assert_eq!(status, StatusCode::OK);
    let d = &body["data"];
    assert_eq!(d["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(d["database_ok"], true);
    assert_eq!(d["nats_connected"], false);
    assert!(d["uptime_secs"].is_number());
    assert_eq!(d["nodes"], json!({"total": 2, "online": 1}));
}

#[tokio::test]
async fn node_add_succeeds_on_first_heartbeat() {
    let state = state().await;
    let (status, body) = call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "local", "host": "127.0.0.1"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let op = &body["data"];
    assert_eq!(op["kind"], "node.add");
    assert_eq!(op["status"], "running");
    assert_eq!(op["poll_after_seconds"], 2);

    let (_, node) = call(&state, Method::GET, "/api/v1/nodes/local", None).await;
    assert_eq!(node["data"]["online"], false);
    assert_eq!(node["data"]["last_seen"], Value::Null);

    heartbeat(&state, "local");
    let done = finished(&state, op["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["poll_after_seconds"], Value::Null);
    assert_eq!(done["result"]["version"], "0.1.0");

    let (_, node) = call(&state, Method::GET, "/api/v1/nodes/local", None).await;
    assert_eq!(node["data"]["online"], true);
    assert_eq!(node["data"]["version"], "0.1.0");
}

#[tokio::test]
async fn node_add_fails_after_timeout() {
    let state = state_with(|s| s.node_add_timeout = TimeDelta::zero()).await;
    let (_, body) = call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "slow", "host": "h"})),
    )
    .await;
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");
    assert_eq!(done["error"], "no heartbeat from node slow within 0s");
}

#[tokio::test]
async fn node_add_validates_and_refuses_duplicates() {
    let state = state().await;
    let bad = [
        json!({"name": "a.b", "host": "h"}),
        json!({"name": "a", "host": ""}),
        json!({"name": "a", "host": "h", "roles": ["vpn"]}),
        json!({"host": "h"}),
    ];
    for body in bad {
        let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert_eq!(res["error"]["code"], "validation_failed");
    }
    let body = json!({"name": "a", "host": "h", "roles": ["database", "app-dev", "database"]});
    let (status, _) = call(&state, Method::POST, "/api/v1/nodes", Some(body.clone())).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "node.exists");

    let (_, roles) = call(&state, Method::GET, "/api/v1/nodes/a/roles", None).await;
    let names: Vec<_> = roles["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["role"].clone())
        .collect();
    assert_eq!(names, [json!("app-dev"), json!("database")]);
    assert_eq!(roles["data"][0]["status"], "pending");
}

#[tokio::test]
async fn node_list_pages_with_cursor() {
    let state = state().await;
    for name in ["c", "a", "b"] {
        call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({"name": name, "host": "h"})),
        )
        .await;
    }
    let (_, first) = call(&state, Method::GET, "/api/v1/nodes?limit=2", None).await;
    assert_eq!(first["data"].as_array().unwrap().len(), 2);
    assert_eq!(first["data"][0]["name"], "a");
    assert_eq!(first["data"][0]["online"], false);
    let cursor = first["meta"]["next_cursor"].as_str().unwrap();
    let (_, second) = call(
        &state,
        Method::GET,
        &format!("/api/v1/nodes?limit=2&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(second["data"][0]["name"], "c");
    assert_eq!(second["meta"]["next_cursor"], Value::Null);

    let (status, _) = call(&state, Method::GET, "/api/v1/nodes?cursor=zz", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, res) = call(&state, Method::GET, "/api/v1/nodes/nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(res["error"]["code"], "not_found");
}

#[tokio::test]
async fn heartbeat_from_unknown_node_is_ignored() {
    let state = state().await;
    heartbeat(&state, "ghost");
    let (_, list) = call(&state, Method::GET, "/api/v1/nodes", None).await;
    assert_eq!(list["data"], json!([]));
}

#[tokio::test]
async fn offline_node_remove_deletes_without_contact() {
    let state = state().await;
    call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "gone", "host": "h", "roles": ["database"]})),
    )
    .await;
    let (status, body) = call(&state, Method::DELETE, "/api/v1/nodes/gone", None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["data"]["kind"], "node.remove");
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["contacted"], false);
    let (status, _) = call(&state, Method::GET, "/api/v1/nodes/gone", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        db::list_roles(&state.db.lock().unwrap(), "gone")
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn role_add_on_offline_node_fails_and_marks_role_failed() {
    let state = state().await;
    call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "n", "host": "h"})),
    )
    .await;
    let (status, res) = call(
        &state,
        Method::POST,
        "/api/v1/nodes/n/roles",
        Some(json!({"role": "vpn"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");

    let (status, body) = call(
        &state,
        Method::POST,
        "/api/v1/nodes/n/roles",
        Some(json!({"role": "websocket"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["data"]["kind"], "node.role_add");
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");
    assert_eq!(done["error"], "role websocket: node n is offline");
    let (_, roles) = call(&state, Method::GET, "/api/v1/nodes/n/roles", None).await;
    assert_eq!(roles["data"][0]["status"], "failed");
}

#[tokio::test]
async fn role_add_and_remove_refuse_conflicts() {
    let state = state().await;
    call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "n", "host": "h"})),
    )
    .await;
    db::set_role(
        &state.db.lock().unwrap(),
        "n",
        "database",
        "active",
        Utc::now(),
    )
    .unwrap();
    let (status, res) = call(
        &state,
        Method::POST,
        "/api/v1/nodes/n/roles",
        Some(json!({"role": "database"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "role.exists");

    let (status, _) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n/roles/websocket",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The node is offline: removal fails and the role keeps its status.
    let (status, body) = call(
        &state,
        Method::DELETE,
        "/api/v1/nodes/n/roles/database",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["data"]["kind"], "node.role_remove");
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");
    let role = db::get_role(&state.db.lock().unwrap(), "n", "database")
        .unwrap()
        .unwrap();
    assert_eq!(role.status, "active");
}

#[tokio::test]
async fn debug_action_refuses_kinds_with_own_endpoint() {
    let state = state().await;
    call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "n", "host": "h"})),
    )
    .await;
    let (status, _) = call(
        &state,
        Method::POST,
        "/api/v1/nodes/n/actions",
        Some(json!({"kind": "node.remove"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    for kind in ["process.create", "process.logs"] {
        let (status, _) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/n/actions",
            Some(json!({"kind": kind, "params": {"environment": {"A": "secret"}}})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{kind}");
    }
}

#[tokio::test]
async fn operation_list_filters_and_pages() {
    let state = state().await;
    for name in ["a", "b", "c"] {
        call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({"name": name, "host": "h"})),
        )
        .await;
    }
    let (_, removed) = call(&state, Method::DELETE, "/api/v1/nodes/c", None).await;
    finished(&state, removed["data"]["id"].as_str().unwrap()).await;

    let (_, all) = call(&state, Method::GET, "/api/v1/operations", None).await;
    let kinds: Vec<_> = all["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["kind"].clone())
        .collect();
    assert_eq!(kinds, ["node.remove", "node.add", "node.add", "node.add"]);

    let (_, by_kind) = call(
        &state,
        Method::GET,
        "/api/v1/operations?kind=node.add&status=running",
        None,
    )
    .await;
    assert_eq!(by_kind["data"].as_array().unwrap().len(), 3);
    let (_, by_node) = call(&state, Method::GET, "/api/v1/operations?node=c", None).await;
    assert_eq!(by_node["data"].as_array().unwrap().len(), 2);

    let (_, p1) = call(&state, Method::GET, "/api/v1/operations?limit=3", None).await;
    let cursor = p1["meta"]["next_cursor"].as_str().unwrap();
    let (_, p2) = call(
        &state,
        Method::GET,
        &format!("/api/v1/operations?limit=3&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(p2["data"].as_array().unwrap().len(), 1);
    assert_eq!(p2["data"][0]["node"], "a");
    assert_eq!(p2["meta"]["next_cursor"], Value::Null);

    let (status, _) = call(&state, Method::GET, "/api/v1/operations?status=done", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = call(&state, Method::GET, "/api/v1/operations/not-a-uuid", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn restart_fails_interrupted_operations_and_resumes_node_add() {
    let state = state().await;
    call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"name": "n", "host": "h"})),
    )
    .await;
    let stale = db::Operation {
        id: uuid::Uuid::new_v4(),
        node: "n".into(),
        kind: "node.role_add".into(),
        input: json!({}),
        status: db::Status::Running,
        result: None,
        error: None,
        created_at: Utc::now(),
        finished_at: None,
    };
    db::insert_operation(&state.db.lock().unwrap(), &stale).unwrap();
    crate::operations::resume(&state).unwrap();
    let done = finished(&state, &stale.id.to_string()).await;
    assert_eq!(done["error"], "interrupted: the Gateway restarted");
    let (_, adds) = call(
        &state,
        Method::GET,
        "/api/v1/operations?kind=node.add",
        None,
    )
    .await;
    assert_eq!(adds["data"][0]["status"], "running");
}

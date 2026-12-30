//! Integration and unit tests for `Idempotency-Key` replay across Operation-starting endpoints,
//! conflicts, secret-bearing inputs, per-caller scoping, OpenAPI parity, and Hub restarts.

use std::sync::Arc;

use crate::api::tests::HubRequests;
use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use laravel::crypt::{Cipher, Encrypter};
use serde_json::{Value, json};

use super::idempotency::{
    ENDPOINTS, HEADER, normalize, request_fingerprints, select_idempotency_key,
};
use super::tests::{TestState, call, finished, state};
use crate::bus::fake::Agent;
use crate::db::{self, databases as ddb, idempotency as idb, websockets as wdb};

async fn keyed(
    s: &TestState,
    method: Method,
    uri: &str,
    key: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = s.app.request(method, uri).header("Idempotency-Key", key);
    if let Some(body) = body {
        req = req.json(body);
    }
    let res = req.await;
    (
        res.status(),
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
    )
}

async fn keyed_raw(
    s: &TestState,
    method: Method,
    uri: &str,
    key: &str,
    raw_body: &str,
) -> (StatusCode, Value) {
    let res = s
        .app
        .request(method, uri)
        .header("Idempotency-Key", key)
        .header("content-type", "application/json")
        .body(raw_body.to_owned())
        .await;
    (
        res.status(),
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
    )
}

use crate::api::tests::operation_count;

async fn setup_database_server() -> i64 {
    db::insert_node("db", "10.0.0.5", &["database".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("db", "database", "active", Utc::now())
        .await
        .unwrap();
    crate::presence::test_seen("db", "0.1.0", Utc::now())
        .await
        .unwrap();
    let server = ddb::upsert_server("pg", "pgsql", "db", "18", 5432, Utc::now())
        .await
        .unwrap()
        .unwrap();
    ddb::set_server_active(server, "10.0.0.5", None, Utc::now())
        .await
        .unwrap();
    server
}

async fn setup_websocket_runtime() {
    db::insert_node("ws", "10.0.0.7", &["websocket".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("ws", "websocket", "active", Utc::now())
        .await
        .unwrap();
    crate::presence::test_heartbeat("ws", Utc::now())
        .await
        .unwrap();
}

async fn setup_app_node(s: &TestState) {
    db::insert_node("dev", "10.0.0.9", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("dev", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    crate::presence::test_heartbeat("dev", Utc::now())
        .await
        .unwrap();
    let (status, res) = call(
        s,
        Method::POST,
        "/api/v1/projects",
        Some(json!({
            "slug": "shop",
            "type": "laravel-app",
            "repository_url": "https://github.com/acme/shop.git",
            "root": "public",
            "default_branch": "main",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
}

#[laravel::test(app = crate::app::testing)]
async fn database_create_replays_same_operation_and_refuses_changed_body(app: Application) {
    let s = state(&app).await;
    setup_database_server().await;

    let body = json!({"slug": "shop", "server": "pg"});
    let (status, first) = keyed(
        &s,
        Method::POST,
        "/api/v1/database-connections",
        "db-create-1",
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let op_id = first["data"]["id"].as_str().unwrap().to_owned();
    assert_eq!(first["data"]["kind"], "database.create");

    // Same key and semantically identical JSON (different key order and whitespace) replays the first Operation
    // instead of failing with database.slug_conflict.
    let (status, replay) = keyed_raw(
        &s,
        Method::POST,
        "/api/v1/database-connections",
        "db-create-1",
        r#"{ "server" : "pg" , "slug" : "shop" }"#,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(replay["data"]["id"], op_id);
    assert_eq!(operation_count().await, 1);

    // Same key with a changed body is refused with 409 operation.idempotency_conflict.
    let (status, conflict) = keyed(
        &s,
        Method::POST,
        "/api/v1/database-connections",
        "db-create-1",
        Some(json!({"slug": "other", "server": "pg"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["error"]["code"], "operation.idempotency_conflict");
    assert_eq!(operation_count().await, 1);
    assert!(ddb::get_database("other").await.unwrap().is_none());

    // Without a key, repeating the same slug still gets slug_conflict.
    finished(&s, &op_id).await;
    let (status, dup) = call(&s, Method::POST, "/api/v1/database-connections", Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{dup}");
    assert_eq!(dup["error"]["code"], "database.slug_conflict");
}

#[laravel::test(app = answering_agent)]
async fn websocket_app_create_replays_and_refuses_conflicts_and_cross_kind_reuse(app: Application) {
    let s = state(&app).await;
    setup_websocket_runtime().await;

    let (status, first) = keyed(
        &s,
        Method::POST,
        "/api/v1/websocket-apps",
        "ws-create-key",
        Some(json!({"name": "ws-replay"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let op_id = first["data"]["id"].as_str().unwrap().to_owned();
    let rev = first["data"]["input"]["revision"].as_i64().unwrap();

    // Replay returns the first Operation and does not advance the registry revision.
    let (status, replay) = keyed(
        &s,
        Method::POST,
        "/api/v1/websocket-apps",
        "ws-create-key",
        Some(json!({"name": "ws-replay"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(replay["data"]["id"], op_id);
    assert_eq!(wdb::version().await.unwrap().revision, rev);
    assert_eq!(operation_count().await, 1);

    // Same key with another body returns 409 operation.idempotency_conflict.
    let (status, conflict) = keyed(
        &s,
        Method::POST,
        "/api/v1/websocket-apps",
        "ws-create-key",
        Some(json!({"name": "ws-other"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["error"]["code"], "operation.idempotency_conflict");
    assert!(wdb::get("ws-other").await.unwrap().is_none());

    // Reusing the create key on destroy, rotate, or sync returns 409 websocket.idempotency_conflict and keeps the app.
    for (method, uri) in [
        (Method::DELETE, "/api/v1/websocket-apps/ws-replay"),
        (Method::POST, "/api/v1/websocket-apps/ws-replay/rotate"),
        (Method::POST, "/api/v1/websocket-sync"),
    ] {
        let (status, cross) = keyed(&s, method, uri, "ws-create-key", None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{uri}: {cross}");
        assert_eq!(cross["error"]["code"], "websocket.idempotency_conflict");
    }
    let done = finished(&s, &op_id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(wdb::get("ws-replay").await.unwrap().is_some());

    // Destroy with its own key replays even after the app row is gone, and refuses a different target app.
    let (status, destroyed) = keyed(
        &s,
        Method::DELETE,
        "/api/v1/websocket-apps/ws-replay",
        "ws-destroy-key",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{destroyed}");
    let destroy_op = destroyed["data"]["id"].as_str().unwrap().to_owned();
    let done = finished(&s, &destroy_op).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(wdb::get("ws-replay").await.unwrap().is_none());

    let (status, replay_destroy) = keyed(
        &s,
        Method::DELETE,
        "/api/v1/websocket-apps/ws-replay",
        "ws-destroy-key",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay_destroy}");
    assert_eq!(replay_destroy["data"]["id"], destroy_op);

    let (status, wrong_app) = keyed(
        &s,
        Method::DELETE,
        "/api/v1/websocket-apps/ws-another",
        "ws-destroy-key",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{wrong_app}");
    assert_eq!(wrong_app["error"]["code"], "operation.idempotency_conflict");
}

#[laravel::test(app = crate::app::testing)]
async fn instance_create_replays_same_operation_and_refuses_changed_body(app: Application) {
    let s = state(&app).await;
    setup_app_node(&s).await;

    let body = json!({"project": "shop", "node": "dev", "name": "main", "domain": "shop.orbit"});
    let (status, first) = keyed(
        &s,
        Method::POST,
        "/api/v1/instances",
        "inst-create-1",
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let op_id = first["data"]["id"].as_str().unwrap().to_owned();

    // Retry with same key and body returns the original Operation.
    let (status, replay) = keyed(
        &s,
        Method::POST,
        "/api/v1/instances",
        "inst-create-1",
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(replay["data"]["id"], op_id);
    assert_eq!(operation_count().await, 1);

    // Retry with same key and changed body is refused.
    let (status, conflict) = keyed(
        &s,
        Method::POST,
        "/api/v1/instances",
        "inst-create-1",
        Some(json!({"project": "shop", "node": "dev", "name": "main", "domain": "other.orbit"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["error"]["code"], "operation.idempotency_conflict");
    assert_eq!(operation_count().await, 1);
}

#[laravel::test(app = crate::app::testing)]
async fn route_create_replays_same_operation_and_refuses_changed_body(app: Application) {
    let s = state(&app).await;
    db::insert_node("web", "10.0.0.10", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("web", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    crate::presence::test_heartbeat("web", Utc::now())
        .await
        .unwrap();

    let body = json!({
        "domain": "api.orbit",
        "node": "web",
        "upstream": "http://127.0.0.1:8080",
    });
    let (status, first) = keyed(
        &s,
        Method::POST,
        "/api/v1/routes",
        "route-create-1",
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let op_id = first["data"]["id"].as_str().unwrap().to_owned();

    // Retry with same key returns the original Operation instead of route.domain_conflict.
    let (status, replay) = keyed(
        &s,
        Method::POST,
        "/api/v1/routes",
        "route-create-1",
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(replay["data"]["id"], op_id);
    assert_eq!(operation_count().await, 1);

    // Retry with same key and changed body is refused.
    let (status, conflict) = keyed(
        &s,
        Method::POST,
        "/api/v1/routes",
        "route-create-1",
        Some(json!({
            "domain": "other.orbit",
            "node": "web",
            "upstream": "http://127.0.0.1:8080",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["error"]["code"], "operation.idempotency_conflict");
    assert_eq!(operation_count().await, 1);
}

#[test]
fn replay_and_conflict_survive_a_hub_restart() {
    let dir = std::env::temp_dir().join(format!("orbit-hub-idem-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    let app_key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, params| {
        Ok(match kind {
            orbit_proto::action::WEBSOCKET_LISTENER => json!({
                "epoch": "e1",
                "revision": params["snapshot"]["revision"],
                "listener": {"bridge_address": "10.253.0.1"},
            }),
            _ => json!({}),
        })
    });

    let first = crate::app::testing_on(&path, &app_key, Arc::clone(&agent));
    let (db_op, ws_op, route_op) = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&first).await;
        let now = Utc::now();
        for (node, host, role) in [
            ("db", "10.0.0.5", "database"),
            ("ws", "10.0.0.7", "websocket"),
            ("web", "10.0.0.10", "app-dev"),
        ] {
            db::insert_node(node, host, &[role.into()], now)
                .await
                .unwrap();
            db::set_role(node, role, "active", now).await.unwrap();
            db::record_seal_key(node, &agent.seal_key(node))
                .await
                .unwrap();
            crate::presence::test_seen(node, "0.1.0", now)
                .await
                .unwrap();
        }
        let server = ddb::upsert_server("pg", "pgsql", "db", "18", 5432, now)
            .await
            .unwrap()
            .unwrap();
        ddb::root_password(server, "admin-secret").await.unwrap();
        ddb::set_server_active(server, "10.0.0.5", None, now)
            .await
            .unwrap();

        let (st, r1) = keyed(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            "restart-db",
            Some(json!({"slug": "shop", "server": "pg"})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{r1}");
        let db_id = r1["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&s, &db_id).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let (st, r2) = keyed(
            &s,
            Method::POST,
            "/api/v1/websocket-apps",
            "restart-ws",
            Some(json!({"name": "chat"})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{r2}");
        let ws_id = r2["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&s, &ws_id).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let (st, r3) = keyed(
            &s,
            Method::POST,
            "/api/v1/routes",
            "restart-route",
            Some(
                json!({"domain": "app.orbit", "node": "web", "upstream": "http://127.0.0.1:8080"}),
            ),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{r3}");
        let route_id = r3["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&s, &route_id).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        (db_id, ws_id, route_id)
    }));
    let runs_before = agent.runs().len();

    // Second Hub instance on the exact same SQLite file: simulates a full process restart.
    let second = crate::app::testing_on(&path, &app_key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let s = state(&second).await;

        let (st, r1) = keyed(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            "restart-db",
            Some(json!({"slug": "shop", "server": "pg"})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{r1}");
        assert_eq!(r1["data"]["id"], db_op);
        assert_eq!(r1["data"]["status"], "succeeded");

        let (st, r2) = keyed(
            &s,
            Method::POST,
            "/api/v1/websocket-apps",
            "restart-ws",
            Some(json!({"name": "chat"})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{r2}");
        assert_eq!(r2["data"]["id"], ws_op);
        assert_eq!(r2["data"]["status"], "succeeded");

        let (st, r3) = keyed(
            &s,
            Method::POST,
            "/api/v1/routes",
            "restart-route",
            Some(
                json!({"domain": "app.orbit", "node": "web", "upstream": "http://127.0.0.1:8080"}),
            ),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{r3}");
        assert_eq!(r3["data"]["id"], route_op);
        assert_eq!(r3["data"]["status"], "succeeded");

        // Changed body after restart is still refused with 409 operation.idempotency_conflict.
        let (st, conflict) = keyed(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            "restart-db",
            Some(json!({"slug": "other", "server": "pg"})),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{conflict}");
        assert_eq!(conflict["error"]["code"], "operation.idempotency_conflict");

        assert_eq!(operation_count().await, 3);
    }));
    assert_eq!(
        agent.runs().len(),
        runs_before,
        "replays must not dispatch new agent orders"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[laravel::test(app = crate::app::testing)]
async fn invalid_or_duplicate_header_is_refused_before_target_lookup(app: Application) {
    let s = state(&app).await;
    let long_key = "a".repeat(129);
    for bad in ["", "bad key", "bad/key", long_key.as_str()] {
        let (status, body) = keyed(
            &s,
            Method::DELETE,
            "/api/v1/database-servers/missing",
            bad,
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "key={bad:?}: {body}"
        );
        assert_eq!(body["error"]["code"], "validation.failed");
        assert_eq!(body["error"]["message"], "The request data is invalid.");
        assert!(body["error"]["details"]["Idempotency-Key"][0].is_string());
    }

    // Duplicate Idempotency-Key headers are refused.
    assert!(select_idempotency_key(["k1", "k2"].into_iter()).is_err());
    assert_eq!(
        select_idempotency_key(["valid.key_1:a-b"].into_iter()).unwrap(),
        Some("valid.key_1:a-b")
    );
}

/// A key that cannot be stored admits no Operation. Before, the Operation started, the failed
/// insert was only logged, and the retry started a second Operation.
#[laravel::test(app = crate::app::testing)]
async fn a_key_that_cannot_be_stored_admits_no_operation(app: Application) {
    let s = state(&app).await;
    setup_database_server().await;
    db::sql(
        "CREATE TRIGGER refuse_keys BEFORE INSERT ON operation_idempotency_keys
         BEGIN SELECT RAISE(ABORT, 'no space left'); END",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();

    let create = || {
        keyed(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            "db-create-unstored",
            Some(json!({"slug": "shop", "server": "pg"})),
        )
    };
    let (status, refused) = create().await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{refused}");
    assert_eq!(operation_count().await, 0);
    assert!(ddb::get_database("shop").await.unwrap().is_none());

    db::sql("DROP TRIGGER refuse_keys")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let (status, first) = create().await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let (status, replay) = create().await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(replay["data"]["id"], first["data"]["id"]);
    assert_eq!(operation_count().await, 1);
}

/// The key commits with its Operation. A Hub that stops right after the admission, before the
/// middleware sees the answer, still replays the Operation; a rolled-back admission leaves no key.
#[laravel::test(app = crate::app::testing)]
async fn an_operation_and_its_key_commit_in_one_transaction(app: Application) {
    let _s = state(&app).await;
    let pending = |key: &str| idb::Pending {
        caller: "10.0.0.2@1".into(),
        scope: "database.create",
        key: key.into(),
        fingerprint: Box::new(|_| Some("fingerprint".into())),
        secret_verifier: None,
    };
    let operation = || db::Operation {
        id: uuid::Uuid::new_v4(),
        node: "db".into(),
        kind: "database.create".into(),
        input: json!({}),
        status: db::Status::Running,
        result: None,
        error: None,
        error_code: None,
        created_at: Utc::now(),
        finished_at: None,
    };

    orbit_hub_core::testing::ensure_node("db").await;
    // The handler's future ends at the admission: nothing after it runs, as in a crash.
    let op = operation();
    let (stored, admitted) = idb::admitting(pending("crash-key"), db::insert_operation(&op)).await;
    stored.unwrap();
    assert_eq!(admitted, Some(op.id));
    let receipt = idb::find("10.0.0.2@1", "database.create", "crash-key")
        .await
        .unwrap()
        .expect("the key is stored with the Operation");
    assert_eq!(receipt.operation_id, op.id);
    assert_eq!(receipt.fingerprint, "fingerprint");

    let rolled_back = operation();
    let (failed, _) = idb::admitting(
        pending("rolled-back-key"),
        db::transaction(async |_| {
            db::insert_operation(&rolled_back).await?;
            Err::<(), _>(laravel::Error::msg("the admission failed"))
        }),
    )
    .await;
    assert!(failed.is_err());
    assert!(db::get_operation(rolled_back.id).await.unwrap().is_none());
    assert!(
        idb::find("10.0.0.2@1", "database.create", "rolled-back-key")
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = crate::app::testing)]
async fn failed_request_does_not_reserve_the_idempotency_key(app: Application) {
    let s = state(&app).await;
    setup_websocket_runtime().await;

    // Validation error (422) does not store the key.
    let (status, bad) = keyed(
        &s,
        Method::POST,
        "/api/v1/websocket-apps",
        "reusable-after-fail",
        Some(json!({"name": "Bad_Name"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");

    // Retrying with a valid body under the same key succeeds.
    let (status, ok) = keyed(
        &s,
        Method::POST,
        "/api/v1/websocket-apps",
        "reusable-after-fail",
        Some(json!({"name": "good-name"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{ok}");
}

#[laravel::test(app = crate::app::testing)]
async fn secret_inputs_stay_encrypted_at_rest_and_still_detect_changes(app: Application) {
    let s = state(&app).await;
    db::insert_node("dev", "10.0.0.9", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("dev", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    crate::presence::test_heartbeat("dev", Utc::now())
        .await
        .unwrap();
    let inst = orbit_hub_test_support::instance_on(
        "dev",
        "shop",
        "laravel-app",
        crate::db::instances::status::ACTIVE,
    )
    .await;

    let uri = format!("/api/v1/instances/{inst}/environment/API_SECRET");
    let (status, first) = keyed(
        &s,
        Method::PUT,
        &uri,
        "env-secret-key",
        Some(json!({"value": "super-secret-value-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let op_id = first["data"]["id"].as_str().unwrap().to_owned();

    // The raw SQLite row never contains the secret or an unencrypted verifier.
    let raw = db::sql(
        "SELECT fingerprint, secret_verifier FROM operation_idempotency_keys WHERE key = 'env-secret-key'",
    )
    .unwrap()
    .select_one()
    .await
    .unwrap()
    .unwrap();
    let fp: String = raw.try_get(0).unwrap();
    let raw_verifier: String = raw.try_get(1).unwrap();
    assert!(!fp.contains("super-secret-value-1"));
    assert!(!raw_verifier.contains("super-secret-value-1"));
    assert_ne!(
        raw_verifier.len(),
        64,
        "verifier must be encrypted, not raw sha256 hex"
    );

    // Replaying with the same secret value returns the same Operation.
    let (status, replay) = keyed(
        &s,
        Method::PUT,
        &uri,
        "env-secret-key",
        Some(json!({"value": "super-secret-value-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(replay["data"]["id"], op_id);

    // Replaying with a different secret value returns 409 operation.idempotency_conflict.
    let (status, conflict) = keyed(
        &s,
        Method::PUT,
        &uri,
        "env-secret-key",
        Some(json!({"value": "super-secret-value-2"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["error"]["code"], "operation.idempotency_conflict");
}

/// A retried `instance:exec` replays its Operation, also once it ended: the command runs once.
#[laravel::test(app = answering_agent)]
async fn instance_exec_replays_without_running_the_command_again(app: Application) {
    let s = state(&app).await;
    db::insert_node("dev", "10.0.0.9", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    crate::presence::test_seen("dev", "0.1.0", Utc::now())
        .await
        .unwrap();
    let active = crate::db::instances::status::ACTIVE;
    let task = orbit_hub_test_support::instance_on("dev", "shop", "laravel-app", active).await;
    db::sql("UPDATE instances SET name = 'task-1-fix' WHERE id = ?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
    crate::db::instances::restrict_guest(task, crate::db::instances::RestrictedGuestOwner::Task)
        .await
        .unwrap();

    let uri = format!("/api/v1/instances/{task}/exec");
    let secret = "synthetic-command-secret";
    let send = async |key: &str, command: &str| {
        keyed(
            &s,
            Method::POST,
            &uri,
            key,
            Some(json!({"command": command})),
        )
        .await
    };
    let (status, first) = send("exec-1", secret).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let id = first["data"]["id"].as_str().unwrap();
    finished(&s, id).await;
    let (status, replay) = send("exec-1", secret).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(replay["data"]["id"], id);
    assert_eq!(agent.runs().len(), 1, "the command ran again");

    let (status, conflict) = send("exec-1", "another command").await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["error"]["code"], "operation.idempotency_conflict");
    let stored: String = db::sql(
        "SELECT fingerprint || secret_verifier FROM operation_idempotency_keys WHERE key = 'exec-1'",
    )
    .unwrap()
    .scalar()
    .await
    .unwrap()
    .unwrap();
    assert!(!stored.contains(secret));

    // Each request is an activity, and none holds the command.
    let (_, activity) = call(
        &s,
        Method::GET,
        "/api/v1/activities?command=instance:exec",
        None,
    )
    .await;
    assert!(
        !activity["data"].as_array().unwrap().is_empty(),
        "{activity}"
    );
    assert!(!activity.to_string().contains(secret), "{activity}");

    // Another key is another run.
    let (_, second) = send("exec-2", secret).await;
    finished(&s, second["data"]["id"].as_str().unwrap()).await;
    assert_eq!(agent.runs().len(), 2);
}

#[laravel::test(app = crate::app::testing)]
async fn duplicate_top_level_json_keys_conflict_with_valid_replay(app: Application) {
    let s = state(&app).await;
    setup_websocket_runtime().await;

    let (status, first) = keyed(
        &s,
        Method::POST,
        "/api/v1/websocket-apps",
        "dup-key",
        Some(json!({"name": "chat"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");

    // A duplicate top-level key (plain and unicode-escaped) is refused before any replay or admission, with the key
    // stored or new: the handler never runs a body whose fingerprint and meaning can differ.
    for key in ["dup-key", "dup-fresh"] {
        for dup in [
            r#"{"name":"chat","name":"chat"}"#,
            r#"{"name":"chat","\u006eame":"chat"}"#,
            r#"{"name":"other","name":"chat"}"#,
        ] {
            let (status, res) =
                keyed_raw(&s, Method::POST, "/api/v1/websocket-apps", key, dup).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{key} {dup}: {res}"
            );
            assert_eq!(res["error"]["code"], "validation.failed");
        }
    }
    assert!(db::websockets::get("other").await.unwrap().is_none());
    let (status, replay) = keyed(
        &s,
        Method::POST,
        "/api/v1/websocket-apps",
        "dup-key",
        Some(json!({"name": "chat"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(replay["data"]["id"], first["data"]["id"]);
}

/// A test Hub whose fake agent answers every order and call.
fn answering_agent() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|_, _| Ok(json!({})));
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

#[laravel::test(app = answering_agent)]
async fn reads_take_no_key_and_writes_replay_or_conflict(app: Application) {
    let s = state(&app).await;
    setup_database_server().await;
    let key = s.bus.agent().unwrap().seal_key("db");
    db::record_seal_key("db", &key).await.unwrap();
    let id = ddb::insert_database(
        &ddb::NewDatabase {
            slug: "shop",
            driver: "pgsql",
            server_id: 1,
            database: "shop",
            locale: None,
            username: "shop",
            password: "pw",
            acl_rules: None,
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    ddb::set_database_status(id, "active", Utc::now())
        .await
        .unwrap();

    // A read starts no Operation, so its key is never stored: each read answers again.
    let before = operation_count().await;
    for uri in [
        "/api/v1/database-connections/shop/tables",
        "/api/v1/database-connections/shop/tables?include=columns",
    ] {
        let (st, read) = keyed(&s, Method::GET, uri, "tables-k", None).await;
        assert_eq!(st, StatusCode::OK, "{read}");
    }
    for sql in ["SELECT 1", "SELECT 2"] {
        let (st, read) = keyed(
            &s,
            Method::POST,
            "/api/v1/database-connections/shop/query",
            "q-key",
            Some(json!({"sql": sql})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{read}");
    }
    assert_eq!(operation_count().await, before);

    // A write under the same key starts a database.write Operation; the same write replays it, another write conflicts.
    let (st, write_op) = keyed(
        &s,
        Method::POST,
        "/api/v1/database-connections/shop/query",
        "q-key",
        Some(json!({"sql": "DELETE FROM items", "write": true})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{write_op}");
    assert_eq!(write_op["data"]["kind"], "database.write");
    let (st, replay) = keyed(
        &s,
        Method::POST,
        "/api/v1/database-connections/shop/query",
        "q-key",
        Some(json!({"sql": "DELETE FROM items", "write": true})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(replay["data"]["id"], write_op["data"]["id"]);
    let (st, conflict) = keyed(
        &s,
        Method::POST,
        "/api/v1/database-connections/shop/query",
        "q-key",
        Some(json!({"sql": "DELETE FROM other", "write": true})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["error"]["code"], "operation.idempotency_conflict");
}

#[laravel::test(app = crate::app::testing)]
async fn idempotency_keys_are_scoped_by_node_even_with_the_same_bearer_header(app: Application) {
    let s = state(&app).await;
    let now = Utc::now();
    for (name, ip) in [("alpha", "10.44.0.40"), ("beta", "10.44.0.41")] {
        db::access::insert_operator_node(name, ip, "linux", now)
            .await
            .unwrap();
        db::access::add_grant(name, super::tests::SERVING_NODE, now)
            .await
            .unwrap();
    }
    let mut ids = Vec::new();
    for (caller, ip, node, address, token) in [
        ("alpha", [10, 44, 0, 40], "a", "10.44.0.42", "ignored"),
        ("beta", [10, 44, 0, 41], "b", "10.44.0.43", "ignored"),
        ("alpha", [10, 44, 0, 40], "a", "10.44.0.42", "also-ignored"),
    ] {
        let response = s
            .app
            .post("/api/v1/nodes")
            .with_ip(ip)
            .token(token)
            .header("Idempotency-Key", "shared-key")
            .json(json!({"name": node, "host": "host", "wireguard_ip": address, "ssh_host_fingerprint": super::tests::FP}))
            .await;
        assert_eq!(
            response.status(),
            StatusCode::ACCEPTED,
            "{}",
            response.text()
        );
        let reply: Value = serde_json::from_str(&response.text()).unwrap();
        let id = uuid::Uuid::parse_str(reply["data"]["id"].as_str().unwrap()).unwrap();
        let identified = crate::access::wireguard_caller(std::net::Ipv4Addr::from(ip).into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(identified.node, caller);
        let stored = idb::find(&identified.idempotency_scope, "node.add", "shared-key")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.operation_id, id);
        ids.push(id);
    }
    assert_ne!(ids[0], ids[1]);
    assert_eq!(ids[0], ids[2]);

    // Reusing the address for another registration does not replay the former node's receipt.
    assert!(db::node_removal::delete("alpha", true).await.unwrap());
    let replaced_at = now + chrono::TimeDelta::seconds(1);
    db::access::insert_operator_node("alpha", "10.44.0.40", "linux", replaced_at)
        .await
        .unwrap();
    db::access::add_grant("alpha", super::tests::SERVING_NODE, replaced_at)
        .await
        .unwrap();
    let response = s
        .app
        .post("/api/v1/nodes")
        .with_ip([10, 44, 0, 40])
        .header("Idempotency-Key", "shared-key")
        .json(json!({"name": "new-node", "host": "host", "wireguard_ip": "10.44.0.44", "ssh_host_fingerprint": super::tests::FP}))
        .await;
    assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "{}",
        response.text()
    );
    let reply: Value = serde_json::from_str(&response.text()).unwrap();
    assert_ne!(reply["data"]["id"], json!(ids[0]));
}

/// A node that moves to another address is the same caller: it keeps its grant, its role and its receipts. Whoever has the
/// address next is another one and gets none of them.
#[laravel::test(app = crate::app::testing)]
async fn a_new_address_keeps_the_caller_and_gives_the_next_node_there_nothing(app: Application) {
    let s = state(&app).await;
    let now = Utc::now();
    db::access::insert_operator_node("laptop", "10.44.0.40", "macos", now)
        .await
        .unwrap();
    db::access::add_grant("laptop", super::tests::SERVING_NODE, now)
        .await
        .unwrap();
    db::set_role("laptop", "app-dev", "active", now)
        .await
        .unwrap();
    let caller = async |ip: [u8; 4]| {
        crate::access::wireguard_caller(std::net::Ipv4Addr::from(ip).into())
            .await
            .unwrap()
    };
    let add = async |ip: [u8; 4], node: &str, address: &str| {
        let response = s
            .app
            .post("/api/v1/nodes")
            .with_ip(ip)
            .header("Idempotency-Key", "one-key")
            .json(json!({"name": node, "host": "host", "wireguard_ip": address, "ssh_host_fingerprint": super::tests::FP}))
            .await;
        let reply: Value = serde_json::from_str(&response.text()).unwrap();
        (response.status(), reply)
    };
    let (old, new) = ([10, 44, 0, 40], [10, 44, 0, 50]);
    let before = caller(old).await.unwrap();
    assert_eq!(before.idempotency_scope, before.node_id.to_string());
    let (status, started) = add(old, "a", "10.44.0.42").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");

    let (status, moved) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/laptop",
        Some(json!({"wireguard_ip": "10.44.0.50"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["data"]["wireguard_ip"], "10.44.0.50");
    assert_eq!(moved["data"]["id"], before.node_id.to_string());
    assert_eq!(caller(old).await, None, "nobody is at the address it left");
    let after = caller(new).await.unwrap();
    assert_eq!(
        (after.node_id, &after.idempotency_scope, &after.node),
        (before.node_id, &before.idempotency_scope, &before.node)
    );
    assert_ne!(
        after.generation, before.generation,
        "a ticket for the old address counts no more"
    );
    assert_eq!(db::list_roles("laptop").await.unwrap().len(), 1);
    let (status, replayed) = add(new, "a", "10.44.0.42").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replayed}");
    assert_eq!(replayed["data"]["id"], started["data"]["id"]);

    // Another node gets the old address, and then even the old name.
    db::access::insert_operator_node("stranger", "10.44.0.40", "macos", now)
        .await
        .unwrap();
    let stranger = caller(old).await.unwrap();
    assert_ne!(stranger.node_id, before.node_id);
    let (status, refused) = add(old, "a", "10.44.0.42").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert!(!db::access::holds_any_grant(stranger.node_id).await.unwrap());
    assert!(
        idb::find(&stranger.idempotency_scope, "node.add", "one-key")
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
fn openapi_and_middleware_cover_every_operation_starting_endpoint() {
    let spec: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/openapi.json"
        ))
        .expect("read docs/openapi.json"),
    )
    .expect("valid openapi JSON");

    // The reusable Idempotency-Key header parameter exists.
    let param = &spec["components"]["parameters"]["IdempotencyKey"];
    assert_eq!(param["name"].as_str(), Some("Idempotency-Key"));
    assert_eq!(param["in"].as_str(), Some("header"));

    // These routes can return 202 without starting an Operation. Cancellation signals an existing runner.
    let excluded = [
        ("POST", "/mcp"),
        ("POST", "/api/v1/github/webhook"),
        ("POST", "/api/v1/pull-requests/refresh"),
        ("GET", "/api/v1/conn/environments/{}/session"),
        ("POST", "/api/v1/operations/{}/cancel"),
    ];

    let mut openapi_endpoints = Vec::new();
    for (path, item) in spec["paths"].as_object().unwrap() {
        let norm = normalize(path);
        for (method, op) in item.as_object().unwrap() {
            let method_upper = method.to_uppercase();
            if !matches!(
                method_upper.as_str(),
                "GET" | "POST" | "PUT" | "PATCH" | "DELETE"
            ) {
                continue;
            }
            if op["responses"].get("202").is_none() {
                continue;
            }
            if excluded
                .iter()
                .any(|(m, p)| *m == method_upper && *p == norm)
            {
                continue;
            }
            let has_header = op["parameters"].as_array().is_some_and(|params| {
                params.iter().any(|p| {
                    p["$ref"].as_str() == Some("#/components/parameters/IdempotencyKey")
                        || p["name"]
                            .as_str()
                            .is_some_and(|n| n.eq_ignore_ascii_case(HEADER))
                })
            });
            assert!(
                has_header,
                "docs/openapi.json is missing Idempotency-Key on {method_upper} {path}"
            );
            openapi_endpoints.push((method_upper, norm.clone()));
        }
    }

    for (method, path) in &openapi_endpoints {
        assert!(
            ENDPOINTS
                .iter()
                .chain(super::idempotency::CLUSTER_ENDPOINTS)
                .any(|e| e.method == method && e.path == path),
            "api::idempotency::ENDPOINTS is missing {method} {path}"
        );
    }
    // A stored-digest upload starts no Operation: it is a row only so its body streams past the buffered path.
    for e in ENDPOINTS
        .iter()
        .filter(|e| e.scope != super::idempotency::Scope::StoredDigest)
    {
        assert!(
            openapi_endpoints
                .iter()
                .any(|(m, p)| m == e.method && p == e.path),
            "api::idempotency::ENDPOINTS has {0} {1} which is not a 202 Operation endpoint in docs/openapi.json",
            e.method,
            e.path
        );
    }
}

#[laravel::test(app = crate::app::testing)]
async fn apt_repository_add_keeps_password_out_of_plain_fingerprint_and_detects_changes(
    app: Application,
) {
    let s = state(&app).await;
    db::insert_node("dev", "10.0.0.9", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("dev", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    crate::presence::test_heartbeat("dev", Utc::now())
        .await
        .unwrap();

    let repo_body = |password: &str| {
        json!({
            "node": "dev",
            "name": "private-pkg",
            "definition": {
                "uris": ["https://packages.example.test/apt"],
                "suites": ["noble"],
                "components": ["main"],
                "signing_key": {
                    "url": "https://packages.example.test/gpg.asc",
                    "fingerprint": "0123456789ABCDEF0123456789ABCDEF01234567"
                },
                "auth": {
                    "login": "apt-reader",
                    "password": password
                }
            }
        })
    };

    let body1 = repo_body("repo-secret-pass-one");
    let body2 = repo_body("repo-secret-pass-two");
    let body_no_auth = {
        let mut v = body1.clone();
        v["definition"].as_object_mut().unwrap().remove("auth");
        v
    };

    // Unit check: the plain fingerprint is independent of definition.auth (holds no password-derived hash),
    // while the encrypted verifier differs whenever the password changes.
    let ep = ENDPOINTS
        .iter()
        .find(|e| e.method == "POST" && e.path == "/api/v1/apt-repositories")
        .expect("apt-repositories endpoint registered");
    let target = std::collections::BTreeMap::new();
    let (fp1, v1) = request_fingerprints(ep, &target, &[], b"{}", Some(&body1));
    let (fp2, v2) = request_fingerprints(ep, &target, &[], b"{}", Some(&body2));
    let (fp_no_auth, _) = request_fingerprints(ep, &target, &[], b"{}", Some(&body_no_auth));
    assert_eq!(fp1, fp2, "plain fingerprint must not depend on password");
    assert_eq!(
        fp1, fp_no_auth,
        "plain fingerprint must match the auth-stripped payload"
    );
    assert!(v1.is_some(), "secret_verifier must be computed");
    assert_ne!(
        v1, v2,
        "secret_verifier must distinguish different passwords"
    );

    // End-to-end HTTP check: admit with Idempotency-Key, inspect raw SQLite row, replay, and conflict.
    let (status, first) = keyed(
        &s,
        Method::POST,
        "/api/v1/apt-repositories",
        "apt-repo-key-1",
        Some(body1.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let op_id = first["data"]["id"].as_str().unwrap().to_owned();

    let raw = db::sql(
        "SELECT fingerprint, secret_verifier FROM operation_idempotency_keys WHERE key = 'apt-repo-key-1'",
    )
    .unwrap()
    .select_one()
    .await
    .unwrap()
    .unwrap();
    let stored_fp: String = raw.try_get(0).unwrap();
    let stored_verifier: Option<String> = raw.try_get(1).unwrap();
    assert_eq!(
        stored_fp, fp_no_auth,
        "stored plain fingerprint must not hash definition.auth"
    );
    let raw_verifier = stored_verifier.expect("encrypted verifier must be stored");
    assert!(!raw_verifier.contains("repo-secret-pass-one"));
    assert_ne!(
        raw_verifier.len(),
        64,
        "secret_verifier must be encrypted at rest, not raw sha256 hex"
    );

    // Exact replay with same password returns the original Operation.
    let (status, replay) = keyed(
        &s,
        Method::POST,
        "/api/v1/apt-repositories",
        "apt-repo-key-1",
        Some(body1),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(replay["data"]["id"], op_id);

    // Same key with a changed password is refused via the encrypted verifier.
    let (status, conflict) = keyed(
        &s,
        Method::POST,
        "/api/v1/apt-repositories",
        "apt-repo-key-1",
        Some(body2),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["error"]["code"], "operation.idempotency_conflict");
}

#[test]
fn process_commands_and_health_check_stay_out_of_plain_fingerprint() {
    let target = std::collections::BTreeMap::new();
    for (method, path) in [
        ("POST", "/api/v1/processes"),
        ("PATCH", "/api/v1/processes/{}"),
    ] {
        let ep = ENDPOINTS
            .iter()
            .find(|e| e.method == method && e.path == path)
            .unwrap_or_else(|| panic!("missing endpoint {method} {path}"));
        let b1 = json!({
            "name": "worker",
            "command": ["/usr/bin/app", "--token=secret-a"],
            "environment": {"API_KEY": "k1"},
            "health_check": {"command": ["curl", "-H", "Authorization: Bearer tok-a"], "timeout_seconds": 5}
        });
        let b2 = json!({
            "name": "worker",
            "command": ["/usr/bin/app", "--token=secret-b"],
            "environment": {"API_KEY": "k2"},
            "health_check": {"command": ["curl", "-H", "Authorization: Bearer tok-b"], "timeout_seconds": 5}
        });
        let (fp1, v1) = request_fingerprints(ep, &target, &[], b"{}", Some(&b1));
        let (fp2, v2) = request_fingerprints(ep, &target, &[], b"{}", Some(&b2));
        assert_eq!(
            fp1, fp2,
            "{method} {path}: plain fingerprint must not hash command, environment, or health_check.command"
        );
        assert!(v1.is_some());
        assert_ne!(
            v1, v2,
            "{method} {path}: secret verifier must detect changes in command, environment, or health_check.command"
        );
    }
}

/// Walks every endpoint in `ENDPOINTS` against its request schema in `docs/openapi.json` and checks that
/// every secret-looking field (by name, `writeOnly`, `format: password`, or description) is registered in
/// `secret_inputs`, and that every registered `secret_inputs` path corresponds to a real schema field.
#[test]
fn openapi_secret_fields_are_registered_in_idempotency_endpoints() {
    let spec: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/openapi.json"
        ))
        .expect("read docs/openapi.json"),
    )
    .expect("valid openapi JSON");

    fn resolve<'a>(spec: &'a Value, node: &'a Value) -> &'a Value {
        let mut cur = node;
        let mut depth = 0;
        while let Some(r) = cur.get("$ref").and_then(Value::as_str) {
            depth += 1;
            assert!(depth < 32, "cyclic $ref {r}");
            let mut target = spec;
            for part in r.trim_start_matches("#/").split('/') {
                target = &target[part];
            }
            cur = target;
        }
        cur
    }

    #[derive(Debug)]
    struct FieldInfo {
        path: String,
        write_only: bool,
        format: Option<String>,
        description: String,
    }

    fn collect_fields(spec: &Value, schema: &Value, prefix: &str, out: &mut Vec<FieldInfo>) {
        let schema = resolve(spec, schema);
        for combinator in ["oneOf", "anyOf", "allOf"] {
            if let Some(subs) = schema.get(combinator).and_then(Value::as_array) {
                for sub in subs {
                    collect_fields(spec, sub, prefix, out);
                }
            }
        }
        if let Some(props) = schema.get("properties").and_then(Value::as_object) {
            for (name, raw_sub) in props {
                let sub = resolve(spec, raw_sub);
                let path = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}.{name}")
                };
                out.push(FieldInfo {
                    path: path.clone(),
                    write_only: sub.get("writeOnly").and_then(Value::as_bool) == Some(true),
                    format: sub.get("format").and_then(Value::as_str).map(str::to_owned),
                    description: sub
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                });
                collect_fields(spec, sub, &path, out);
            }
        }
        if let Some(items) = schema.get("items") {
            collect_fields(spec, items, prefix, out);
        }
    }

    // Explicitly audited non-secret fields whose names contain `key` or similar terms.
    let non_secret_allowlist: &[(&str, &str, &str)] = &[
        // Key file name in Hub's key folder (never a raw private key).
        ("POST", "/api/v1/nodes", "ssh_key"),
        // Public GPG signing key URL and fingerprint.
        ("POST", "/api/v1/apt-repositories", "definition.signing_key"),
        (
            "POST",
            "/api/v1/apt-repositories",
            "definition.signing_key.url",
        ),
        (
            "POST",
            "/api/v1/apt-repositories",
            "definition.signing_key.fingerprint",
        ),
        // Boolean flag (`true`) closing a Valkey server's passwordless default user; carries no secret.
        ("PATCH", "/api/v1/database-servers/{}", "require_password"),
    ];

    fn looks_secret(method: &str, endpoint_path: &str, f: &FieldInfo) -> bool {
        if f.write_only || f.format.as_deref() == Some("password") {
            return true;
        }
        let desc = f.description.to_ascii_lowercase();
        if desc.contains("write-only")
            || desc.contains("store encrypted")
            || desc.contains("stored encrypted")
            || desc.contains("stored as secret")
            || desc.contains("secret value")
            || desc.contains("redacted in read")
        {
            return true;
        }
        let leaf = f
            .path
            .rsplit('.')
            .next()
            .unwrap_or(&f.path)
            .to_ascii_lowercase();
        let exact_names = [
            "password",
            "passwd",
            "secret",
            "token",
            "auth",
            "credential",
            "credentials",
            "private_key",
            "passphrase",
            "api_key",
            "access_key",
            "webhook_secret",
            "signing_secret",
            "environment",
            "env",
            "command",
            "commands",
            "script",
            "sql",
            "steps",
            "pem",
        ];
        if exact_names.contains(&leaf.as_str()) {
            return true;
        }
        let substrings = [
            "password",
            "passwd",
            "secret",
            "token",
            "credential",
            "private_key",
            "passphrase",
            "_key",
            "_steps",
        ];
        if substrings.iter().any(|s| leaf.contains(s)) {
            return true;
        }
        // Environment single-key write (`PUT /api/v1/instances/{}/environment/{}`).
        if method == "PUT" && endpoint_path.contains("/environment/") && leaf == "value" {
            return true;
        }
        false
    }

    fn covered(secret_inputs: &[&str], field_path: &str) -> bool {
        secret_inputs.iter().any(|s| {
            field_path == *s
                || field_path
                    .strip_prefix(s)
                    .is_some_and(|rest| rest.starts_with('.'))
        })
    }

    let paths = spec["paths"].as_object().unwrap();
    for ep in ENDPOINTS {
        let mut fields = Vec::new();
        for (raw_path, item) in paths {
            if normalize(raw_path) != ep.path {
                continue;
            }
            let Some(op) = item.get(ep.method.to_ascii_lowercase()) else {
                continue;
            };
            let Some(rb) = op.get("requestBody") else {
                continue;
            };
            let rb = resolve(&spec, rb);
            if let Some(schema) = rb
                .get("content")
                .and_then(|c| c.get("application/json"))
                .and_then(|m| m.get("schema"))
            {
                collect_fields(&spec, schema, "", &mut fields);
            }
        }

        // Every secret-looking field in the schema must be covered by `secret_inputs`.
        for f in &fields {
            if non_secret_allowlist
                .iter()
                .any(|(m, p, path)| *m == ep.method && *p == ep.path && *path == f.path)
            {
                continue;
            }
            if looks_secret(ep.method, ep.path, f) {
                assert!(
                    covered(ep.secret_inputs, &f.path),
                    "{} {}: secret-looking field `{}` is not registered in idempotency::ENDPOINTS secret_inputs ({:?})",
                    ep.method,
                    ep.path,
                    f.path,
                    ep.secret_inputs
                );
            }
        }

        // Every registered `secret_inputs` path must match a top-level (or nested) field in the schema.
        for secret in ep.secret_inputs {
            let root = secret.split('.').next().unwrap();
            assert!(
                fields.iter().any(|f| f.path == *secret || f.path == root),
                "{} {}: registered secret_inputs path `{}` does not match any field in docs/openapi.json",
                ep.method,
                ep.path,
                secret
            );
        }
    }
}

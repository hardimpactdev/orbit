//! Create, retry, repair and destroy of Instance-owned databases against a scripted agent: what the Gateway records
//! and which ownership it lets the node assume.

use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{Method, StatusCode};
use laravel::Application;
use serde_json::{Value, json};

use super::{action, ddb};
use crate::api::tests::{TestState, call, finished, state};

/// Answers by database name: `taken` is someone else's (`database.name_conflict`), `broken` fails after the name
/// check, `unrepairable` fails every repair, `flaky` fails its first run. Everything else succeeds.
static FLAKY_FAILED: AtomicBool = AtomicBool::new(false);

fn answer(kind: &str, params: &Value) -> Result<Value, String> {
    if kind == action::DATABASE_CREATE {
        match params["database"].as_str() {
            Some("taken") => {
                return Err(
                    "database.name_conflict: the server already holds a login or database named taken".into(),
                );
            }
            Some("broken") => {
                return Err("database.query_failed: the database statement failed".into());
            }
            // The first run fails; every later one succeeds.
            Some("flaky") if !FLAKY_FAILED.swap(true, Ordering::SeqCst) => {
                return Err("database.owner_login_failed: owner identity query failed".into());
            }
            // Its first create makes the owner; a repair adopts it and fails.
            Some("unrepairable") if params["adopt_owner"] == true => {
                return Err("database.query_failed: failed to create database".into());
            }
            _ => {}
        }
    }
    Ok(json!({}))
}

fn scripted_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(answer);
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

async fn pg_with_instance(s: &TestState) -> i64 {
    let agent = s.bus.agent().unwrap().clone();
    super::tests::active_agent_pg_server(&agent).await;
    crate::api::instances::tests::instance_on("db", "shop", "laravel-app", "active").await
}

async fn create(s: &TestState, body: Value) -> Value {
    let (status, res) = call(s, Method::POST, "/api/v1/database-connections", Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(s, res["data"]["id"].as_str().unwrap()).await
}

async fn destroy(s: &TestState, slug: &str) -> Value {
    let (status, res) = call(
        s,
        Method::DELETE,
        &format!("/api/v1/database-connections/{slug}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(s, res["data"]["id"].as_str().unwrap()).await
}

fn last(s: &TestState, kind: &str) -> Value {
    let agent = s.bus.agent().unwrap().clone();
    agent
        .runs()
        .into_iter()
        .rfind(|r| r.kind == kind)
        .unwrap()
        .params
}

/// A foreign name gives the reserved record back, and an Instance-owned record whose create did not adopt its owner
/// never lets destroy take an untagged owner as Orbit's.
#[laravel::test(app = scripted_app)]
async fn instance_owned_failed_create_never_adopts_a_foreign_owner(app: Application) {
    let s = state(&app).await;
    let inst = pg_with_instance(&s).await;

    // The server already holds `taken` (or its owner) and Orbit did not make it: the create fails and keeps nothing.
    let done = create(
        &s,
        json!({"slug": "taken", "server": "pg", "instance_id": inst}),
    )
    .await;
    assert_eq!(done["status"], "failed", "{done}");
    assert!(
        ddb::get_database("taken").await.unwrap().is_none(),
        "a refused foreign name leaves no record"
    );

    // A create that fails after the name check keeps its record; destroying it adopts nothing.
    let done = create(
        &s,
        json!({"slug": "broken", "server": "pg", "instance_id": inst}),
    )
    .await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(
        ddb::get_database("broken").await.unwrap().unwrap().status,
        "failed"
    );
    let done = destroy(&s, "broken").await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let params = last(&s, action::DATABASE_DESTROY);
    assert_eq!(params["adopt_owner"], false, "{params}");
    assert_eq!(params["strict"], false, "{params}");

    // A shared owner stays adopted for the record that adopted it, even after the first record is gone.
    for slug in ["shop-main", "shop-billing"] {
        let done = create(
            &s,
            json!({"slug": slug, "server": "pg", "instance_id": inst}),
        )
        .await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }
    assert_eq!(last(&s, action::DATABASE_CREATE)["adopt_owner"], true);
    let done = destroy(&s, "shop-main").await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let params = last(&s, action::DATABASE_DESTROY);
    assert_eq!(
        (params["adopt_owner"].clone(), params["drop_owner"].clone()),
        (json!(true), json!(false))
    );
    let done = destroy(&s, "shop-billing").await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let params = last(&s, action::DATABASE_DESTROY);
    assert_eq!(
        (params["adopt_owner"].clone(), params["drop_owner"].clone()),
        (json!(true), json!(true))
    );
}

/// Only an active database of the Instance lends its owner: a failed one may hold a login Orbit did not make, so a
/// second create never adopts it or overwrites its password.
#[laravel::test(app = scripted_app)]
async fn a_failed_instance_database_never_lends_its_owner(app: Application) {
    let s = state(&app).await;
    let inst = pg_with_instance(&s).await;
    let done = create(
        &s,
        json!({"slug": "broken", "server": "pg", "instance_id": inst}),
    )
    .await;
    assert_eq!(done["status"], "failed", "{done}");
    let failed = ddb::get_database("broken").await.unwrap().unwrap();
    let creates = |s: &TestState| {
        let agent = s.bus.agent().unwrap().clone();
        agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::DATABASE_CREATE)
            .count()
    };
    let before = creates(&s);

    // The failed record still holds the owner name, so the next create refuses instead of taking the login over.
    let (status, res) = call(
        &s,
        Method::POST,
        "/api/v1/database-connections",
        Some(json!({"slug": "shop-next", "server": "pg", "instance_id": inst})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "database.name_conflict");
    assert_eq!(creates(&s), before, "no create reaches the node");
    assert!(ddb::get_database("shop-next").await.unwrap().is_none());
    assert_eq!(
        ddb::get_database("broken")
            .await
            .unwrap()
            .unwrap()
            .password
            .as_str(),
        failed.password.as_str()
    );

    // Once the failed record is gone, the Instance gets a fresh owner of its own.
    assert_eq!(destroy(&s, "broken").await["status"], "succeeded");
    let done = create(
        &s,
        json!({"slug": "shop-next", "server": "pg", "instance_id": inst}),
    )
    .await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(last(&s, action::DATABASE_CREATE)["adopt_owner"], false);
    let fresh = ddb::get_database("shop-next").await.unwrap().unwrap();
    assert_ne!(fresh.password.as_str(), failed.password.as_str());
}

/// A repair that fails reports the failure on its Operation and leaves the database active and leasable.
#[laravel::test(app = scripted_app)]
async fn a_failed_pool_repair_keeps_the_database_active(app: Application) {
    let s = state(&app).await;
    let inst = pg_with_instance(&s).await;
    let body =
        json!({"slug": "unrepairable", "server": "pg", "instance_id": inst, "test_processes": 1});
    let done = create(&s, body.clone()).await;
    assert_eq!(done["status"], "succeeded", "{done}");

    // The identical request repairs the pool; the node refuses it.
    let done = create(&s, body).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["input"]["repair"], true, "{done}");
    assert_eq!(
        ddb::get_database("unrepairable")
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
    let (status, lease) = call(
        &s,
        Method::POST,
        "/api/v1/database-connections/unrepairable/test-pool/lease",
        Some(json!({"holder": "pest-worker-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{lease}");
}

/// The identical request after a failed create retries it on the same record with its names, password and create
/// attempt; a different request, or one after the retry window, still meets the slug.
#[laravel::test(app = scripted_app)]
async fn the_identical_request_retries_a_failed_create(app: Application) {
    let s = state(&app).await;
    let inst = pg_with_instance(&s).await;
    let body = json!({"slug": "flaky", "server": "pg", "instance_id": inst, "test_processes": 2});
    let done = create(&s, body.clone()).await;
    assert_eq!(done["status"], "failed", "{done}");
    let failed = ddb::get_database("flaky").await.unwrap().unwrap();
    assert_eq!(failed.status, "failed");
    let first = last(&s, action::DATABASE_CREATE);

    // A different request meets the slug.
    let (status, res) = call(
        &s,
        Method::POST,
        "/api/v1/database-connections",
        Some(json!({"slug": "flaky", "server": "pg", "instance_id": inst, "test_processes": 3})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "database.slug_conflict");

    let done = create(&s, body.clone()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["input"]["retry"], true, "{done}");
    let retried = last(&s, action::DATABASE_CREATE);
    for key in [
        "attempt",
        "password",
        "username",
        "databases",
        "adopt_owner",
    ] {
        assert_eq!(retried[key], first[key], "{key}");
    }
    let active = ddb::get_database("flaky").await.unwrap().unwrap();
    assert_eq!((active.id, active.status.as_str()), (failed.id, "active"));

    // Past the retry window a failed record stays until it is destroyed.
    ddb::set_database_status(
        active.id,
        "failed",
        chrono::Utc::now() - chrono::TimeDelta::hours(25),
    )
    .await
    .unwrap();
    let (status, res) = call(&s, Method::POST, "/api/v1/database-connections", Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "database.slug_conflict");
}

/// Destroying an Instance clears it as owner of its databases in the same transaction, so their test pools keep
/// leasing.
#[laravel::test(app = scripted_app)]
async fn an_instance_destroy_lets_go_of_its_databases(app: Application) {
    let s = state(&app).await;
    let inst = pg_with_instance(&s).await;
    let body =
        json!({"slug": "orphaned", "server": "pg", "instance_id": inst, "test_processes": 1});
    assert_eq!(create(&s, body).await["status"], "succeeded");

    let (status, res) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/instances/{inst}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(crate::db::instances::get(inst).await.unwrap().is_none());
    assert_eq!(
        ddb::get_database("orphaned")
            .await
            .unwrap()
            .unwrap()
            .owner_instance_id,
        None
    );

    let (status, lease) = call(
        &s,
        Method::POST,
        "/api/v1/database-connections/orphaned/test-pool/lease",
        Some(json!({"holder": "pest-worker-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{lease}");
    assert_eq!(lease["data"]["database"], "orphaned_test_test_1");
}

/// A pool database that adopted its Instance's shared owner keeps adopting it on release and cleanup after the
/// Instance and the database that made the owner are gone.
#[laravel::test(app = scripted_app)]
async fn an_adopted_pool_owner_stays_adopted_after_its_instance_is_destroyed(app: Application) {
    let s = state(&app).await;
    let inst = pg_with_instance(&s).await;
    let main =
        json!({"slug": "shop-main", "server": "pg", "instance_id": inst, "test_processes": 1});
    assert_eq!(create(&s, main).await["status"], "succeeded");
    let billing =
        json!({"slug": "shop-billing", "server": "pg", "instance_id": inst, "test_processes": 2});
    assert_eq!(create(&s, billing).await["status"], "succeeded");
    assert_eq!(last(&s, action::DATABASE_CREATE)["adopt_owner"], true);

    let (status, res) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/instances/{inst}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(
        finished(&s, res["data"]["id"].as_str().unwrap()).await["status"],
        "succeeded"
    );
    assert_eq!(destroy(&s, "shop-main").await["status"], "succeeded");

    let (status, lease) = call(
        &s,
        Method::POST,
        "/api/v1/database-connections/shop-billing/test-pool/lease",
        Some(json!({"holder": "pest-worker-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{lease}");
    let lease_id = lease["data"]["id"].clone();
    let (status, res) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/database-connections/shop-billing/test-pool/leases/{lease_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(last(&s, action::DATABASE_TEST_CLEAN)["adopt_owner"], true);

    let (status, lease) = call(
        &s,
        Method::POST,
        "/api/v1/database-connections/shop-billing/test-pool/lease",
        Some(json!({"holder": "pest-worker-2"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{lease}");
    let (status, res) = call(
        &s,
        Method::POST,
        "/api/v1/database-connections/shop-billing/test-pool/cleanup",
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(last(&s, action::DATABASE_TEST_CLEAN)["adopt_owner"], true);
}

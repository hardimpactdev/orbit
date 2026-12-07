//! `instance:clone` and `instance:rollback` admission against an in-memory database. NATS is not running, so the
//! Operations fail at the node; the proof on a real node covers the agent.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::json;

use crate::api::instances::tests::{instance_on, settle};
use crate::api::tests::{call, state};
use crate::db;
use crate::db::instances::{self as idb, status};

/// An app-prod node, and the app-dev node the candidates run on.
async fn prod_node() {
    db::insert_node("dev", "h", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::insert_node("prod", "h", &["app-prod".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("prod", "app-prod", "active", Utc::now())
        .await
        .unwrap();
}

fn clone_url(id: i64) -> String {
    format!("/api/v1/instances/{id}/clone")
}

#[laravel::test(app = crate::app::testing)]
async fn a_clone_records_a_production_instance_with_its_route_and_secret_env(app: Application) {
    let s = state(&app).await;
    prod_node().await;
    let candidate = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let (st, body) = call(
        &s,
        Method::POST,
        &clone_url(candidate),
        Some(json!({"node": "prod", "name": "production", "domain": "shop.orbit"})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["kind"], "instance.clone");
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    settle(&s, &body["data"]).await;
    let i = idb::get(id).await.unwrap().unwrap();
    assert!(i.is_production() && !i.is_default());
    assert_eq!(i.candidate_instance_id, Some(candidate));
    assert_eq!(i.branch.as_deref(), Some("main"));
    assert_eq!(i.starting_commit.as_deref(), Some("abc1234"));
    assert_eq!(i.environment["APP_ENV"], "production");
    assert_eq!(i.environment["APP_DEBUG"], "false");
    let key = i.environment["APP_KEY"].as_str().unwrap().to_owned();
    assert_ne!(
        Some(&json!(key)),
        idb::get(candidate)
            .await
            .unwrap()
            .unwrap()
            .environment
            .get("APP_KEY")
    );
    crate::api::tests::assert_operations_hold_none_of(&[&key]).await;
    // No node answered: the clone failed, its Route is withdrawn but still reserves the domain.
    assert_eq!(i.status, status::FAILED);
    let routes = db::routes::for_instance(id).await.unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].domain, "shop.orbit");
    let (_, shown) = call(&s, Method::GET, &format!("/api/v1/instances/{id}"), None).await;
    assert_eq!(shown["data"]["kind"], "production");
    assert_eq!(shown["data"]["release"]["live"], json!(null));
    assert!(!shown.to_string().contains(&key));
    // One production Instance per Project and node.
    let (st, body) = call(
        &s,
        Method::POST,
        &clone_url(candidate),
        Some(json!({"node": "prod", "name": "second", "domain": "second.orbit"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "instance.production_exists");
}

#[laravel::test(app = crate::app::testing)]
async fn a_clone_needs_an_active_candidate_an_app_prod_node_and_a_free_name(app: Application) {
    let s = state(&app).await;
    prod_node().await;
    let candidate = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let body = |node: &str, name: &str| json!({"node": node, "name": name, "domain": "shop.orbit"});
    let (st, res) = call(
        &s,
        Method::POST,
        &clone_url(candidate),
        Some(body("dev", "production")),
    )
    .await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("instance.host_unavailable"))
    );
    let (st, _) = call(
        &s,
        Method::POST,
        &clone_url(candidate),
        Some(body("prod", "default")),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, _) = call(
        &s,
        Method::POST,
        &clone_url(candidate),
        Some(json!({"node": "prod", "name": "p"})),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a production Instance needs its domain"
    );
    let failed = instance_on("dev", "blog", "laravel-app", status::FAILED).await;
    let (st, res) = call(
        &s,
        Method::POST,
        &clone_url(failed),
        Some(body("prod", "production")),
    )
    .await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("instance.candidate_unavailable"))
    );
    let package = instance_on("dev", "lib", "laravel-package", status::ACTIVE).await;
    let (st, res) = call(
        &s,
        Method::POST,
        &clone_url(package),
        Some(body("prod", "production")),
    )
    .await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("instance.candidate_unavailable"))
    );
}

#[laravel::test(app = crate::app::testing)]
async fn a_rollback_needs_a_production_instance_with_a_retained_release(app: Application) {
    let s = state(&app).await;
    prod_node().await;
    let dev = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let url = |id: i64| format!("/api/v1/instances/{id}/rollback");
    let (st, res) = call(&s, Method::POST, &url(dev), None).await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("instance.rollback_unsupported"))
    );
    let (_, body) = call(
        &s,
        Method::POST,
        &clone_url(dev),
        Some(json!({"node": "prod", "name": "production", "domain": "shop.orbit"})),
    )
    .await;
    settle(&s, &body["data"]).await;
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    idb::set_status(id, status::ACTIVE, Utc::now())
        .await
        .unwrap();
    let (st, res) = call(&s, Method::POST, &url(id), None).await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("rollback.release_not_retained"))
    );
    let (c1, c2) = ("1".repeat(40), "2".repeat(40));
    idb::set_release(
        id,
        &idb::Release {
            container: Some("instance-2-222222222222"),
            address: Some("10.253.0.30"),
            live: Some(&c2),
            old: Some(&c1),
            artifact: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (st, res) = call(&s, Method::POST, &url(id), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "instance.rollback");
    settle(&s, &res["data"]).await;
    // A production deploy is admitted too; it names the commit once a release serves.
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": c1})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    settle(&s, &res["data"]).await;
}

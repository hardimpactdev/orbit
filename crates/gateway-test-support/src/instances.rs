//! Production Instance fixtures used by Gateway integration tests.
use crate::{TestState, call, instance_on, settle};
use axum::http::Method;
use chrono::Utc;
use orbit_gateway_core::db::{
    self,
    instances::{self as idb, status},
};
use serde_json::json;

/// An app-prod node, and the app-dev node the candidates run on.
pub async fn prod_node() {
    db::insert_node("dev", "h", &["app-dev".into()], Utc::now())
        .await
        .expect("valid Gateway test fixture");
    db::insert_node("prod", "h", &["app-prod".into()], Utc::now())
        .await
        .expect("valid Gateway test fixture");
    db::set_role("prod", "app-prod", "active", Utc::now())
        .await
        .expect("valid Gateway test fixture");
}

pub fn clone_url(id: i64) -> String {
    format!("/api/v1/instances/{id}/clone")
}

/// An active production Instance of Project `shop` serving `2…` with `1…` retained. Answers its id.
pub async fn serving(s: &TestState) -> i64 {
    prod_node().await;
    let dev = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let (_, body) = call(
        s,
        Method::POST,
        &clone_url(dev),
        Some(json!({"node": "prod", "name": "production", "domain": "shop.orbit"})),
    )
    .await;
    settle(s, &body["data"]).await;
    let id = body["data"]["input"]["instance_id"]
        .as_i64()
        .expect("valid Gateway test fixture");
    idb::set_status(id, status::ACTIVE, Utc::now())
        .await
        .expect("valid Gateway test fixture");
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
    .expect("valid Gateway test fixture");
    id
}

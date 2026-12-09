use crate::{
    api::tests::{call, finished, state},
    db::databases as ddb,
};
use axum::http::{Method, StatusCode};
use laravel::Application;
use orbit_gateway_test_support::databases::{create, destroy, pg_with_instance};
use serde_json::json;
fn scripted_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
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
async fn shared_database_test_pool_survives_instance_and_first_database_removal(app: Application) {
    let s = state(&app).await;
    let inst = pg_with_instance(&s).await;
    let main =
        json!({"slug": "shop-main", "server": "pg", "instance_id": inst, "test_processes": 1});
    assert_eq!(create(&s, main).await["status"], "succeeded");
    let billing =
        json!({"slug": "shop-billing", "server": "pg", "instance_id": inst, "test_processes": 2});
    assert_eq!(create(&s, billing).await["status"], "succeeded");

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
}

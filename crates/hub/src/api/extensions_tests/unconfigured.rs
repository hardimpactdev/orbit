//! What each enabled extension refuses or reports on a Gateway that never set it up.

use super::*;
use crate::api::tests::operation_count;
use crate::db::routes;
use orbit_hub_test_support::instances::serving;

/// Asserts that `method path` answers `want` and `refusal`, over HTTP and as MCP tool `name`.
async fn refuses(
    s: &TestState,
    (method, path, body): (Method, &str, Option<Value>),
    (name, arguments): (&str, Value),
    want: StatusCode,
    refusal: &str,
) {
    let (status, http) = call(s, method, path, body).await;
    assert_eq!(status, want, "{path}: {http}");
    assert_eq!(code(&http), refusal, "{path}");
    let (mcp, is_error) = tool(s, name, arguments).await;
    assert!(is_error, "{name}: {mcp}");
    assert_eq!(mcp["status"], want.as_u16(), "{name}");
    assert_eq!(code(&mcp), refusal, "{name}");
}

async fn enable(s: &TestState, slug: &str) {
    let (status, body) = switch(s, slug, "enable").await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn analytics_update_and_tracking_need_a_deployed_stack(app: Application) {
    let s = state(&app).await;
    enable(&s, "analytics").await;
    let id = serving(&s).await;
    let route = routes::by_domain("shop.orbit").await.unwrap().unwrap();
    assert_eq!(route.instance_id, Some(id));
    routes::set_status(route.id, "active", chrono::Utc::now())
        .await
        .unwrap();
    let before = operation_count().await;

    let update = json!({"version": "2.1.4"});
    refuses(
        &s,
        (
            Method::POST,
            "/api/v1/analytics/update",
            Some(update.clone()),
        ),
        ("analytics-update", update),
        StatusCode::CONFLICT,
        "analytics.assignment_missing",
    )
    .await;
    refuses(
        &s,
        (
            Method::POST,
            &format!("/api/v1/instances/{id}/analytics"),
            None,
        ),
        ("instance-analytics-enable", json!({"instance": id})),
        StatusCode::CONFLICT,
        "analytics.assignment_missing",
    )
    .await;
    assert_eq!(operation_count().await, before);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn metrics_credentials_and_their_reset_need_a_deployed_stack(app: Application) {
    let s = state(&app).await;
    enable(&s, "metrics").await;
    for (method, path) in [
        (Method::GET, "/api/v1/metrics/credentials"),
        (Method::POST, "/api/v1/metrics/credentials/reset"),
    ] {
        let (status, body) = call(&s, method, path, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}: {body}");
        assert_eq!(code(&body), "metrics.assignment_missing", "{path}");
    }
    assert_eq!(operation_count().await, 0);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn vault_sync_needs_a_setup(app: Application) {
    let s = state(&app).await;
    enable(&s, "vault").await;
    refuses(
        &s,
        (Method::POST, "/api/v1/vault/sync", None),
        ("vault-sync", json!({})),
        StatusCode::CONFLICT,
        "vault.not_configured",
    )
    .await;
    assert_eq!(operation_count().await, 0);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn an_upcloud_preview_needs_a_token(app: Application) {
    let s = state(&app).await;
    enable(&s, "upcloud").await;
    let (status, body) = call(
        &s,
        Method::POST,
        "/api/v1/upcloud/firewalls/edge/preview",
        Some(json!({
            "uuid": "0414e0d7-4436-4037-9dd8-6eaf47dce599",
            "mode": "enforce",
            "public_ip": "192.0.2.3",
            "ssh_via_tunnel": true,
            "udp_returns": [{"source": "203.0.113.53", "source_port": 53,
                             "local_start": 40000, "local_end": 60999}],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "upcloud.not_configured");
    assert_eq!(operation_count().await, 0);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn dependency_reports_name_the_missing_project_or_instance(app: Application) {
    let s = state(&app).await;
    enable_tasks(&s).await;
    refuses(
        &s,
        (
            Method::GET,
            "/api/v1/projects/no-such-project/dependencies",
            None,
        ),
        (
            "project-dependencies-show",
            json!({"project": "no-such-project"}),
        ),
        StatusCode::NOT_FOUND,
        "project.not_found",
    )
    .await;
    refuses(
        &s,
        (Method::GET, "/api/v1/instances/999999/dependencies", None),
        ("instance-dependencies-show", json!({"instance": 999_999})),
        StatusCode::NOT_FOUND,
        "instance.not_found",
    )
    .await;
    assert_eq!(operation_count().await, 0);
}

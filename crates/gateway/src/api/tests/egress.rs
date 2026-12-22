//! Exercise the real Gateway middleware, transaction and notification boundary.

use super::{
    Application, GatewayRequests, Method, StatusCode, Utc, Value, call, db, json, project, state,
};
use db::egress::Scope;

const HUB: &str = "/api/v1/egress";
const PROJECT: &str = "/api/v1/projects/shop";

fn settings() -> Value {
    json!({"egress_allow_domains":["api.github.com","*.githubusercontent.com"]})
}

#[laravel::test(app = crate::app::testing)]
async fn egress_allow_hub_setting_starts_empty(app: Application) {
    let (status, body) = call(&state(&app).await, Method::GET, HUB, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"], json!({"egress_allow_domains":[]}));
}

#[laravel::test(app = crate::app::testing)]
async fn egress_allow_hub_update_and_show(app: Application) {
    let s = state(&app).await;
    let list = json!({"egress_allow_domains":["api.github.com","*.githubusercontent.com","api.github.com"]});
    let (status, body) = call(&s, Method::PATCH, HUB, Some(list)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"], settings());
    for invalid in [
        json!({}),
        json!({"egress_allow_domains":null}),
        json!({"egress_allow_domains":["https://github.com"]}),
        json!({"egress_allow_domains":["127.0.0.0x1"]}),
        json!({"egress_allow_domains":["*.127.0.0.0x1"]}),
        json!({"egress_allow_domains":[],"deny":[]}),
    ] {
        assert_eq!(
            call(&s, Method::PATCH, HUB, Some(invalid)).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(call(&s, Method::GET, HUB, None).await.1["data"], settings());
    let empty = json!({"egress_allow_domains":[]});
    assert_eq!(
        call(&s, Method::PATCH, HUB, Some(empty.clone())).await.0,
        StatusCode::OK
    );
    assert_eq!(call(&s, Method::GET, HUB, None).await.1["data"], empty);
}

#[laravel::test(app = crate::app::testing)]
async fn egress_allow_hub_update_needs_admission(app: Application) {
    let now = Utc::now();
    let ip = std::net::Ipv4Addr::new(10, 44, 0, 20);
    db::access::insert_operator_node("mac", "10.44.0.20", "macos", now)
        .await
        .unwrap();
    assert_eq!(
        app.get(HUB).with_ip(ip).await.status(),
        StatusCode::FORBIDDEN
    );
    db::insert_node("worker", "10.44.0.21", &[], now)
        .await
        .unwrap();
    db::access::add_grant("mac", "worker", now).await.unwrap();
    assert_eq!(app.get(HUB).with_ip(ip).await.status(), StatusCode::OK);
    for path in [HUB, PROJECT] {
        let reply = app
            .request(Method::PATCH, path)
            .with_ip(ip)
            .json(settings())
            .await;
        assert_eq!(reply.status(), StatusCode::FORBIDDEN, "{}", reply.text());
        assert!(reply.text().contains("node_access.required"));
    }
    assert!(db::egress::hub().await.unwrap().is_empty());
}

static CHANGES: std::sync::Mutex<Vec<Scope>> = std::sync::Mutex::new(Vec::new());

fn observing() -> Application {
    crate::app::testing_with(|state| {
        state.hooks.egress_changed = Some(|scope| {
            Box::pin(async move {
                CHANGES.lock().unwrap().push(scope);
            })
        });
    })
}

#[laravel::test(app = observing)]
async fn egress_allow_change_calls_the_hook(app: Application) {
    let s = state(&app).await;
    let id = project("shop").await;
    for path in [HUB, HUB, PROJECT, PROJECT] {
        let (status, body) = call(&s, Method::PATCH, path, Some(settings())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let rollback = crate::api::transaction(async || {
        db::egress::replace(Scope::Hub, &[]).await?;
        Err::<(), _>(crate::api::ApiError::validation("body", "rollback"))
    })
    .await;
    assert!(rollback.is_err());
    assert_eq!(call(&s, Method::GET, HUB, None).await.1["data"], settings());
    assert_eq!(*CHANGES.lock().unwrap(), [Scope::Hub, Scope::Project(id)]);
}

#[laravel::test(app = crate::app::testing)]
async fn egress_allow_changes_are_audited(app: Application) {
    let s = state(&app).await;
    project("shop").await;
    for (path, command) in [(HUB, "egress:update"), (PROJECT, "project:update")] {
        let (status, body) = call(&s, Method::PATCH, path, Some(settings())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rows = db::activities::list(
            &db::activities::Filter {
                command: Some(command),
                status: Some("succeeded"),
                ..Default::default()
            },
            2,
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "{command}");
        assert_eq!(rows[0].properties["path"], path);
        assert_eq!(rows[0].caller_node.as_deref(), Some(super::SERVING_NODE));
    }
}

#[laravel::test(app = crate::app::testing)]
async fn egress_snapshot_project_update_republishes(app: Application) {
    use futures::FutureExt as _;
    let s = state(&app).await;
    orbit_gateway_test_support::instance("shop").await;
    let _ = s.egress_changed.notified().now_or_never();
    for changed in [true, false] {
        let (status, body) = call(&s, Method::PATCH, PROJECT, Some(settings())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            s.egress_changed.notified().now_or_never().is_some(),
            changed
        );
    }
}

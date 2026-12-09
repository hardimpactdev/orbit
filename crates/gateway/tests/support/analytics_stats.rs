use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use laravel::Application;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::api::tests::GatewayRequests;

use super::{
    API_KEY, CREDENTIALS, NODE, PlausibleSites, STACK, authorized, db, mock_plausible,
    plausible_sites, record_serving, seed_production_instance, seed_stack_node, testing, tool,
    wait_for,
};

const DOMAIN: &str = "shop.orbit";
const TOOL: &str = "instance-analytics-stats";

#[derive(Default)]
enum Reply {
    #[default]
    Stats,
    Error(StatusCode),
    Malformed,
    Stalled(oneshot::Sender<()>),
}

#[derive(Default)]
struct StatsApi {
    breakdown: Reply,
    requests: usize,
}

type Mock = Arc<Mutex<StatsApi>>;

async fn stats_api(
    State(api): State<Mock>,
    Path(endpoint): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    assert!(authorized(&headers));
    assert_eq!(query["site_id"], DOMAIN);
    let response = match endpoint.as_str() {
        "realtime/visitors" => {
            assert_eq!(query.len(), 1);
            json!(3)
        }
        "aggregate" | "breakdown" => {
            assert_eq!(query["metrics"], "visitors,pageviews");
            let visitors = match query["period"].as_str() {
                "day" => 10,
                "7d" => 40,
                "30d" => 80,
                period => panic!("Unexpected Plausible period {period}"),
            };
            let pageviews = visitors * 2;
            if endpoint == "aggregate" {
                json!({"results": {"visitors": {"value": visitors}, "pageviews": {"value": pageviews}}})
            } else {
                assert_eq!(query["property"], "event:page");
                assert_eq!(query["limit"], "10");
                json!({"results": [
                    {"page": "/products", "visitors": visitors, "pageviews": pageviews},
                    {"page": format!("/echo/{API_KEY}"), "visitors": 1, "pageviews": 1},
                ]})
            }
        }
        _ => panic!("Unexpected Plausible stats endpoint {endpoint}"),
    };
    let mut api = api.lock().unwrap();
    api.requests += 1;
    if endpoint == "breakdown" {
        match std::mem::take(&mut api.breakdown) {
            Reply::Stats => {}
            Reply::Error(status) => return (status, API_KEY).into_response(),
            Reply::Malformed => {
                return Json(json!({"results": [{"page": API_KEY}]})).into_response();
            }
            Reply::Stalled(started) => {
                let stream = futures::stream::once(async move {
                    let _ = started.send(());
                    futures::future::pending::<Result<Bytes, std::io::Error>>().await
                });
                return Body::from_stream(stream).into_response();
            }
        }
    }
    Json(response).into_response()
}

async fn set_key(app: &Application) {
    app.request(Method::PUT, CREDENTIALS)
        .json(json!({"api_key": API_KEY}))
        .await
        .assert_ok();
}

async fn configure_tracking(
    app: &Application,
    instance: i64,
) -> (Mock, tokio::task::JoinHandle<()>) {
    set_key(app).await;
    let started = app.post(STACK).json(json!({"node": NODE})).await;
    started.assert_status(202);
    wait_for(app, &started.json()["data"], "analytics.enable").await;
    let mock = Mock::default();
    let router = plausible_sites(Arc::new(Mutex::new(PlausibleSites::default()))).merge(
        Router::new()
            .route("/api/v1/stats/{*endpoint}", get(stats_api))
            .with_state(Arc::clone(&mock)),
    );
    let server = mock_plausible(app, router).await;
    let started = app
        .post(format!("/api/v1/instances/{instance}/analytics"))
        .await;
    started.assert_status(202);
    wait_for(app, &started.json()["data"], "instance_analytics.enable").await;
    (mock, server)
}

fn assert_unreadable(response: &Value, code: &str) {
    let data = &response["data"];
    assert_eq!(data["available"], true);
    assert_eq!(data["readable"], false);
    assert_eq!(data["error_code"], code);
    assert_eq!(data["site_domain"], DOMAIN);
    for metric in ["live_visitors", "visitors", "pageviews", "pages"] {
        assert!(data.get(metric).is_none());
    }
    assert!(!response.to_string().contains(API_KEY));
}

#[laravel::test(app = testing)]
async fn instance_analytics_stats_share_live_reports_and_safe_errors_over_http_and_mcp(
    app: Application,
) {
    record_serving().await;
    seed_stack_node(&app).await;
    let (_, instance) = seed_production_instance(DOMAIN).await;
    let url = format!("/api/v1/instances/{instance}/analytics/stats");
    app.get(&url)
        .await
        .assert_status(409)
        .assert_json_path("error.code", "extension.disabled");
    let disabled = tool(&app, TOOL, json!({"instance": instance})).await;
    assert_eq!(disabled["status"], 409);
    assert_eq!(disabled["error"]["code"], "extension.disabled");
    app.post("/api/v1/extensions/analytics/enable")
        .await
        .assert_ok();
    app.get(&url)
        .await
        .assert_exact_json(json!({"data": {"available": false}}));
    app.get(format!("/api/v1/instances/{}/analytics/stats", i64::MAX))
        .await
        .assert_status(404);
    let (api, server) = configure_tracking(&app, instance).await;
    app.request(Method::DELETE, CREDENTIALS).await.assert_ok();
    let missing_key = app.get(&url).await;
    missing_key.assert_ok();
    assert_unreadable(&missing_key.json(), "analytics.stats_key_missing");
    assert_eq!(api.lock().unwrap().requests, 0);
    set_key(&app).await;

    let invalid = app.get(format!("{url}?period={API_KEY}")).await;
    invalid
        .assert_status(422)
        .assert_json_path("error.code", "validation.failed");
    assert!(!invalid.text().contains(API_KEY));
    let report = app.get(format!("{url}?site_id=other.example")).await;
    report.assert_ok().assert_header("cache-control", "no-store").assert_exact_json(json!({
        "data": {
            "available": true, "readable": true, "driver": "plausible_ce", "site_domain": DOMAIN,
            "live_visitors": 3,
            "visitors": {"past_24h": 10, "past_7d": 40, "past_30d": 80},
            "pageviews": {"past_24h": 20, "past_7d": 80, "past_30d": 160},
            "pages": [{"path": "/products", "visitors": 80, "pageviews": 160}],
        }
    }));
    assert_eq!(api.lock().unwrap().requests, 5);
    let filtered = tool(&app, TOOL, json!({"instance": instance, "period": "7d"})).await;
    assert_eq!(filtered["data"]["visitors"], json!({"past_7d": 40}));
    assert_eq!(filtered["data"]["pageviews"], json!({"past_7d": 80}));
    assert_eq!(filtered["data"]["live_visitors"], 3);
    assert_eq!(
        filtered["data"]["pages"],
        json!([{"path": "/products", "visitors": 40, "pageviews": 80}])
    );
    assert_eq!(api.lock().unwrap().requests, 8);

    for (reply, code) in [
        (
            Reply::Error(StatusCode::UNAUTHORIZED),
            "analytics.stats_unauthorized",
        ),
        (
            Reply::Error(StatusCode::NOT_FOUND),
            "analytics.stats_site_missing",
        ),
        (
            Reply::Error(StatusCode::TOO_MANY_REQUESTS),
            "analytics.stats_refused",
        ),
        (
            Reply::Error(StatusCode::SERVICE_UNAVAILABLE),
            "analytics.stats_unavailable",
        ),
        (Reply::Malformed, "analytics.stats_unreadable"),
    ] {
        api.lock().unwrap().breakdown = reply;
        let response = app.get(&url).await;
        response.assert_ok();
        assert_unreadable(&response.json(), code);
    }
    let activity = db::sql(
        "SELECT properties, message, http_status FROM activities WHERE command = 'instance:analytics:stats'",
    )
    .unwrap()
    .select()
    .await
    .unwrap();
    assert!(
        activity
            .iter()
            .any(|row| row.try_get::<i64>(2).unwrap() == 422)
    );
    for row in activity {
        assert!(!row.try_get::<String>(0).unwrap().contains(API_KEY));
        assert!(
            !row.try_get::<Option<String>>(1)
                .unwrap()
                .is_some_and(|message| message.contains(API_KEY))
        );
    }
    server.abort();
}

#[laravel::test(app = testing)]
async fn instance_analytics_stats_timeout_includes_reading_the_plausible_body(app: Application) {
    record_serving().await;
    seed_stack_node(&app).await;
    let (_, instance) = seed_production_instance(DOMAIN).await;
    app.post("/api/v1/extensions/analytics/enable")
        .await
        .assert_ok();
    let (api, server) = configure_tracking(&app, instance).await;
    let (started, reading) = oneshot::channel();
    api.lock().unwrap().breakdown = Reply::Stalled(started);
    let response = async {
        app.get(format!(
            "/api/v1/instances/{instance}/analytics/stats?period=day"
        ))
        .await
    };
    tokio::pin!(response);
    tokio::select! {
        response = &mut response => panic!("Expected Plausible to start a stalled response: {}", response.text()),
        ready = reading => ready.unwrap(),
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    let response = response.await;
    response.assert_ok();
    assert_unreadable(&response.json(), "analytics.stats_timeout");
    server.abort();
}

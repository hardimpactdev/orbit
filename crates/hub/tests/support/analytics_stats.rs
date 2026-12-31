use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, FixedOffset, SecondsFormat, TimeDelta, Utc};
use laravel::Application;
use orbit_extension::{Host, dashboard::Period};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::api::tests::HubRequests;

use super::{
    API_KEY, CREDENTIALS, NODE, STACK, authorized, db, mock_plausible, record_serving,
    seed_production_instance, seed_stack_node, testing, tool, wait_for,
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
    /// What the next question for the visitors of a whole span gets.
    total: Reply,
    /// What the next one for its hours or days gets.
    buckets: Reply,
    /// Who visited the site when.
    visits: Vec<(&'static str, DateTime<Utc>)>,
    /// How many seconds east of UTC the site is.
    offset: i32,
    /// Every question for visitors.
    questions: Vec<Value>,
}

/// Counts as Plausible does: each visitor once in the span and once in each of its hours or days, in the site's timezone.
async fn query_api(
    State(api): State<Mock>,
    headers: HeaderMap,
    Json(question): Json<Value>,
) -> Response {
    assert!(authorized(&headers));
    assert_eq!(question["site_id"], DOMAIN);
    assert_eq!(question["metrics"], json!(["visitors"]));
    let reply = {
        let mut api = api.lock().unwrap();
        api.questions.push(question.clone());
        if question["dimensions"].is_null() {
            std::mem::take(&mut api.total)
        } else {
            std::mem::take(&mut api.buckets)
        }
    };
    match reply {
        Reply::Stats => {}
        Reply::Error(status) => return (status, API_KEY).into_response(),
        Reply::Malformed => return Json(json!({"results": [], "error": API_KEY})).into_response(),
        Reply::Stalled(started) => {
            let _ = started.send(());
            return futures::future::pending().await;
        }
    }
    let api = api.lock().unwrap();
    let zone = FixedOffset::east_opt(api.offset).unwrap();
    let time = |at: usize| {
        let at = question["date_range"][at].as_str().unwrap();
        at.parse::<DateTime<Utc>>().unwrap().with_timezone(&zone)
    };
    let (first, last) = (time(0), time(1));
    let format = match question["dimensions"][0].as_str() {
        None => "",
        Some("time:hour") => "%F %H:00:00",
        Some("time:day") => "%F",
        Some(dimension) => panic!("Unexpected Plausible dimension {dimension}"),
    };
    let mut found = BTreeMap::<String, BTreeSet<&str>>::new();
    for (visitor, at) in &api.visits {
        if (first..=last).contains(at) {
            let label = at.with_timezone(&zone).format(format).to_string();
            found.entry(label).or_default().insert(visitor);
        }
    }
    let range = [first, last].map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, true));
    let mut answer = json!({"results": [], "meta": {}, "query": {"date_range": range}});
    answer["results"] = if format.is_empty() {
        json!([{"metrics": [found.get("").map_or(0, BTreeSet::len)], "dimensions": []}])
    } else {
        assert_eq!(question["include"], json!({"time_labels": true}));
        let mut labels = BTreeSet::new();
        let mut at = first;
        while at <= last {
            labels.insert(at.format(format).to_string());
            at += TimeDelta::minutes(15);
        }
        labels.insert(last.format(format).to_string());
        answer["meta"]["time_labels"] = json!(labels);
        let rows = found.iter();
        rows.map(|(label, who)| json!({"metrics": [who.len()], "dimensions": [label]}))
            .collect()
    };
    Json(answer).into_response()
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
    let started = app.post(STACK).json(json!({"node": NODE})).await;
    started.assert_status(202);
    wait_for(app, &started.json()["data"], "analytics.enable").await;
    let mock = Mock::default();
    let router = Router::new()
        .route("/api/v1/stats/{*endpoint}", get(stats_api))
        .route("/api/v2/query", post(query_api))
        .with_state(Arc::clone(&mock));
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
            "pages": [{"path": "/products", "page_key": "d66ca189b1e76ae5fba6960e", "visitors": 80, "pageviews": 160}],
        }
    }));
    assert_eq!(api.lock().unwrap().requests, 5);
    let filtered = tool(&app, TOOL, json!({"instance": instance, "period": "7d"})).await;
    assert_eq!(filtered["data"]["visitors"], json!({"past_7d": 40}));
    assert_eq!(filtered["data"]["pageviews"], json!({"past_7d": 80}));
    assert_eq!(filtered["data"]["live_visitors"], 3);
    assert_eq!(
        filtered["data"]["pages"],
        json!([{"path": "/products", "page_key": "d66ca189b1e76ae5fba6960e", "visitors": 40, "pageviews": 80}])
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
    assert_dashboard_counts_distinct_visitors(&app, instance, &api).await;
    server.abort();
}

/// The Dashboard asks Plausible for each number it shows, and has no number that Plausible did not count.
async fn assert_dashboard_counts_distinct_visitors(app: &Application, instance: i64, api: &Mock) {
    let state = crate::api::tests::state(app).await;
    let host = app.resolve::<dyn Host>().await;
    let caller = crate::access::caller(crate::api::tests::SERVING_IP.into());
    let caller = caller.await.unwrap().unwrap();
    let now: DateTime<Utc> = "2026-12-30T10:42:05.5Z".parse().unwrap();
    let show = async |period: Period| {
        let read = crate::api::insights::read(&state, &*host, &caller, period, now);
        let shown = serde_json::to_value(read.await.unwrap()).unwrap();
        crate::api::insights::tests::assert_documented(&shown);
        shown
    };
    let at = |text: &str| text.parse::<DateTime<Utc>>().unwrap();
    api.lock().unwrap().visits = vec![
        // One visitor in three hours, and in the hour that has only begun.
        ("ada", at("2026-12-29T11:00:00Z")),
        ("ada", at("2026-12-30T08:10:00Z")),
        ("ada", at("2026-12-30T09:10:00Z")),
        ("ada", at("2026-12-30T10:42:04Z")),
        ("bob", at("2026-12-30T09:59:59Z")),
        // The end is not in the span, and the previous one ends as far into its last hour.
        ("eve", at("2026-12-30T10:42:05Z")),
        ("cid", at("2026-12-29T10:42:04Z")),
        ("eve", at("2026-12-29T10:42:05Z")),
        ("eve", at("2026-12-29T10:59:59Z")),
    ];
    let day = show(Period::Day).await;
    let site = &day["sites"]["found"][0];
    assert_eq!(day["sites"]["found"].as_array().unwrap().len(), 1);
    assert_eq!(site["ref"], json!({"type": "instance", "id": instance}));
    assert_eq!(site["name"], DOMAIN);
    assert_eq!(site["estimated"], false);
    let mut hours = [0; 24];
    (hours[0], hours[21], hours[22], hours[23]) = (1, 1, 2, 1);
    assert_eq!(
        site["current"],
        json!({"values": hours, "values_reason": null, "value": 2, "value_reason": null}),
        "a visitor of four hours is one visitor of the day"
    );
    let mut hours = [0; 24];
    hours[23] = 1;
    assert_eq!(site["previous"]["values"], json!(hours));
    assert_eq!(site["previous"]["value"], 1);
    assert_eq!(day["sources"]["visitors"]["status"], "available");
    let asked = |from| api.lock().unwrap().questions.split_off(from);
    let questions = asked(0);
    assert_eq!(questions.len(), 4);
    for question in &questions {
        let span = &question["date_range"];
        assert!(
            *span == json!(["2026-12-29T11:00:00Z", "2026-12-30T10:42:04Z"])
                || *span == json!(["2026-12-28T11:00:00Z", "2026-12-29T10:42:04Z"]),
            "{span}"
        );
    }

    // Plausible has no parts of three hours, and adding up its hours would count a visitor again. The totals stay.
    let week = show(Period::Week).await;
    let site = &week["sites"]["found"][0];
    let unsupported = |value: u64| json!({"values": null, "values_reason": "unsupported_granularity", "value": value, "value_reason": null});
    assert_eq!(site["current"], unsupported(4));
    assert_eq!(asked(0).len(), 2);
    let month = show(Period::Month).await;
    let site = &month["sites"]["found"][0];
    assert_eq!(site["current"]["values"][28], 3);
    assert_eq!(site["current"]["values"][29], 2);
    assert_eq!(site["current"]["value"], 4);
    // The days of another timezone are other days. Its hours are the same ones.
    api.lock().unwrap().offset = 3600;
    let month = show(Period::Month).await;
    assert_eq!(month["sites"]["found"][0]["current"], unsupported(4));
    let paris = show(Period::Day).await;
    assert_eq!(paris["sites"], day["sites"]);
    api.lock().unwrap().offset = 0;

    let nothing = |reason: &str, values: &Value| {
        let known = !values.is_null();
        json!({"values": values, "values_reason": if known { Value::Null } else { json!(reason) }, "value": null, "value_reason": reason})
    };
    for (reply, reason) in [
        (Reply::Error(StatusCode::UNAUTHORIZED), "unauthorized"),
        (Reply::Error(StatusCode::NOT_FOUND), "site_missing"),
        (Reply::Error(StatusCode::TOO_MANY_REQUESTS), "refused"),
        (Reply::Error(StatusCode::BAD_GATEWAY), "unavailable"),
        (Reply::Malformed, "unavailable"),
    ] {
        api.lock().unwrap().total = reply;
        let shown = show(Period::Day).await;
        assert_eq!(shown["sources"]["visitors"]["status"], "partial");
        let site = &shown["sites"]["found"][0];
        let (current, previous) = (&site["current"], &site["previous"]);
        let failed = [current, previous]
            .into_iter()
            .find(|window| window["value"].is_null());
        let failed = failed.expect("one total is not known");
        assert_eq!(*failed, nothing(reason, &failed["values"]));
        assert!(failed["values"].is_array(), "the hours do not depend on it");
        assert!(!shown.to_string().contains(API_KEY));
    }

    // A Plausible that does not answer costs only what it was asked for then.
    asked(0);
    let (started, reading) = oneshot::channel();
    api.lock().unwrap().total = Reply::Stalled(started);
    let late = show(Period::Day);
    tokio::pin!(late);
    tokio::select! {
        _ = &mut late => panic!("Expected Plausible to stall"),
        ready = reading => ready.unwrap(),
    }
    // All four questions have to be there first, or one arrives after the time that this skips.
    tokio::select! {
        _ = &mut late => panic!("Expected Plausible to stall"),
        () = async {
            while api.lock().unwrap().questions.len() < 4 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => {}
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    let late = late.await;
    let site = &late["sites"]["found"][0];
    let totals = [&site["current"], &site["previous"]].map(|window| &window["value_reason"]);
    assert!(totals.contains(&&json!("timed_out")), "{totals:?}");
    assert!(!late.to_string().contains(API_KEY));

    // Nothing sends the visits of a site whose tracking is not published, so its silence is no zero.
    asked(0);
    let publish = async |status: &str| {
        db::sql("UPDATE routes SET status = ?1 WHERE domain = 'analytics.shop.orbit'")
            .unwrap()
            .bind(status)
            .statement()
            .await
            .unwrap();
    };
    publish("failed").await;
    let unbound = show(Period::Day).await;
    let site = &unbound["sites"]["found"][0];
    for window in ["current", "previous"] {
        assert_eq!(site[window], nothing("unbound", &Value::Null));
    }
    assert_eq!(unbound["sources"]["visitors"]["reason"], "unbound");
    publish("active").await;
    app.request(Method::DELETE, CREDENTIALS).await.assert_ok();
    let locked = show(Period::Day).await;
    assert_eq!(locked["sources"]["visitors"]["reason"], "key_missing");
    assert_eq!(asked(0).len(), 0, "neither is asked about");
}

/// A read that is late leaves the visitors partly known, whichever number it was for.
#[laravel::test(app = testing)]
async fn dashboard_visitors_are_partial_while_any_supported_number_is_missing(app: Application) {
    record_serving().await;
    seed_stack_node(&app).await;
    let (_, instance) = seed_production_instance(DOMAIN).await;
    app.post("/api/v1/extensions/analytics/enable")
        .await
        .assert_ok();
    let (api, server) = configure_tracking(&app, instance).await;
    set_key(&app).await;
    let state = crate::api::tests::state(&app).await;
    let host = app.resolve::<dyn Host>().await;
    let caller = crate::access::caller(crate::api::tests::SERVING_IP.into());
    let caller = caller.await.unwrap().unwrap();
    let now: DateTime<Utc> = "2026-12-30T10:42:05Z".parse().unwrap();
    let show = async |period: Period| {
        let read = crate::api::insights::read(&state, &*host, &caller, period, now);
        let shown = serde_json::to_value(read.await.unwrap()).unwrap();
        crate::api::insights::tests::assert_documented(&shown);
        shown
    };
    let state_of = |status: &str| json!({"status": status, "reason": null, "observed_at": "2026-12-30T10:42:05Z"});
    api.lock().unwrap().visits = vec![("ada", "2026-12-30T09:10:00Z".parse().unwrap())];

    let (started, reading) = oneshot::channel();
    api.lock().unwrap().buckets = Reply::Stalled(started);
    let late = show(Period::Day);
    tokio::pin!(late);
    tokio::select! {
        _ = &mut late => panic!("Expected Plausible to stall"),
        () = async {
            reading.await.unwrap();
            while api.lock().unwrap().questions.len() < 4 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // The other three answer meanwhile.
            tokio::time::sleep(Duration::from_millis(300)).await;
        } => {}
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    let late = late.await;
    let site = &late["sites"]["found"][0];
    assert_eq!(
        json!([site["current"]["value"], site["previous"]["value"]]),
        json!([1, 0])
    );
    let reasons = [&site["current"], &site["previous"]].map(|window| &window["values_reason"]);
    assert!(reasons.contains(&&json!("timed_out")) && reasons.contains(&&Value::Null));
    assert_eq!(late["sources"]["visitors"], state_of("partial"));

    // Buckets that Plausible cannot count are not missing, so all there is to know of a week is known.
    let week = show(Period::Week).await;
    assert_eq!(week["sources"]["visitors"], state_of("available"));
    assert_eq!(
        show(Period::Day).await["sources"]["visitors"],
        state_of("available")
    );

    // One number of any kind is enough, in either window, and also where the buckets are not to be had.
    let failed = || Reply::Error(StatusCode::BAD_GATEWAY);
    for (period, total, buckets) in [
        (Period::Day, Reply::Stats, failed()),
        (Period::Day, failed(), Reply::Stats),
        (Period::Day, failed(), failed()),
        (Period::Week, failed(), Reply::Stats),
        (Period::Month, Reply::Stats, failed()),
    ] {
        {
            let mut api = api.lock().unwrap();
            (api.total, api.buckets) = (total, buckets);
        }
        let shown = show(period).await;
        assert_eq!(
            shown["sources"]["visitors"],
            state_of("partial"),
            "{period:?}"
        );
    }
    // When none is there, it is not partly known, whatever the buckets of the week are.
    app.request(Method::DELETE, CREDENTIALS).await.assert_ok();
    for period in [Period::Day, Period::Week] {
        let shown = show(period).await;
        let gone = json!({"status": "unavailable", "reason": "key_missing", "observed_at": null});
        assert_eq!(shown["sources"]["visitors"], gone, "{period:?}");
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
    set_key(&app).await;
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

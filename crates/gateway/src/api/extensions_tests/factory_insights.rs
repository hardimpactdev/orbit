use chrono::{DateTime, TimeDelta, Utc};
use orbit_extension::{Host, task_insights::TaskInsights};

use super::*;
use crate::db;

const PATH: &str = "/api/v1/task-insights";
const TOOL: &str = "task-insights";
const SCRAPE: &str = "/api/v1/metrics/task-insights";

async fn project(s: &TestState, slug: &str) -> i64 {
    let (status, body) = call(
        s,
        Method::POST,
        "/api/v1/projects",
        Some(json!({"slug": slug, "type": "generic"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"].as_i64().unwrap()
}

async fn task(
    project: i64,
    parent: Option<i64>,
    status: &str,
    started: Option<DateTime<Utc>>,
    ended: Option<DateTime<Utc>>,
    merged: Option<DateTime<Utc>>,
    cause: Option<&str>,
) -> i64 {
    let created = db::ts(started.or(ended).or(merged).unwrap());
    db::sql(
        "INSERT INTO tasks
        (project_id, parent_id, position, title, brief, status, started_at, ended_at, merged_at,
         attention_reason, attention_since, created_at, updated_at)
        VALUES (?1, ?2, CASE WHEN ?2 IS NOT NULL THEN 1 END, 'test', 'test', ?3, ?4, ?5, ?6,
                ?7, CASE WHEN ?7 IS NOT NULL THEN ?8 END, ?8, ?8) RETURNING id",
    )
    .unwrap()
    .bind(project)
    .bind(parent)
    .bind(status)
    .bind(started.map(db::ts))
    .bind(ended.map(db::ts))
    .bind(merged.map(db::ts))
    .bind(cause)
    .bind(created)
    .scalar()
    .await
    .unwrap()
    .unwrap()
}

async fn receipts(task: i64, entries: &[(i64, &str, DateTime<Utc>)]) {
    let agent = db::sql(
        "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, created_at)
         VALUES (?1, ?1, 'reviewer', 'per_task_group', 'codex', 'test', 'high', 'idle', ?2)
         RETURNING id",
    )
    .unwrap()
    .bind(task)
    .bind(db::ts(entries[0].2))
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    for (index, &(work, kind, time)) in entries.iter().enumerate() {
        db::sql(
            "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'test', '{}', ?6)",
        )
        .unwrap()
        .bind(task)
        .bind(work)
        .bind(agent)
        .bind(index.to_string())
        .bind(kind)
        .bind(db::ts(time))
        .statement()
        .await
        .unwrap();
    }
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn factory_insights_summarizes_task_history_over_http_mcp_and_the_typed_read(
    app: Application,
) {
    let s = state(&app).await;
    let host = app.resolve::<dyn Host>().await;
    let insights = app.resolve::<dyn TaskInsights>().await;
    let now = Utc::now();
    let window = now - TimeDelta::days(1)..now;

    assert!(!tool_names(&s).await.iter().any(|name| name == TOOL));
    let (status, body) = call(&s, Method::GET, PATH, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "extension.disabled");
    let (body, is_error) = tool(&s, TOOL, json!({})).await;
    assert!(is_error);
    assert_eq!(body["status"], 409);
    assert_eq!(code(&body), "extension.disabled");
    assert_eq!(
        insights
            .summary(&*host, None, window.clone())
            .await
            .unwrap_err()
            .code,
        "extension.disabled"
    );

    enable_factory(&s).await;
    assert!(tool_names(&s).await.iter().any(|name| name == TOOL));
    let alpha = project(&s, "alpha").await;
    let beta = project(&s, "beta").await;
    project(&s, "empty").await;
    let end = now - TimeDelta::hours(2);
    let start = |seconds| Some(end - TimeDelta::seconds(seconds));
    let done = task(
        alpha,
        None,
        "completed",
        start(20),
        Some(end),
        Some(end + TimeDelta::seconds(20)),
        None,
    )
    .await;
    task(alpha, None, "completed", start(10), Some(end), None, None).await;
    task(alpha, None, "completed", None, Some(end), None, None).await;
    task(
        alpha,
        None,
        "waiting_for_review",
        start(30),
        None,
        Some(end),
        None,
    )
    .await;
    for cause in [Some("check_failed"), Some("check_failed"), None] {
        task(alpha, None, "failed", start(60), Some(end), None, cause).await;
    }
    task(
        beta,
        None,
        "failed",
        start(90),
        Some(end),
        None,
        Some("turn_failed"),
    )
    .await;
    task(
        alpha,
        None,
        "cancelled",
        start(60),
        Some(end),
        None,
        Some("turn_failed"),
    )
    .await;
    let old = end - TimeDelta::days(15);
    task(
        alpha,
        None,
        "completed",
        Some(old - TimeDelta::seconds(60)),
        Some(old),
        None,
        None,
    )
    .await;
    let child = task(
        alpha,
        Some(done),
        "completed",
        start(15),
        Some(end),
        None,
        None,
    )
    .await;
    receipts(
        done,
        &[
            (done, "review", old),
            (done, "delivery", end),
            (child, "review", end),
            (done, "review", now + TimeDelta::hours(1)),
        ],
    )
    .await;

    let (status, http) = call(&s, Method::GET, &format!("{PATH}?period=24h"), None).await;
    assert_eq!(status, StatusCode::OK, "{http}");
    assert_eq!(
        http,
        json!({"data": [
            {
                "project_id": alpha,
                "throughput": {"completed": 3, "failed": 3, "merged": 2},
                "cycle_time_seconds": {"samples": 3, "p50": 30.0, "p90": 40.0, "p95": 40.0},
                "review_rounds": 2,
                "failure_causes": {"check_failed": 2, "unknown": 1}
            },
            {
                "project_id": beta,
                "throughput": {"completed": 0, "failed": 1, "merged": 0},
                "cycle_time_seconds": {"samples": 0, "p50": null, "p90": null, "p95": null},
                "review_rounds": 0,
                "failure_causes": {"turn_failed": 1}
            }
        ]})
    );
    let (mcp, is_error) = tool(&s, TOOL, json!({"period": "24h", "project_id": alpha})).await;
    assert!(!is_error, "{mcp}");
    assert_eq!(mcp, json!({"data": [http["data"][0]]}));
    let typed = insights.summary(&*host, None, window).await.unwrap();
    assert_eq!(json!(typed), http["data"]);
    assert!(
        insights
            .summary(&*host, Some(beta), end - TimeDelta::days(1)..end)
            .await
            .unwrap()
            .is_empty()
    );

    let (status, default_period) = call(&s, Method::GET, PATH, None).await;
    assert_eq!(status, StatusCode::OK, "{default_period}");
    assert_eq!(default_period["data"][0]["throughput"]["completed"], 4);
    for query in ["period=forever", "project_id=0"] {
        let (status, body) = call(&s, Method::GET, &format!("{PATH}?{query}"), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(code(&body), "validation_failed");
    }
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn metrics_task_insights_scrapes_factory_history_and_handles_disabled_switches(
    app: Application,
) {
    let s = state(&app).await;
    let scrape = || app.get(SCRAPE);
    let content_type = "text/plain; version=0.0.4; charset=utf-8";
    scrape()
        .await
        .assert_status(409)
        .assert_json_path("error.code", "extension.disabled");

    assert_eq!(switch(&s, "metrics", "enable").await.0, StatusCode::OK);
    assert!(
        !tool_names(&s)
            .await
            .iter()
            .any(|name| name == "metrics-task-insights")
    );
    let disabled = scrape().await;
    disabled
        .assert_ok()
        .assert_header("content-type", content_type);
    assert_eq!(disabled.text(), "");

    enable_factory(&s).await;
    assert_eq!(scrape().await.assert_ok().text(), "");
    let project = project(&s, "metrics-history").await;
    let end = Utc::now() - TimeDelta::days(2);
    let done = task(
        project,
        None,
        "completed",
        Some(end - TimeDelta::seconds(30)),
        Some(end),
        Some(end),
        None,
    )
    .await;
    receipts(done, &[(done, "review", end)]).await;
    task(
        project,
        None,
        "failed",
        None,
        Some(end),
        None,
        Some("check_failed"),
    )
    .await;
    task(
        project,
        None,
        "failed",
        None,
        Some(end - TimeDelta::days(30)),
        None,
        None,
    )
    .await;

    let response = scrape().await;
    response
        .assert_ok()
        .assert_header("content-type", content_type)
        .assert_header("cache-control", "no-store");
    let text = response.text();
    for metric in [
        "orbit_task_throughput",
        "orbit_task_cycle_time_seconds",
        "orbit_task_cycle_time_samples",
        "orbit_task_review_rounds",
        "orbit_task_failures_by_cause",
    ] {
        assert!(
            text.lines()
                .any(|line| line == format!("# TYPE {metric} gauge")),
            "{text}"
        );
    }
    let samples: Vec<_> = text.lines().filter(|line| !line.starts_with('#')).collect();
    assert_eq!(
        samples,
        [
            format!(r#"orbit_task_throughput{{project_id="{project}",outcome="completed"}} 1"#),
            format!(r#"orbit_task_throughput{{project_id="{project}",outcome="failed"}} 1"#),
            format!(r#"orbit_task_throughput{{project_id="{project}",outcome="merged"}} 1"#),
            format!(r#"orbit_task_cycle_time_seconds{{project_id="{project}",quantile="0.5"}} 30"#),
            format!(r#"orbit_task_cycle_time_seconds{{project_id="{project}",quantile="0.9"}} 30"#),
            format!(
                r#"orbit_task_cycle_time_seconds{{project_id="{project}",quantile="0.95"}} 30"#
            ),
            format!(r#"orbit_task_cycle_time_samples{{project_id="{project}"}} 1"#),
            format!(r#"orbit_task_review_rounds{{project_id="{project}"}} 1"#),
            format!(
                r#"orbit_task_failures_by_cause{{project_id="{project}",cause="check_failed"}} 1"#
            ),
        ]
    );
    assert!(text.ends_with('\n'));

    assert_eq!(switch(&s, "factory", "disable").await.0, StatusCode::OK);
    let disabled = scrape().await;
    disabled
        .assert_ok()
        .assert_header("content-type", content_type);
    assert_eq!(disabled.text(), "");
}

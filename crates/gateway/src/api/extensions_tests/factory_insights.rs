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

async fn ready(task: i64, time: DateTime<Utc>) {
    db::sql("UPDATE tasks SET ready_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(task)
        .bind(db::ts(time))
        .statement()
        .await
        .unwrap();
}

/// A task agent with Conn usage: complete, or with a turn still missing.
async fn agent(task: i64, scope: i64, role: &str, model: &str, usage: Usage) -> i64 {
    let usage = match usage {
        Usage::Complete(tokens) => usage_json(tokens, 0),
        Usage::Partial(tokens) => usage_json(tokens, 1),
    };
    db::sql(
        "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, created_at, usage)
         VALUES (?1, ?2, ?3, 'per_subtask', 'codex', ?4, 'high', 'done', ?5, ?6) RETURNING id",
    )
    .unwrap()
    .bind(task)
    .bind(scope)
    .bind(role)
    .bind(model)
    .bind(db::ts(Utc::now()))
    .bind(usage)
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap()
}

enum Usage {
    Complete(u64),
    Partial(u64),
}

/// Input counts cache reads and writes, output counts reasoning; subagent usage comes on top.
fn usage_json(tokens: u64, missing: u64) -> String {
    json!({
        "threadId": "thread",
        "totals": {
            "inputTokens": tokens - 30, "cachedInputTokens": tokens / 2, "cacheCreationTokens": 0,
            "outputTokens": 20, "reasoningTokens": 5, "otherInputTokens": 6, "otherOutputTokens": 4, "turns": 2
        },
        "models": [],
        "turnsWithoutUsage": missing,
        "costUsd": null,
        "costSource": "unreported"
    })
    .to_string()
}

async fn published(task: i64, number: u64, at: DateTime<Utc>) {
    db::sql(
        "INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, ?3)",
    )
    .unwrap()
    .bind(task)
    .bind(
        json!({"number": number, "url": "https://github.com/o/r/pull/1", "commit": "a".repeat(40)})
            .to_string(),
    )
    .bind(db::ts(at))
    .statement()
    .await
    .unwrap();
}

async fn fixup(task: i64, subtask: i64) {
    db::sql("INSERT INTO task_feedback_fixups (task_id, source, subtask_id) VALUES (?1, 'review:1', ?2)")
        .unwrap()
        .bind(task)
        .bind(subtask)
        .statement()
        .await
        .unwrap();
}

async fn report(s: &TestState, query: &str) -> Value {
    let (status, body) = call(s, Method::GET, &format!("{PATH}?{query}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"].clone()
}

fn empty_summary() -> Value {
    json!({
        "tasks": 0, "completed": 0, "merged": 0, "tokens": null, "tokens_per_merged_pr": null,
        "lead_time_ms": null, "delivery_time_ms": null, "deploy_wait_ms": null, "pr_merge_wait_ms": null,
        "pr_first_pass": null, "wasted_share": null, "review_rounds": null
    })
}

fn hour(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:00:00Z").to_string()
}

fn day(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%d").to_string()
}

/// The buckets of a trend, with the one at `key` and the count of tasks in every other one.
fn bucket<'a>(rows: &'a Value, field: &str, key: &str) -> (&'a Value, u64) {
    let rows = rows.as_array().unwrap();
    let found = rows.iter().find(|row| row[field] == key).unwrap();
    let others = rows
        .iter()
        .filter(|row| row[field] != key)
        .map(|row| row["tasks"].as_u64().unwrap())
        .sum();
    (found, others)
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn factory_insights_report_conn_tiles_trends_and_breakdowns(app: Application) {
    let s = state(&app).await;
    let host = app.resolve::<dyn Host>().await;
    let insights = app.resolve::<dyn TaskInsights>().await;
    let now = Utc::now();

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
            .summary(&*host, None, now - TimeDelta::days(1)..now)
            .await
            .unwrap_err()
            .code,
        "extension.disabled"
    );

    enable_factory(&s).await;
    assert!(tool_names(&s).await.iter().any(|name| name == TOOL));
    let alpha = project(&s, "alpha").await;
    let beta = project(&s, "beta").await;
    let idle = project(&s, "idle").await;
    let empty = report(&s, &format!("period=24h&project_id={idle}")).await;
    assert_eq!(empty["current"], empty_summary());
    assert_eq!(empty["previous"], empty_summary());
    assert_eq!(empty["breakdowns"], json!({"model": []}));
    assert_eq!(empty["projects"], json!([]));
    assert!(
        empty["hourly"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["tasks"] == 0 && row["tokens"].is_null())
    );

    // Every current task ends two hours ago, which always falls in the current 24h, 7d and 30d windows.
    let end = now - TimeDelta::hours(2);
    let at = |seconds| end + TimeDelta::seconds(seconds);
    // Merged on the first pass: two reviewed subtasks with three verdicts, a PR opened a minute before the merge.
    let first = task(
        alpha,
        None,
        "completed",
        Some(at(-90)),
        Some(end),
        Some(at(10)),
        None,
    )
    .await;
    ready(first, at(-100)).await;
    published(first, 1, at(-50)).await;
    let (one, two) = (
        task(
            alpha,
            Some(first),
            "completed",
            Some(at(-90)),
            Some(at(-30)),
            None,
            None,
        )
        .await,
        task(
            alpha,
            Some(first),
            "completed",
            Some(at(-30)),
            Some(end),
            None,
            None,
        )
        .await,
    );
    agent(
        first,
        one,
        "implementer",
        "gpt-6.2-sol",
        Usage::Complete(1000),
    )
    .await;
    agent(
        first,
        one,
        "reviewer",
        "claude-opus-5-5",
        Usage::Complete(500),
    )
    .await;
    receipts(
        first,
        &[
            (one, "review", end),
            (one, "review", end),
            (two, "review", end),
            (two, "delivery", end),
        ],
    )
    .await;
    // Merged after a feedback fixup, with no publication time.
    let fixed = task(
        alpha,
        None,
        "completed",
        Some(at(-250)),
        Some(end),
        Some(end),
        None,
    )
    .await;
    ready(fixed, at(-300)).await;
    let fix = task(
        alpha,
        Some(fixed),
        "completed",
        Some(at(-20)),
        Some(end),
        None,
        None,
    )
    .await;
    fixup(fixed, fix).await;
    agent(
        fixed,
        fixed,
        "implementer",
        "claude-opus-5-5",
        Usage::Complete(2000),
    )
    .await;
    receipts(fixed, &[(fixed, "review", end)]).await;
    // Failed: every token is wasted.
    let failed = task(
        alpha,
        None,
        "failed",
        Some(at(-60)),
        Some(end),
        None,
        Some("check_failed"),
    )
    .await;
    agent(
        failed,
        failed,
        "implementer",
        "gpt-6.2-sol",
        Usage::Complete(600),
    )
    .await;
    // Completed without a merge or an agent: no known tokens.
    task(
        alpha,
        None,
        "completed",
        Some(at(-60)),
        Some(end),
        None,
        None,
    )
    .await;
    // Merged while the task is still open; its usage misses a turn, so its tokens are unknown.
    let open = task(
        alpha,
        None,
        "waiting_for_review",
        Some(at(-60)),
        None,
        Some(end),
        None,
    )
    .await;
    agent(
        open,
        open,
        "implementer",
        "gpt-6.2-sol",
        Usage::Partial(900),
    )
    .await;
    task(
        beta,
        None,
        "cancelled",
        Some(at(-60)),
        Some(end),
        None,
        Some("turn_failed"),
    )
    .await;
    // The period before: thirty hours ago.
    let before = now - TimeDelta::hours(30);
    let earlier = task(
        alpha,
        None,
        "completed",
        Some(before - TimeDelta::seconds(150)),
        Some(before),
        Some(before),
        None,
    )
    .await;
    ready(earlier, before - TimeDelta::seconds(200)).await;
    agent(
        earlier,
        earlier,
        "implementer",
        "gpt-6.2-sol",
        Usage::Complete(800),
    )
    .await;
    // Fifteen days ago: only in 30d and the weekly trend.
    let old = now - TimeDelta::days(15);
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
    // Ninety days ago: older than the weekly trend.
    let ancient = now - TimeDelta::days(90);
    task(
        alpha,
        None,
        "completed",
        Some(ancient - TimeDelta::seconds(60)),
        Some(ancient),
        None,
        None,
    )
    .await;

    let data = report(&s, "period=24h").await;
    assert_eq!(data["period"], "24h");
    let to = DateTime::parse_from_rfc3339(data["to"].as_str().unwrap())
        .unwrap()
        .to_utc();
    let from = DateTime::parse_from_rfc3339(data["from"].as_str().unwrap())
        .unwrap()
        .to_utc();
    assert_eq!(to - from, TimeDelta::days(1));
    assert!(to > now && to - now <= TimeDelta::hours(1), "{to}");
    assert_eq!(data["from"], hour(from));
    // Tokens: 1000 + 500 + 2000 + 600 complete tokens; the open task's partial usage is unknown.
    assert_eq!(
        data["current"],
        json!({
            "tasks": 6, "completed": 3, "merged": 3, "tokens": 4100,
            "tokens_per_merged_pr": 2050,
            "lead_time_ms": 110_000, "delivery_time_ms": null, "deploy_wait_ms": null,
            "pr_merge_wait_ms": 60_000,
            "pr_first_pass": 2.0 / 3.0,
            "wasted_share": 600.0 / 4100.0,
            "review_rounds": 4.0 / 3.0
        })
    );
    assert_eq!(
        data["previous"],
        json!({
            "tasks": 1, "completed": 1, "merged": 1, "tokens": 800, "tokens_per_merged_pr": 800,
            "lead_time_ms": 200_000, "delivery_time_ms": null, "deploy_wait_ms": null,
            "pr_merge_wait_ms": null, "pr_first_pass": 1.0, "wasted_share": 0.0, "review_rounds": null
        })
    );
    assert_eq!(
        data["breakdowns"]["model"],
        json!([
            {"key": "", "label": "Unknown", "tasks": 2, "completed": 1, "merged": 0, "tokens_per_merged_pr": null,
             "lead_time_ms": null, "yield": 0.0},
            {"key": "claude-opus-5-5", "label": "claude-opus-5-5", "tasks": 1, "completed": 1, "merged": 1,
             "tokens_per_merged_pr": 2000, "lead_time_ms": 300_000, "yield": 1.0},
            {"key": "gpt-6.2-sol", "label": "gpt-6.2-sol", "tasks": 3, "completed": 1, "merged": 2,
             "tokens_per_merged_pr": 2100, "lead_time_ms": 110_000, "yield": 2.0 / 3.0}
        ])
    );
    let hourly = &data["hourly"];
    assert_eq!(hourly.as_array().unwrap().len(), 24);
    assert_eq!(hourly[0]["hour"], hour(from));
    let mut current = data["current"].clone();
    current["hour"] = json!(hour(end));
    let (found, others) = bucket(hourly, "hour", &hour(end));
    assert_eq!(found, &current);
    assert_eq!(others, 0);
    assert_eq!(data["daily"], json!([]));
    let weekly = data["weekly"].as_array().unwrap();
    assert_eq!(weekly.len(), 12);
    assert_eq!(
        weekly[0]["week_start"],
        day(now + TimeDelta::days(1) - TimeDelta::weeks(12))
    );
    assert_eq!(
        weekly
            .iter()
            .map(|week| week["tasks"].as_u64().unwrap())
            .sum::<u64>(),
        8
    );
    assert_eq!(
        weekly
            .iter()
            .map(|week| week["merged"].as_u64().unwrap())
            .sum::<u64>(),
        4
    );
    let projects = insights.summary(&*host, None, from..to).await.unwrap();
    assert_eq!(data["projects"], json!(projects));
    assert_eq!(data["projects"][0]["project_id"], alpha);
    assert_eq!(
        data["projects"][0]["throughput"],
        json!({"completed": 3, "failed": 1, "merged": 3})
    );
    // The cancelled task neither completed, failed nor merged, so beta has no Project row.
    assert_eq!(data["projects"].as_array().unwrap().len(), 1);

    let (mcp, is_error) = tool(&s, TOOL, json!({"period": "24h"})).await;
    assert!(!is_error, "{mcp}");
    assert_eq!(mcp["data"], data);

    let beta_only = report(&s, &format!("period=24h&project_id={beta}")).await;
    let mut cancelled = empty_summary();
    cancelled["tasks"] = json!(1);
    assert_eq!(beta_only["current"], cancelled);
    assert_eq!(beta_only["previous"], empty_summary());
    assert_eq!(beta_only["breakdowns"]["model"][0]["label"], "Unknown");

    let week = report(&s, "period=7d").await;
    assert_eq!(week["period"], "7d");
    assert_eq!(week["current"]["tasks"], 7);
    assert_eq!(week["current"]["merged"], 4);
    assert_eq!(week["previous"], empty_summary());
    assert_eq!(week["hourly"], json!([]));
    let daily = &week["daily"];
    assert_eq!(daily.as_array().unwrap().len(), 7);
    assert_eq!(daily[6]["date"], day(now));
    // Twenty-eight hours apart, the two days never match.
    let (found, others) = bucket(daily, "date", &day(end));
    assert_eq!(
        (found["tasks"].as_u64(), found["merged"].as_u64(), others),
        (Some(6), Some(3), 1)
    );
    let (found, _) = bucket(daily, "date", &day(before));
    assert_eq!(
        (found["tasks"].as_u64(), found["tokens"].as_u64()),
        (Some(1), Some(800))
    );

    let month = report(&s, "period=30d").await;
    assert_eq!(month["current"]["tasks"], 8);
    assert_eq!(month["daily"].as_array().unwrap().len(), 30);
    let (found, _) = bucket(&month["daily"], "date", &day(old));
    assert_eq!(found["tasks"], 1);
    assert_eq!(found["merged"], 0);
    assert_eq!(found["tokens"], Value::Null);
    assert_eq!(report(&s, "").await["period"], "30d");

    for query in [
        "period=forever",
        "project_id=0",
        "project_id=-1",
        "unknown=1",
    ] {
        let (status, body) = call(&s, Method::GET, &format!("{PATH}?{query}"), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        assert_eq!(code(&body), "validation_failed");
    }
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn factory_insights_typed_summary_keeps_its_project_contract(app: Application) {
    let s = state(&app).await;
    let host = app.resolve::<dyn Host>().await;
    let insights = app.resolve::<dyn TaskInsights>().await;
    let now = Utc::now();
    let window = now - TimeDelta::days(1)..now;
    enable_factory(&s).await;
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

    let typed = insights.summary(&*host, None, window).await.unwrap();
    assert_eq!(
        json!(typed),
        json!([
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
        ])
    );
    assert!(
        insights
            .summary(&*host, Some(beta), end - TimeDelta::days(1)..end)
            .await
            .unwrap()
            .is_empty()
    );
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
